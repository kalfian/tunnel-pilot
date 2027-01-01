//! Forwarded-connection piping: open a `direct-tcpip` channel per accepted
//! local socket (10s timeout) and pump bytes bidirectionally with counters
//! (spec 03 §§1,6).
//!
//! Dead-CHANNEL teardown signal (F26/F27/F30): on a channel-open timeout or a
//! copy error the child bumps **its attempt's own** `attempt_fail_count` and,
//! at `>= 3` consecutive failures, fires **that attempt's** `attempt_fail_notify`
//! (a WAKE only) — it **never** cancels the parent. A successful open resets the
//! consecutive-failure counter (matches v1). Both the counter and the notify are
//! per-attempt, so a straggler from a dropped attempt lands on a dead counter no
//! live supervisor reads.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use russh::client::Msg;
use russh::{Channel, ChannelMsg, ChannelOpenFailure};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Notify, Semaphore};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::cli::protocol::host_port;
use crate::ssh::client::{unbracket, RemoteConn, Session};
use crate::ssh::stats::StatsInner;
use crate::state::models::ForwardConfig;

/// direct-tcpip channel-open timeout (spec 03 §1).
const CHANNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// Time to reach a reverse tunnel's local target (spec 03 §25).
const LOCAL_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// A reverse tunnel's target that takes no data for this long is given up on:
/// its connection would otherwise hold a slot after the client is gone.
const LOCAL_WRITE_STALL: Duration = Duration::from_secs(120);
/// Most bytes moved in one write.
const CHUNK: usize = 16 * 1024;
/// How long a half-closed connection may stay silent.
const HALF_CLOSED_IDLE: Duration = Duration::from_secs(300);
/// Connections one reverse tunnel serves at a time. Whoever reaches the
/// server's port can open them and each costs a local socket, so the cap keeps
/// one tunnel from using up the process's file descriptors.
pub const MAX_REMOTE_CONNS: usize = 128;
/// Consecutive forward failures that trigger a dead-channel teardown (spec 03 §1).
pub const MAX_FORWARD_FAILURES: usize = 3;

/// Shared per-attempt failure signal handed to each child copy task.
#[derive(Clone)]
pub struct ForwardFailSignal {
    /// Per-attempt consecutive-failure counter (F30) — NOT the durable stats.
    pub count: Arc<AtomicUsize>,
    /// Per-attempt WAKE (F27a) — fired at `>= 3`; the supervisor re-checks the
    /// authoritative `count`.
    pub notify: Arc<Notify>,
}

impl ForwardFailSignal {
    /// Mint a fresh signal at the start of an attempt (F27a/F30).
    pub fn new() -> Self {
        Self {
            count: Arc::new(AtomicUsize::new(0)),
            notify: Arc::new(Notify::new()),
        }
    }

    fn record_failure(&self) {
        let n = self.count.fetch_add(1, Ordering::SeqCst) + 1;
        if n >= MAX_FORWARD_FAILURES {
            // WAKE only — the supervisor re-reads `count` (F27b). Never the parent.
            self.notify.notify_one();
        }
    }

    fn reset(&self) {
        self.count.store(0, Ordering::SeqCst);
    }
}

impl Default for ForwardFailSignal {
    fn default() -> Self {
        Self::new()
    }
}

/// Increment `active_connections` on open, decrement on drop — so the count is
/// correct even if the copy loop errors/panics (spec 03 §6: never negative).
struct ActiveConnGuard(Arc<StatsInner>);
impl ActiveConnGuard {
    fn new(stats: Arc<StatsInner>) -> Self {
        stats.active_connections.fetch_add(1, Ordering::Relaxed);
        Self(stats)
    }
}
impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        // saturating: never go below zero.
        let prev = self.0.active_connections.load(Ordering::Relaxed);
        if prev > 0 {
            self.0.active_connections.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// Spawn the per-connection forward task for one accepted local socket.
///
/// `session` is the shared (`Arc`) russh handle owned by the supervisor;
/// `attempt_cancel` is this attempt's child token so the copy is torn down on
/// attempt reset / disconnect.
#[allow(clippy::too_many_arguments)]
pub fn spawn_forward_conn(
    session: Arc<Session>,
    local: TcpStream,
    cfg: Arc<ForwardConfig>,
    stats: Arc<StatsInner>,
    fail: ForwardFailSignal,
    attempt_cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let (orig_addr, orig_port) = match local.local_addr() {
            Ok(a) => (a.ip().to_string(), a.port() as u32),
            Err(_) => ("127.0.0.1".to_string(), 0),
        };

        let open = timeout(
            CHANNEL_OPEN_TIMEOUT,
            session.channel_open_direct_tcpip(
                cfg.remote_host.clone(),
                cfg.remote_port as u32,
                orig_addr,
                orig_port,
            ),
        )
        .await;

        let channel = match open {
            Ok(Ok(ch)) => ch,
            Ok(Err(e)) => {
                tracing::warn!(tunnel = %cfg.id, error = %e, "direct-tcpip open failed");
                fail.record_failure();
                return;
            }
            Err(_) => {
                tracing::warn!(tunnel = %cfg.id, "direct-tcpip open timed out (10s)");
                fail.record_failure();
                return;
            }
        };

        // A successful open clears the consecutive-failure streak (v1 parity).
        fail.reset();

        let _guard = ActiveConnGuard::new(stats.clone());
        pipe_bidirectional(local, channel, &stats, &attempt_cancel, None).await;
    });
}

/// Spawn the task for one connection that arrived on a reverse tunnel's server
/// port (spec 03 §25): reach the local target first, then accept the channel,
/// so the remote client sees a refusal when nothing listens here.
///
/// An unreachable target says nothing about the SSH session, so unlike a failed
/// `direct-tcpip` open it never counts towards the dead-channel teardown.
pub fn spawn_remote_conn(
    conn: RemoteConn,
    cfg: Arc<ForwardConfig>,
    stats: Arc<StatsInner>,
    attempt_cancel: CancellationToken,
    slots: &Arc<Semaphore>,
) {
    let slot = slots.clone().try_acquire_owned();
    tokio::spawn(async move {
        let RemoteConn { channel, reply } = conn;
        let Ok(_slot) = slot else {
            tracing::warn!(tunnel = %cfg.id, "reverse tunnel: too many connections; refused");
            reply.reject(ChannelOpenFailure::ResourceShortage).await;
            return;
        };
        let target = (unbracket(&cfg.local_bind_address), cfg.local_port);
        let connect = timeout(LOCAL_CONNECT_TIMEOUT, TcpStream::connect(target));
        let local = match attempt_cancel.run_until_cancelled(connect).await {
            None => return, // tearing down; dropping `reply` refuses the channel
            Some(Ok(Ok(sock))) => sock,
            Some(failed) => {
                let reason = match failed {
                    Ok(Err(e)) => e.to_string(),
                    _ => "timed out (10s)".to_string(),
                };
                tracing::warn!(
                    tunnel = %cfg.id,
                    target = %host_port(&cfg.local_bind_address, cfg.local_port),
                    error = %reason,
                    "reverse tunnel: local target unreachable"
                );
                reply.reject(ChannelOpenFailure::ConnectFailed).await;
                return;
            }
        };
        reply.accept().await;
        let _guard = ActiveConnGuard::new(stats.clone());
        pipe_bidirectional(
            local,
            channel,
            &stats,
            &attempt_cancel,
            Some(LOCAL_WRITE_STALL),
        )
        .await;
    });
}

/// Pump bytes both ways, counting up (local→remote) and down (remote→local).
///
/// EOF on one side is only a half-close (`nc -N`, send-then-EOF protocols): it
/// is passed on and the other direction keeps going until it ends too, or the
/// connection stays silent for [`HALF_CLOSED_IDLE`]. The peer CLOSING the
/// channel, an I/O error or a cancelled attempt ends both at once. That is why
/// the channel is read as messages: a plain stream reports EOF and CLOSE alike,
/// and writes to a closed channel are dropped without an error.
/// `local_write_limit` bounds one write to the local socket.
async fn pipe_bidirectional(
    local: TcpStream,
    channel: Channel<Msg>,
    stats: &StatsInner,
    attempt_cancel: &CancellationToken,
    local_write_limit: Option<Duration>,
) {
    let (mut local_r, mut local_w) = local.into_split();
    let (mut channel_r, channel_w) = channel.split();
    let moved = AtomicU64::new(0); // by this connection, either way
    let remote_eof = CancellationToken::new();
    let half_closed = CancellationToken::new();

    let up = async {
        let mut writer = channel_w.make_writer();
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = match local_r.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => return,
            };
            if writer.write_all(&buf[..n]).await.is_err() {
                return;
            }
            stats.bytes_up.fetch_add(n as u64, Ordering::Relaxed);
            moved.fetch_add(n as u64, Ordering::Relaxed);
        }
        if channel_w.eof().await.is_ok() {
            half_closed.cancel();
            remote_eof.cancelled().await;
        }
    };
    let down = async {
        // `None` or `Close`: the peer is gone, whatever `up` is doing.
        while let Some(msg) = channel_r.wait().await {
            match msg {
                // Queued data arrives merged, so write it in bounded pieces.
                ChannelMsg::Data { data } => {
                    for piece in data.chunks(CHUNK) {
                        let write = local_w.write_all(piece);
                        let written = match local_write_limit {
                            Some(limit) => timeout(limit, write)
                                .await
                                .unwrap_or_else(|e| Err(e.into())),
                            None => write.await,
                        };
                        if written.is_err() {
                            return;
                        }
                        let n = piece.len() as u64;
                        stats.bytes_down.fetch_add(n, Ordering::Relaxed);
                        moved.fetch_add(n, Ordering::Relaxed);
                    }
                }
                ChannelMsg::Eof => {
                    let _ = local_w.shutdown().await;
                    half_closed.cancel();
                    remote_eof.cancel();
                }
                ChannelMsg::Close => return,
                _ => {}
            }
        }
    };
    let idle = async {
        half_closed.cancelled().await;
        loop {
            let before = moved.load(Ordering::Relaxed);
            tokio::time::sleep(HALF_CLOSED_IDLE).await;
            if moved.load(Ordering::Relaxed) == before {
                return;
            }
        }
    };
    tokio::select! {
        _ = up => {}
        _ = down => {}
        _ = idle => {}
        _ = attempt_cancel.cancelled() => {}
    }
    // Dropping the halves does not close the channel. On a congested link the
    // session takes the message late, so send it from a task of its own: giving
    // up would leave the client hanging. It ends with the session at the latest.
    drop(channel_r);
    tokio::spawn(async move {
        let _ = channel_w.close().await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fail_signal_notifies_only_at_threshold() {
        let sig = ForwardFailSignal::new();
        // First two failures: below threshold, no teardown-worthy count.
        sig.record_failure();
        assert_eq!(sig.count.load(Ordering::SeqCst), 1);
        sig.record_failure();
        assert_eq!(sig.count.load(Ordering::SeqCst), 2);
        // Third consecutive failure reaches the threshold.
        sig.record_failure();
        assert_eq!(sig.count.load(Ordering::SeqCst), MAX_FORWARD_FAILURES);
    }

    #[test]
    fn success_resets_consecutive_failures() {
        let sig = ForwardFailSignal::new();
        sig.record_failure();
        sig.record_failure();
        sig.reset(); // a successful open
        assert_eq!(sig.count.load(Ordering::SeqCst), 0);
        sig.record_failure();
        assert_eq!(sig.count.load(Ordering::SeqCst), 1);
    }
}
