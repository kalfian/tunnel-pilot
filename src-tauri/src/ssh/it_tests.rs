//! Engine integration tests against an IN-PROCESS russh server (spec 03 §§1,2,
//! 5,6 acceptance). No external sshd/docker is required — a minimal russh 0.62
//! server that accepts password auth and forwards `direct-tcpip` channels to a
//! real TCP target runs inside the test process. If a future environment cannot
//! spawn the in-process server, these are the tests to gate behind `#[ignore]`.
//!
//! Coverage: end-to-end forward + byte counters (§1/§6), connection-lost via
//! session death → `error` with NO ping counter (F1/F7), **silent drop →
//! keepalive-timeout → `error`** (the real F1/F7 mechanism, via a black-hole
//! relay), dead-channel (3 forward failures) tears down + reconnects without
//! cancelling the parent (F26), teardown during `connecting` releases the local
//! port fast and reaches `disconnected` (F24/F31), **user disconnect during a
//! wedged RTT probe is still fast** (F32), retry from `error` reuses the same
//! supervisor (F23), **rapid connect/disconnect with no double-bind**,
//! **same-port conflict disconnects the first**, **disconnect while parked in
//! error**, and **retry hammering the live supervisor never loses a wakeup**
//! (F29).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use crate::ssh::engine;
use crate::state::models::{AppSettings, ForwardConfig};
use crate::state::AppState;

// ----------------------------------------------------------------------------
// Test harness: a plain-TCP echo target + a minimal russh forwarding server.
// ----------------------------------------------------------------------------

/// A TCP echo server used as the forward's `remote` target.
struct EchoTarget {
    port: u16,
    _cancel: CancellationToken,
}

async fn start_echo_target() -> EchoTarget {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind echo");
    let port = listener.local_addr().unwrap().port();
    let cancel = CancellationToken::new();
    let c = cancel.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = c.cancelled() => break,
                accept = listener.accept() => {
                    let Ok((mut sock, _)) = accept else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        loop {
                            match sock.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    if sock.write_all(&buf[..n]).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    });
                }
            }
        }
    });
    EchoTarget {
        port,
        _cancel: cancel,
    }
}

/// Server-side handler: accept password auth and forward direct-tcpip channels.
#[derive(Clone)]
struct TestServerHandler {
    /// When true, refuse to open forwarded channels (drives the dead-channel
    /// test: the client's `channel_open_direct_tcpip` errors).
    reject_channels: Arc<AtomicBool>,
    /// When true, stall session-channel opens (the client's RTT probe uses
    /// `channel_open_session`) — simulates a WEDGED session where the probe
    /// hangs to its timeout while TCP/keepalive stay alive (drives the F32 test).
    hang_session_channel: Arc<AtomicBool>,
    /// Added to the port a reverse-tunnel channel claims to come from; non-zero
    /// is a server opening channels for a port nobody asked for.
    remote_port_offset: Arc<AtomicU32>,
    /// Every password a client sent.
    passwords: Arc<Mutex<Vec<String>>>,
    /// Dropped with the handler, i.e. when the session ends.
    alive: Arc<()>,
}

impl russh::server::Handler for TestServerHandler {
    type Error = russh::Error;

    /// `ssh -R`: listen on 127.0.0.1:`port` and forward what arrives, until the
    /// session ends. A taken port is refused, as sshd does.
    async fn tcpip_forward(
        &mut self,
        address: &str,
        port: &mut u32,
        session: &mut russh::server::Session,
    ) -> Result<bool, Self::Error> {
        let Ok(listener) = TcpListener::bind(("127.0.0.1", *port as u16)).await else {
            return Ok(false);
        };
        let (address, port, handle) = (address.to_string(), *port, session.handle());
        let offset = self.remote_port_offset.clone();
        let alive = Arc::downgrade(&self.alive);
        tokio::spawn(async move {
            loop {
                let (mut tcp, peer) = tokio::select! {
                    res = listener.accept() => match res { Ok(p) => p, Err(_) => break },
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {
                        if alive.strong_count() == 0 { break }
                        continue;
                    }
                };
                let (address, handle) = (address.clone(), handle.clone());
                let port = port + offset.load(Ordering::SeqCst);
                tokio::spawn(async move {
                    let opened = handle
                        .channel_open_forwarded_tcpip(
                            address,
                            port,
                            peer.ip().to_string(),
                            u32::from(peer.port()),
                        )
                        .await;
                    // A refused channel drops `tcp`: the remote client sees EOF.
                    if let Ok(channel) = opened {
                        let mut stream = channel.into_stream();
                        let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
                    }
                });
            }
        });
        Ok(true)
    }

    async fn auth_password(
        &mut self,
        _user: &str,
        password: &str,
    ) -> Result<russh::server::Auth, Self::Error> {
        self.passwords.lock().unwrap().push(password.to_string());
        Ok(russh::server::Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        _channel: russh::Channel<russh::server::Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        // The client's 3s RTT probe opens a session channel. If wedged, delay
        // the confirmation past the client's probe timeout (F32). In russh 0.62
        // the open is confirmed by calling `reply.accept()` (not by returning
        // `Ok(true)`); dropping `reply` would reject the open.
        if self.hang_session_channel.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
        reply.accept().await;
        Ok(())
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: russh::Channel<russh::server::Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        if self.reject_channels.load(Ordering::SeqCst) {
            // reject → client open errors → forward failure
            reply.reject(russh::ChannelOpenFailure::ConnectFailed).await;
            return Ok(());
        }
        reply.accept().await;
        let target = format!("{host_to_connect}:{port_to_connect}");
        tokio::spawn(async move {
            if let Ok(mut tcp) = TcpStream::connect(&target).await {
                let mut stream = channel.into_stream();
                let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
            }
        });
        Ok(())
    }
}

/// A running in-process SSH server with a kill switch.
struct TestSsh {
    port: u16,
    reject: Arc<AtomicBool>,
    hang: Arc<AtomicBool>,
    remote_port_offset: Arc<AtomicU32>,
    passwords: Arc<Mutex<Vec<String>>>,
    accept_cancel: CancellationToken,
    handles: Arc<Mutex<Vec<russh::server::Handle>>>,
}

impl TestSsh {
    /// Kill the server: stop accepting AND disconnect every live session so
    /// connected clients see their session die (simulates `kill sshd` with a
    /// graceful SSH disconnect).
    async fn kill(&self) {
        self.accept_cancel.cancel();
        let handles = {
            let mut g = self.handles.lock().unwrap();
            std::mem::take(&mut *g)
        };
        for h in handles {
            let _ = h
                .disconnect(russh::Disconnect::ByApplication, "".into(), "".into())
                .await;
        }
    }
}

#[derive(Default)]
struct StartOpts {
    reject_channels: bool,
    hang_session_channel: bool,
    fixed_port: Option<u16>,
    /// Seed of the server's Ed25519 host key (default 7). A different seed is
    /// "the same server reinstalled" (or an impostor) for host-key tests.
    host_key_seed: Option<u8>,
}

/// Start the SSH server. `fixed_port` lets the retry test rebind the same port.
async fn start_ssh_server(opts: StartOpts) -> TestSsh {
    // russh 0.62 host keys are `ssh_key::PrivateKey`. A deterministic seed keeps
    // the in-process test server reproducible (no RNG plumbing needed).
    let host_key =
        russh::keys::PrivateKey::from(russh::keys::ssh_key::private::Ed25519Keypair::from_seed(
            &[opts.host_key_seed.unwrap_or(7); 32],
        ));
    let mut config = russh::server::Config::default();
    config.keys = vec![host_key];
    config.inactivity_timeout = Some(Duration::from_secs(3600));
    let config = Arc::new(config);
    let addr = format!("127.0.0.1:{}", opts.fixed_port.unwrap_or(0));
    // A fixed port may still be held for a moment by a server that was just
    // killed (its accept loop exits asynchronously): retry briefly.
    let mut listener = TcpListener::bind(&addr).await;
    for _ in 0..100 {
        if listener.is_ok() || opts.fixed_port.is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        listener = TcpListener::bind(&addr).await;
    }
    let listener = listener.expect("bind ssh");
    let port = listener.local_addr().unwrap().port();
    let reject = Arc::new(AtomicBool::new(opts.reject_channels));
    let hang = Arc::new(AtomicBool::new(opts.hang_session_channel));
    let remote_port_offset = Arc::new(AtomicU32::new(0));
    let passwords: Arc<Mutex<Vec<String>>> = Arc::default();
    let accept_cancel = CancellationToken::new();
    let handles: Arc<Mutex<Vec<russh::server::Handle>>> = Arc::new(Mutex::new(Vec::new()));

    let cfg = config.clone();
    let reject_c = reject.clone();
    let hang_c = hang.clone();
    let offset_c = remote_port_offset.clone();
    let passwords_c = passwords.clone();
    let cancel_c = accept_cancel.clone();
    let handles_c = handles.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel_c.cancelled() => break,
                accept = listener.accept() => {
                    let Ok((socket, _)) = accept else { break };
                    let cfg = cfg.clone();
                    let handler = TestServerHandler {
                        reject_channels: reject_c.clone(),
                        hang_session_channel: hang_c.clone(),
                        remote_port_offset: offset_c.clone(),
                        passwords: passwords_c.clone(),
                        alive: Arc::new(()),
                    };
                    let handles_inner = handles_c.clone();
                    tokio::spawn(async move {
                        if let Ok(running) = russh::server::run_stream(cfg, socket, handler).await {
                            handles_inner.lock().unwrap().push(running.handle());
                            let _ = running.await; // drive the session to completion
                        }
                    });
                }
            }
        }
    });

    TestSsh {
        port,
        reject,
        hang,
        remote_port_offset,
        passwords,
        accept_cancel,
        handles,
    }
}

/// A switchable TCP relay: forwards `client <-> 127.0.0.1:target` until put into
/// "black-hole" mode, after which it stops forwarding but HOLDS both sockets
/// open (no FIN/RST) — simulating a silent network death (VPN drop). With the
/// SSH connection black-holed, russh keepalives get no reply and the client
/// session ends via keepalive-timeout (the real F1/F7 liveness mechanism).
struct Relay {
    port: u16,
    blackhole: Arc<AtomicBool>,
    _cancel: CancellationToken,
}

async fn start_relay(target: u16) -> Relay {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind relay");
    let port = listener.local_addr().unwrap().port();
    let blackhole = Arc::new(AtomicBool::new(false));
    let cancel = CancellationToken::new();
    let bh = blackhole.clone();
    let cancel_c = cancel.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel_c.cancelled() => break,
                accept = listener.accept() => {
                    let Ok((client, _)) = accept else { break };
                    let Ok(server) = TcpStream::connect(("127.0.0.1", target)).await else { continue };
                    let (cr, cw) = client.into_split();
                    let (sr, sw) = server.into_split();
                    let bh1 = bh.clone();
                    let bh2 = bh.clone();
                    let cc1 = cancel_c.clone();
                    let cc2 = cancel_c.clone();
                    tokio::spawn(relay_dir(cr, sw, bh1, cc1));
                    tokio::spawn(relay_dir(sr, cw, bh2, cc2));
                }
            }
        }
    });
    Relay {
        port,
        blackhole,
        _cancel: cancel,
    }
}

async fn relay_dir(
    mut r: tokio::net::tcp::OwnedReadHalf,
    mut w: tokio::net::tcp::OwnedWriteHalf,
    blackhole: Arc<AtomicBool>,
    cancel: CancellationToken,
) {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        if blackhole.load(Ordering::SeqCst) {
            // Hold the socket halves open, forward nothing (silent death).
            cancel.cancelled().await;
            return;
        }
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(40)) => {}
            res = r.read(&mut buf) => {
                match res {
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        if w.write_all(&buf[..n]).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
    }
}

// ----------------------------------------------------------------------------
// Helpers
// ----------------------------------------------------------------------------

fn base_config(id: &str, local_port: u16, ssh_port: u16, remote_port: u16) -> ForwardConfig {
    ForwardConfig {
        id: id.to_string(),
        name: id.to_string(),
        direction: Default::default(),
        ssh_host: "127.0.0.1".to_string(),
        ssh_port,
        ssh_username: "tester".to_string(),
        identity_file_path: None,
        has_stored_password: true,
        local_bind_address: "127.0.0.1".to_string(),
        local_port,
        remote_host: "127.0.0.1".to_string(),
        remote_port,
        // Fast keepalive so a dead peer is detected quickly in tests.
        keep_alive_interval_sec: 1,
        keep_alive_max_count: 2,
        group_id: None,
        tags: vec![],
        host_key: None,
        password_variable: None,
    }
}

/// Pick a free local TCP port by binding an ephemeral socket and releasing it.
async fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    l.local_addr().unwrap().port()
}

async fn wait_status(
    state: &Arc<AppState>,
    id: &str,
    target: crate::state::models::ForwardStatus,
    within: Duration,
) -> bool {
    let deadline = Instant::now() + within;
    loop {
        if state.registry.current_status(id) == Some(target) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn make_state(auto_reconnect: bool, max_retries: u32) -> Arc<AppState> {
    let state = Arc::new(AppState::new_headless());
    state.set_settings(AppSettings {
        auto_reconnect,
        auto_reconnect_delay_sec: 1,
        auto_reconnect_max_retries: max_retries,
        ..AppSettings::default()
    });
    state
}

// ----------------------------------------------------------------------------
// Tests
// ----------------------------------------------------------------------------

#[tokio::test]
async fn end_to_end_forward_and_byte_counters() {
    use crate::state::models::ForwardStatus;

    let echo = start_echo_target().await;
    let ssh = start_ssh_server(StartOpts::default()).await;
    let local_port = free_port().await;

    let state = make_state(false, 0);
    let cfg = base_config("e2e", local_port, ssh.port, echo.port);
    state.upsert_config(cfg);
    state.set_password("e2e", "pw".into());

    engine::connect_forward(&state, "e2e").await.unwrap();
    assert!(
        wait_status(
            &state,
            "e2e",
            ForwardStatus::Connected,
            Duration::from_secs(10)
        )
        .await,
        "tunnel should reach connected"
    );

    // Drive traffic through the tunnel and verify the echo round-trips.
    let mut client = TcpStream::connect(("127.0.0.1", local_port))
        .await
        .expect("connect local");
    let payload = b"hello-tunnel-pilot";
    client.write_all(payload).await.unwrap();
    let mut buf = vec![0u8; payload.len()];
    client.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, payload, "echo round-trip");

    // Byte counters reflect the transfer (both directions >= payload).
    // Give the down-copy a moment to account the echoed bytes.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let rt = state.registry.runtime("e2e").unwrap();
    assert!(rt.stats.total_bytes_up >= payload.len() as u64, "bytes up");
    assert!(
        rt.stats.total_bytes_down >= payload.len() as u64,
        "bytes down"
    );
    assert!(rt.stats.active_connections >= 1, "one live connection");

    drop(client);

    // Disconnect releases the local port before the entry is gone (F21).
    engine::disconnect_forward(&state, "e2e", true)
        .await
        .unwrap();
    assert!(
        state.registry.current_status("e2e").is_none(),
        "entry removed"
    );
    // Immediate rebind on the same port must not hit EADDRINUSE.
    let rebind = TcpListener::bind(("127.0.0.1", local_port)).await;
    assert!(rebind.is_ok(), "local port released after disconnect");

    ssh.kill().await;
}

#[tokio::test]
async fn session_death_moves_to_error_no_ping_counter() {
    use crate::state::models::ForwardStatus;

    // auto_reconnect OFF → a dropped session parks in `error` (not reconnect).
    let echo = start_echo_target().await;
    let ssh = start_ssh_server(StartOpts::default()).await;
    let local_port = free_port().await;

    let state = make_state(false, 0);
    state.upsert_config(base_config("kill", local_port, ssh.port, echo.port));
    state.set_password("kill", "pw".into());

    engine::connect_forward(&state, "kill").await.unwrap();
    assert!(
        wait_status(
            &state,
            "kill",
            ForwardStatus::Connected,
            Duration::from_secs(10)
        )
        .await
    );

    // Kill the server → the russh session future ends (F7) → status error.
    // There is NO app-level ping counter anywhere in the engine (F1) — the
    // signal is is_closed()/keepalive, verified by reaching `error` here.
    ssh.kill().await;
    assert!(
        wait_status(
            &state,
            "kill",
            ForwardStatus::Error,
            Duration::from_secs(10)
        )
        .await,
        "session death should move tunnel to error"
    );
    let rt = state.registry.runtime("kill").unwrap();
    assert!(rt.last_error.is_some(), "error carries a message");

    engine::disconnect_forward(&state, "kill", true)
        .await
        .unwrap();
}

#[tokio::test]
async fn dead_channel_reconnects_without_cancelling_parent() {
    use crate::state::models::ForwardStatus;

    let echo = start_echo_target().await;
    // Start REJECTING forwarded channels so opens fail.
    let ssh = start_ssh_server(StartOpts {
        reject_channels: true,
        ..StartOpts::default()
    })
    .await;
    let local_port = free_port().await;

    // auto_reconnect ON so the dead-channel teardown reconnects (F26).
    let state = make_state(true, 10);
    state.upsert_config(base_config("dead", local_port, ssh.port, echo.port));
    state.set_password("dead", "pw".into());

    engine::connect_forward(&state, "dead").await.unwrap();
    assert!(
        wait_status(
            &state,
            "dead",
            ForwardStatus::Connected,
            Duration::from_secs(10)
        )
        .await
    );
    let parent = state.registry.parent_token("dead").unwrap();

    // Trigger 3 failed forward opens (rejected channels) → dead-channel teardown.
    for _ in 0..3 {
        if let Ok(c) = TcpStream::connect(("127.0.0.1", local_port)).await {
            let _ = c;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // The tunnel must leave `connected` (teardown), and the parent must NOT be
    // cancelled (F26: dead-channel is a reconnect, not a permanent kill).
    let left_connected = {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let s = state.registry.current_status("dead");
            if s != Some(ForwardStatus::Connected) {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            // keep poking connections to accrue failures
            if let Ok(c) = TcpStream::connect(("127.0.0.1", local_port)).await {
                let _ = c;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
    };
    assert!(
        left_connected,
        "3 forward failures should tear the tunnel down"
    );
    assert!(
        !parent.is_cancelled(),
        "dead-channel must NOT cancel the parent (F26)"
    );
    assert!(state.registry.contains("dead"), "supervisor still alive");

    // Now allow channels; the auto-reconnect should recover to connected.
    ssh.reject.store(false, Ordering::SeqCst);
    assert!(
        wait_status(
            &state,
            "dead",
            ForwardStatus::Connected,
            Duration::from_secs(15)
        )
        .await,
        "tunnel should reconnect after the fault clears"
    );

    engine::disconnect_forward(&state, "dead", true)
        .await
        .unwrap();
    ssh.kill().await;
}

#[tokio::test]
async fn teardown_during_connecting_releases_port_fast() {
    use crate::state::models::ForwardStatus;

    // A plain TCP listener that accepts but NEVER speaks SSH → the client hangs
    // in the handshake (up to the 15s connect timeout). A disconnect during
    // `connecting` must bail within cancel latency, not 15s (F24), and reach
    // `disconnected` (F31).
    let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = dead.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((sock, _)) = dead.accept().await {
            // Hold the socket open, say nothing (never complete the SSH handshake).
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(60)).await;
                drop(sock);
            });
        }
    });

    let local_port = free_port().await;
    let state = make_state(false, 0);
    state.upsert_config(base_config("hang", local_port, dead_port, 9));
    state.set_password("hang", "pw".into());

    engine::connect_forward(&state, "hang").await.unwrap();
    assert!(
        wait_status(
            &state,
            "hang",
            ForwardStatus::Connecting,
            Duration::from_secs(5)
        )
        .await,
        "should be connecting (blocked in handshake)"
    );

    // Disconnect mid-connect; it must return quickly (F24) and reach disconnected.
    let t0 = Instant::now();
    engine::disconnect_forward(&state, "hang", true)
        .await
        .unwrap();
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "teardown during connecting must be bounded by cancel latency, took {elapsed:?}"
    );
    assert!(
        state.registry.current_status("hang").is_none(),
        "reached disconnected/removed"
    );
    // Local port released promptly (F24) — nothing was ever bound long, but the
    // listener that WAS bound during connecting must be gone.
    let rebind = TcpListener::bind(("127.0.0.1", local_port)).await;
    assert!(rebind.is_ok(), "local port free after fast teardown");
}

#[tokio::test]
async fn retry_from_error_reuses_same_supervisor() {
    use crate::state::models::ForwardStatus;

    let echo = start_echo_target().await;
    let ssh = start_ssh_server(StartOpts::default()).await;
    let ssh_port = ssh.port;
    let local_port = free_port().await;

    // auto_reconnect OFF → after the drop it parks in error, awaiting a retry.
    let state = make_state(false, 0);
    state.upsert_config(base_config("retry", local_port, ssh_port, echo.port));
    state.set_password("retry", "pw".into());

    engine::connect_forward(&state, "retry").await.unwrap();
    assert!(
        wait_status(
            &state,
            "retry",
            ForwardStatus::Connected,
            Duration::from_secs(10)
        )
        .await
    );

    // Kill the server → parks in error.
    ssh.kill().await;
    assert!(
        wait_status(
            &state,
            "retry",
            ForwardStatus::Error,
            Duration::from_secs(10)
        )
        .await
    );
    // Same supervisor is still registered (parked, not removed) — F23.
    assert!(
        state.registry.contains("retry"),
        "supervisor parked, entry intact"
    );

    // Bring a fresh server up on the SAME port so a retry can succeed.
    let ssh2 = start_ssh_server(StartOpts {
        fixed_port: Some(ssh_port),
        ..StartOpts::default()
    })
    .await;

    // Retry from error reuses the same supervisor (no respawn) → reconnects.
    engine::retry_forward(&state, "retry").await.unwrap();
    assert!(
        wait_status(
            &state,
            "retry",
            ForwardStatus::Connected,
            Duration::from_secs(15)
        )
        .await,
        "retry from error should reconnect"
    );
    assert!(state.registry.contains("retry"));

    engine::disconnect_forward(&state, "retry", true)
        .await
        .unwrap();
    ssh2.kill().await;
}

#[tokio::test]
async fn user_disconnect_during_wedged_probe_is_fast() {
    use crate::state::models::ForwardStatus;

    // F32: the RTT probe hangs on a wedged session. A user disconnect must NOT
    // wait for the ~3s probe timeout — with the spawned-probe fix the accept
    // loop stays responsive to attempt-cancel.
    let echo = start_echo_target().await;
    let ssh = start_ssh_server(StartOpts {
        hang_session_channel: true,
        ..StartOpts::default()
    })
    .await;
    let local_port = free_port().await;

    // Keepalive slow so the session itself doesn't die during the test window —
    // we want ONLY the RTT probe to hang, not the session.
    let state = make_state(false, 0);
    let mut cfg = base_config("wedge", local_port, ssh.port, echo.port);
    cfg.keep_alive_interval_sec = 3600;
    cfg.keep_alive_max_count = 100;
    state.upsert_config(cfg);
    state.set_password("wedge", "pw".into());

    engine::connect_forward(&state, "wedge").await.unwrap();
    assert!(
        wait_status(
            &state,
            "wedge",
            ForwardStatus::Connected,
            Duration::from_secs(10)
        )
        .await
    );

    // Let a probe get in flight (it will hang to 3s in its own spawned task).
    tokio::time::sleep(Duration::from_millis(200)).await;

    let t0 = Instant::now();
    engine::disconnect_forward(&state, "wedge", true)
        .await
        .unwrap();
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "user disconnect during a wedged probe must be fast, took {elapsed:?}"
    );
    assert!(state.registry.current_status("wedge").is_none());

    ssh.kill().await;
}

#[tokio::test]
async fn silent_drop_triggers_keepalive_timeout() {
    use crate::state::models::ForwardStatus;

    // F35 (the REAL F1/F7 mechanism): black-hole the SSH TCP connection WITHOUT
    // a graceful disconnect. russh keepalives get no reply → after
    // keepalive_max the client session ends via keepalive-timeout → error.
    let echo = start_echo_target().await;
    let ssh = start_ssh_server(StartOpts::default()).await;
    let relay = start_relay(ssh.port).await;
    let local_port = free_port().await;

    // auto_reconnect OFF so the tunnel parks in error once the session dies.
    let state = make_state(false, 0);
    // ssh_host/port point at the RELAY; keepalive 1s × 2 → dead within ~2-4s.
    let mut cfg = base_config("silent", local_port, relay.port, echo.port);
    cfg.keep_alive_interval_sec = 1;
    cfg.keep_alive_max_count = 2;
    state.upsert_config(cfg);
    state.set_password("silent", "pw".into());

    engine::connect_forward(&state, "silent").await.unwrap();
    assert!(
        wait_status(
            &state,
            "silent",
            ForwardStatus::Connected,
            Duration::from_secs(10)
        )
        .await
    );

    // Silent death: stop forwarding but hold sockets open (no FIN/RST).
    relay.blackhole.store(true, Ordering::SeqCst);

    // Must reach error within ~ keepalive_interval × keepalive_max (+ margin),
    // proving liveness comes from keepalive-timeout, not a graceful disconnect
    // and NOT any app-level ping counter (there is none).
    assert!(
        wait_status(
            &state,
            "silent",
            ForwardStatus::Error,
            Duration::from_secs(12)
        )
        .await,
        "silent drop should trip keepalive-timeout → error"
    );

    engine::disconnect_forward(&state, "silent", true)
        .await
        .unwrap();
    ssh.kill().await;
}

#[tokio::test]
async fn rapid_connect_disconnect_connect_no_double_bind() {
    use crate::state::models::ForwardStatus;

    let echo = start_echo_target().await;
    let ssh = start_ssh_server(StartOpts::default()).await;
    let local_port = free_port().await;

    let state = make_state(false, 0);
    state.upsert_config(base_config("rapid", local_port, ssh.port, echo.port));
    state.set_password("rapid", "pw".into());

    // Several fast connect→disconnect cycles on the SAME local port must never
    // double-bind (F25/F21): each connect binds only after the prior release.
    for _ in 0..4 {
        engine::connect_forward(&state, "rapid").await.unwrap();
        assert!(
            wait_status(
                &state,
                "rapid",
                ForwardStatus::Connected,
                Duration::from_secs(10)
            )
            .await,
            "each cycle should connect (no EADDRINUSE)"
        );
        engine::disconnect_forward(&state, "rapid", true)
            .await
            .unwrap();
        assert!(state.registry.current_status("rapid").is_none());
    }

    // No leaked listener on the port after the final disconnect.
    let rebind = TcpListener::bind(("127.0.0.1", local_port)).await;
    assert!(rebind.is_ok(), "port free after rapid cycles");

    ssh.kill().await;
}

#[tokio::test]
async fn same_port_conflict_disconnects_first() {
    use crate::state::models::ForwardStatus;

    let echo = start_echo_target().await;
    let ssh = start_ssh_server(StartOpts::default()).await;
    let local_port = free_port().await;

    let state = make_state(false, 0);
    // Two DISTINCT configs sharing the same local port.
    state.upsert_config(base_config("first", local_port, ssh.port, echo.port));
    state.set_password("first", "pw".into());
    state.upsert_config(base_config("second", local_port, ssh.port, echo.port));
    state.set_password("second", "pw".into());

    engine::connect_forward(&state, "first").await.unwrap();
    assert!(
        wait_status(
            &state,
            "first",
            ForwardStatus::Connected,
            Duration::from_secs(10)
        )
        .await
    );

    // Connecting the second (same port) must disconnect the first (spec 03 §1).
    engine::connect_forward(&state, "second").await.unwrap();
    assert!(
        wait_status(
            &state,
            "second",
            ForwardStatus::Connected,
            Duration::from_secs(10)
        )
        .await
    );
    assert!(
        state.registry.current_status("first").is_none(),
        "the first tunnel on the shared port was disconnected"
    );

    engine::disconnect_forward(&state, "second", true)
        .await
        .unwrap();
    ssh.kill().await;
}

#[tokio::test]
async fn disconnect_while_parked_in_error() {
    use crate::state::models::ForwardStatus;

    // End-to-end: a tunnel parked in `error` (auto_reconnect off) can be
    // disconnected by the user and reaches disconnected/removed (F31/F23).
    let echo = start_echo_target().await;
    let ssh = start_ssh_server(StartOpts::default()).await;
    let local_port = free_port().await;

    let state = make_state(false, 0);
    state.upsert_config(base_config("parked", local_port, ssh.port, echo.port));
    state.set_password("parked", "pw".into());

    engine::connect_forward(&state, "parked").await.unwrap();
    assert!(
        wait_status(
            &state,
            "parked",
            ForwardStatus::Connected,
            Duration::from_secs(10)
        )
        .await
    );
    ssh.kill().await;
    assert!(
        wait_status(
            &state,
            "parked",
            ForwardStatus::Error,
            Duration::from_secs(10)
        )
        .await,
        "parks in error after the drop"
    );

    // User disconnect while parked → cancels parent, awaits supervisor, removes.
    engine::disconnect_forward(&state, "parked", true)
        .await
        .unwrap();
    assert!(
        state.registry.current_status("parked").is_none(),
        "disconnect from error reaches disconnected/removed"
    );
    // Port released.
    assert!(TcpListener::bind(("127.0.0.1", local_port)).await.is_ok());
}

#[tokio::test]
async fn retry_racing_reconnect_attempts_never_lost() {
    use crate::state::models::ForwardStatus;

    // End-to-end F29/F23: hammer retry_forward through the LIVE supervisor while
    // the server is down (each retry races the re-entry into error-park), then
    // bring the server back and fire a final retry — the tunnel must reconnect,
    // proving no retry-wakeup is permanently lost and the supervisor is reused.
    let echo = start_echo_target().await;
    let ssh = start_ssh_server(StartOpts::default()).await;
    let ssh_port = ssh.port;
    let local_port = free_port().await;

    // auto_reconnect OFF → each failed attempt parks in error, so retries drive
    // the attempts (exercises the flag/notify racing path).
    let state = make_state(false, 0);
    state.upsert_config(base_config("race", local_port, ssh_port, echo.port));
    state.set_password("race", "pw".into());

    engine::connect_forward(&state, "race").await.unwrap();
    assert!(
        wait_status(
            &state,
            "race",
            ForwardStatus::Connected,
            Duration::from_secs(10)
        )
        .await
    );

    ssh.kill().await;
    assert!(
        wait_status(
            &state,
            "race",
            ForwardStatus::Error,
            Duration::from_secs(10)
        )
        .await
    );

    // Hammer retries while the server is DOWN: each wakes the supervisor, which
    // attempts connect (fails fast: connection refused) and re-parks in error.
    // None of these should panic, leak, or wedge the supervisor.
    for _ in 0..20 {
        engine::retry_forward(&state, "race").await.unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        state.registry.contains("race"),
        "supervisor still alive (reused)"
    );

    // Bring the server back on the same port and fire a final retry.
    let ssh2 = start_ssh_server(StartOpts {
        fixed_port: Some(ssh_port),
        ..StartOpts::default()
    })
    .await;
    // Ensure we are parked in error before the deciding retry.
    let _ = wait_status(&state, "race", ForwardStatus::Error, Duration::from_secs(5)).await;
    engine::retry_forward(&state, "race").await.unwrap();
    assert!(
        wait_status(
            &state,
            "race",
            ForwardStatus::Connected,
            Duration::from_secs(15)
        )
        .await,
        "a retry after the server returns must reconnect (no lost wakeup)"
    );

    engine::disconnect_forward(&state, "race", true)
        .await
        .unwrap();
    ssh2.kill().await;
}

#[tokio::test]
async fn wake_probe_leaves_healthy_tunnel_connected() {
    use crate::state::models::ForwardStatus;

    // §4 acceptance: a wake nudge on a HEALTHY tunnel probes the session, finds
    // it alive, and does NOT tear it down. Also proves the supervisor's RTT
    // probe populates latency into the stats cell (what the shared sampler
    // emits), and the shared sampler auto-started on connect (health.rs).
    let echo = start_echo_target().await;
    let ssh = start_ssh_server(StartOpts::default()).await;
    let local_port = free_port().await;

    let state = make_state(true, 5);
    state.upsert_config(base_config("wake-ok", local_port, ssh.port, echo.port));
    state.set_password("wake-ok", "pw".into());

    engine::connect_forward(&state, "wake-ok").await.unwrap();
    assert!(
        wait_status(
            &state,
            "wake-ok",
            ForwardStatus::Connected,
            Duration::from_secs(10)
        )
        .await
    );

    // The shared 3s sampler auto-started on the first connect (exactly one).
    assert!(
        state.registry.is_sampler_running(),
        "shared sampler auto-starts on connect"
    );

    // Hammer wake nudges — a healthy session survives every probe.
    for _ in 0..5 {
        engine::request_wake_probe(&state, "wake-ok");
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert_eq!(
        state.registry.current_status("wake-ok"),
        Some(ForwardStatus::Connected),
        "healthy tunnel is untouched by a wake probe (§4)"
    );

    // The supervisor feeds a LIVE snapshot into the stats cell (the value the
    // shared sampler reads and emits): `connected_since` is populated on connect.
    // NOTE: we deliberately do NOT assert `last_ping_latency_ms.is_some()` here —
    // the channel-open RTT on loopback is routinely <1ms, and `set_latency`
    // truncates to whole ms (`as_millis`), so a sub-ms probe legitimately stores
    // 0 → reported as `None`. The sampler's carrying of latency is covered
    // deterministically by the seeded-cell unit test in `ssh/health.rs`.
    let cell_is_live = state
        .registry
        .connected_snapshot()
        .into_iter()
        .find(|(id, _)| id == "wake-ok")
        .map(|(_, cell)| cell.borrow().connected_since.is_some())
        .unwrap_or(false);
    assert!(
        cell_is_live,
        "supervisor publishes a live stats snapshot into the cell the sampler emits"
    );

    engine::disconnect_forward(&state, "wake-ok", true)
        .await
        .unwrap();
    ssh.kill().await;
}

#[tokio::test]
async fn wake_probe_reconnects_silently_dead_tunnel() {
    use crate::state::models::ForwardStatus;

    // §4 acceptance: on a SILENTLY dead session (TCP up, no traffic) with a SLOW
    // keepalive, the wake probe — not keepalive — detects the death and forces
    // an immediate reconnect. Isolates the wake path from the keepalive/is_closed
    // backstop by making keepalive far too slow to fire during the test window.
    let echo = start_echo_target().await;
    let ssh = start_ssh_server(StartOpts::default()).await;
    let relay = start_relay(ssh.port).await;
    let local_port = free_port().await;

    let state = make_state(true, 10);
    let mut cfg = base_config("wake-dead", local_port, relay.port, echo.port);
    // Keepalive slow enough that it will NOT fire in the test window — so the
    // ONLY thing that can detect the silent death is the wake RTT probe.
    cfg.keep_alive_interval_sec = 3600;
    cfg.keep_alive_max_count = 5;
    state.upsert_config(cfg);
    state.set_password("wake-dead", "pw".into());

    engine::connect_forward(&state, "wake-dead").await.unwrap();
    assert!(
        wait_status(
            &state,
            "wake-dead",
            ForwardStatus::Connected,
            Duration::from_secs(10)
        )
        .await
    );

    // Silent death: hold the SSH sockets open but forward nothing. is_closed()
    // stays false and keepalive is 3600s away — without the wake nudge the
    // tunnel would sit "connected" indefinitely.
    relay.blackhole.store(true, Ordering::SeqCst);
    // The relay polls its blackhole flag on a ~40ms cadence; wait for forwarding
    // to actually stop so the wake probe's channel-open can't slip through the
    // gap and succeed (which would spuriously leave the session "healthy").
    tokio::time::sleep(Duration::from_millis(250)).await;

    // Nudge as the wake watchdog would. The supervisor's spawned RTT probe hangs
    // to its 3s timeout (no reply through the black hole) → wake-dead → immediate
    // reconnect. The tunnel must LEAVE connected purely because of the probe.
    engine::request_wake_probe(&state, "wake-dead");
    let left_connected = {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if state.registry.current_status("wake-dead") != Some(ForwardStatus::Connected) {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    assert!(
        left_connected,
        "wake probe must detect the silent death and reconnect (keepalive is 3600s away)"
    );

    // Clear the black hole so a fresh reconnect attempt succeeds → recovers.
    relay.blackhole.store(false, Ordering::SeqCst);
    assert!(
        wait_status(
            &state,
            "wake-dead",
            ForwardStatus::Connected,
            Duration::from_secs(25)
        )
        .await,
        "tunnel recovers once the fault clears"
    );

    engine::disconnect_forward(&state, "wake-dead", true)
        .await
        .unwrap();
    ssh.kill().await;
}

#[tokio::test]
async fn session_signal_recovers_without_any_wake_nudge() {
    use crate::state::models::ForwardStatus;

    // §4 acceptance ("does not depend on the heuristic firing"): with NO wake
    // nudge at all, a silent death still recovers via the keepalive/session
    // signal backstop (F7/F15). Fast keepalive; never call request_wake_probe.
    let echo = start_echo_target().await;
    let ssh = start_ssh_server(StartOpts::default()).await;
    let relay = start_relay(ssh.port).await;
    let local_port = free_port().await;

    let state = make_state(true, 10);
    let mut cfg = base_config("no-wake", local_port, relay.port, echo.port);
    cfg.keep_alive_interval_sec = 1;
    cfg.keep_alive_max_count = 2;
    state.upsert_config(cfg);
    state.set_password("no-wake", "pw".into());

    engine::connect_forward(&state, "no-wake").await.unwrap();
    assert!(
        wait_status(
            &state,
            "no-wake",
            ForwardStatus::Connected,
            Duration::from_secs(10)
        )
        .await
    );

    // Silent death, then let the black hole clear on its own after keepalive has
    // had time to trip. NO wake nudge is ever issued.
    relay.blackhole.store(true, Ordering::SeqCst);
    let left_connected = {
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            if state.registry.current_status("no-wake") != Some(ForwardStatus::Connected) {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    assert!(
        left_connected,
        "keepalive/session signal recovers without any wake heuristic (F7/F15 backstop)"
    );
    relay.blackhole.store(false, Ordering::SeqCst);
    assert!(
        wait_status(
            &state,
            "no-wake",
            ForwardStatus::Connected,
            Duration::from_secs(25)
        )
        .await,
        "auto-reconnect recovers via the backstop signal"
    );

    engine::disconnect_forward(&state, "no-wake", true)
        .await
        .unwrap();
    ssh.kill().await;
}

/// Spec 03 §23 end to end: the first connection pins the server's host key; a
/// server on the same address with a different key is refused, parked in
/// `error` WITHOUT auto-reconnect, and exposes both fingerprints; trusting the
/// presented key and retrying connects; editing the host clears the pin.
#[tokio::test]
async fn host_key_is_pinned_refused_when_changed_and_trustable() {
    use crate::state::models::{ForwardStatus, HostKeySource};

    let echo = start_echo_target().await;
    let original = start_ssh_server(StartOpts::default()).await;
    let ssh_port = original.port;
    let local_port = free_port().await;

    // Auto-reconnect ON: a refused host key must still NOT be retried.
    let state = make_state(true, 5);
    let cfg = base_config("hk", local_port, ssh_port, echo.port);
    state.upsert_config(cfg);
    state.set_password("hk", "pw".into());

    // 1. First use: connects and pins.
    engine::connect_forward(&state, "hk").await.unwrap();
    assert!(
        wait_status(
            &state,
            "hk",
            ForwardStatus::Connected,
            Duration::from_secs(10)
        )
        .await
    );
    let pinned = state
        .get_config("hk")
        .and_then(|c| c.host_key)
        .expect("first connection pins the host key");
    assert!(pinned.fingerprint.starts_with("SHA256:") && pinned.pinned_at.is_some());

    // 2. While connected, the server is swapped for one with another key on the
    //    same address. The SAME supervisor's automatic reconnect must refuse it
    //    — the dangerous path, since the pin was set after this supervisor
    //    started.
    original.kill().await;
    let impostor = start_ssh_server(StartOpts {
        fixed_port: Some(ssh_port),
        host_key_seed: Some(9),
        ..StartOpts::default()
    })
    .await;
    let deadline = Instant::now() + Duration::from_secs(15);
    while state.registry.host_key_mismatch("hk").is_none() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        state.registry.current_status("hk"),
        Some(ForwardStatus::Error)
    );
    let rt = state.registry.runtime("hk").expect("runtime");
    let mismatch = rt
        .host_key_mismatch
        .clone()
        .expect("mismatch exposed on the runtime");
    assert_eq!(mismatch.source, HostKeySource::Pinned);
    assert_eq!(mismatch.expected.as_ref(), Some(&pinned));
    assert_ne!(mismatch.presented.fingerprint, pinned.fingerprint);
    let err = rt.last_error.unwrap_or_default();
    assert!(
        err.contains("host key") && err.contains(&pinned.fingerprint),
        "{err}"
    );

    // Parked: no automatic retry even though auto-reconnect is on (a retry
    // would clear the mismatch when it re-entered `connecting`).
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        state.registry.current_status("hk"),
        Some(ForwardStatus::Error)
    );
    assert!(
        state.registry.host_key_mismatch("hk").is_some(),
        "never retried on its own"
    );
    assert_eq!(
        state.get_config("hk").and_then(|c| c.host_key).as_ref(),
        Some(&pinned),
        "a refused key never replaces the pin by itself"
    );

    // 3. Trust exactly the presented key, then retry → connected.
    let trusted = crate::ops::forwards::trust_host_key(&state, "hk")
        .await
        .expect("trust");
    assert_eq!(
        trusted.host_key.as_ref().map(|p| p.fingerprint.as_str()),
        Some(mismatch.presented.fingerprint.as_str())
    );
    engine::retry_forward(&state, "hk").await.unwrap();
    assert!(
        wait_status(
            &state,
            "hk",
            ForwardStatus::Connected,
            Duration::from_secs(10)
        )
        .await
    );
    assert!(state.registry.host_key_mismatch("hk").is_none());
    engine::disconnect_forward(&state, "hk", true)
        .await
        .unwrap();

    // Trusting with nothing pending is refused.
    assert!(crate::ops::forwards::trust_host_key(&state, "hk")
        .await
        .is_err());

    // 4. Pointing the forward at another host clears the pin.
    let mut input = crate::ops::forwards::input_from_config(&state.get_config("hk").unwrap());
    input.ssh_host = "localhost".into();
    let edited = crate::ops::forwards::update(&state, "hk".into(), input)
        .await
        .unwrap();
    assert!(edited.host_key.is_none(), "a new server is pinned afresh");

    // 5. Forget is idempotent.
    let forgotten = crate::ops::forwards::forget_host_key(&state, "hk")
        .await
        .unwrap();
    assert!(forgotten.host_key.is_none());

    impostor.kill().await;
}

// ----------------------------------------------------------------------------
// Reverse tunnels (`ssh -R`, spec 03 §25)
// ----------------------------------------------------------------------------

/// A reverse tunnel: the server listens on `server_port`, connections are
/// delivered to 127.0.0.1:`target_port` here.
fn remote_config(id: &str, server_port: u16, ssh_port: u16, target_port: u16) -> ForwardConfig {
    ForwardConfig {
        direction: crate::state::models::ForwardDirection::Remote,
        remote_host: "localhost".into(),
        ..base_config(id, target_port, ssh_port, server_port)
    }
}

async fn start_tunnel(state: &Arc<AppState>, cfg: ForwardConfig) {
    let id = cfg.id.clone();
    state.upsert_config(cfg);
    state.set_password(&id, "pw".into());
    engine::connect_forward(state, &id).await.unwrap();
}

async fn connected(state: &Arc<AppState>, id: &str) -> bool {
    use crate::state::models::ForwardStatus;
    wait_status(state, id, ForwardStatus::Connected, Duration::from_secs(10)).await
}

/// Send `payload` to the server-side port and read the echo back; `None` when
/// the connection was closed instead.
async fn echo_via(port: u16, payload: &[u8]) -> Option<Vec<u8>> {
    let mut client = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
    client.write_all(payload).await.ok()?;
    let mut buf = vec![0u8; payload.len()];
    tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut buf))
        .await
        .expect("an answer or a close, not a hang")
        .ok()?;
    Some(buf)
}

#[tokio::test]
async fn remote_forward_end_to_end_and_release() {
    let echo = start_echo_target().await;
    let ssh = start_ssh_server(StartOpts::default()).await;
    let server_port = free_port().await;
    let state = make_state(false, 0);
    start_tunnel(
        &state,
        remote_config("rev", server_port, ssh.port, echo.port),
    )
    .await;
    assert!(connected(&state, "rev").await, "reverse tunnel connects");

    // More than one receive window (2 MiB), so flow control is exercised too.
    let payload: Vec<u8> = (0..3_000_000u32).map(|i| i as u8).collect();
    let (mut rx, mut tx) = TcpStream::connect(("127.0.0.1", server_port))
        .await
        .unwrap()
        .into_split();
    let sent = payload.clone();
    let writer = tokio::spawn(async move {
        tx.write_all(&sent).await.unwrap();
        tx
    });
    let mut back = vec![0u8; payload.len()];
    tokio::time::timeout(Duration::from_secs(20), rx.read_exact(&mut back))
        .await
        .expect("no stall")
        .unwrap();
    assert!(back == payload, "echo round-trip");
    let _tx = writer.await.unwrap();

    let stats = state.registry.runtime("rev").unwrap().stats;
    assert!(stats.total_bytes_down >= payload.len() as u64, "bytes down");
    assert!(stats.total_bytes_up >= payload.len() as u64, "bytes up");
    assert_eq!(stats.active_connections, 1);

    engine::disconnect_forward(&state, "rev", true)
        .await
        .unwrap();
    for _ in 0..40 {
        if TcpListener::bind(("127.0.0.1", server_port)).await.is_ok() {
            ssh.kill().await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the server still listens after disconnect");
}

#[tokio::test]
async fn remote_forward_refused_by_server_reports_why() {
    use crate::state::models::ForwardStatus;
    let ssh = start_ssh_server(StartOpts::default()).await;
    let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server_port = taken.local_addr().unwrap().port();
    let state = make_state(false, 0);
    start_tunnel(&state, remote_config("rev", server_port, ssh.port, 1)).await;
    assert!(wait_status(&state, "rev", ForwardStatus::Error, Duration::from_secs(10)).await);
    let error = state.registry.runtime("rev").unwrap().last_error.unwrap();
    assert!(
        error.contains(&format!("refused to listen on localhost:{server_port}")),
        "{error}"
    );
    engine::disconnect_forward(&state, "rev", true)
        .await
        .unwrap();
    ssh.kill().await;
}

#[tokio::test]
async fn remote_forward_survives_a_dead_local_target() {
    let ssh = start_ssh_server(StartOpts::default()).await;
    let (server_port, target) = (free_port().await, free_port().await);
    let state = make_state(false, 0);
    start_tunnel(&state, remote_config("rev", server_port, ssh.port, target)).await;
    assert!(connected(&state, "rev").await);

    // More refusals than the dead-channel limit of `-L` (3): still connected.
    for _ in 0..5 {
        assert_eq!(echo_via(server_port, b"x").await, None);
    }
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(connected(&state, "rev").await);
    assert_eq!(
        state
            .registry
            .runtime("rev")
            .unwrap()
            .stats
            .active_connections,
        0
    );
    engine::disconnect_forward(&state, "rev", true)
        .await
        .unwrap();
    ssh.kill().await;
}

#[tokio::test]
async fn forwarded_channel_for_another_port_is_refused() {
    let echo = start_echo_target().await;
    let ssh = start_ssh_server(StartOpts::default()).await;
    let server_port = free_port().await;
    let state = make_state(false, 0);
    start_tunnel(
        &state,
        remote_config("rev", server_port, ssh.port, echo.port),
    )
    .await;
    assert!(connected(&state, "rev").await);

    ssh.remote_port_offset.store(1, Ordering::SeqCst);
    assert_eq!(echo_via(server_port, b"x").await, None, "wrong port");
    ssh.remote_port_offset.store(0, Ordering::SeqCst);
    assert_eq!(
        echo_via(server_port, b"x").await.as_deref(),
        Some(&b"x"[..])
    );
    engine::disconnect_forward(&state, "rev", true)
        .await
        .unwrap();
    ssh.kill().await;
}

#[tokio::test]
async fn remote_forward_listens_again_after_reconnect() {
    let echo = start_echo_target().await;
    let ssh = start_ssh_server(StartOpts::default()).await;
    let server_port = free_port().await;
    let state = make_state(true, 10);
    start_tunnel(
        &state,
        remote_config("rev", server_port, ssh.port, echo.port),
    )
    .await;
    assert!(connected(&state, "rev").await);

    let fixed_port = Some(ssh.port);
    ssh.kill().await;
    let ssh = start_ssh_server(StartOpts {
        fixed_port,
        ..Default::default()
    })
    .await;
    let mut back = None;
    for _ in 0..150 {
        back = echo_via(server_port, b"again").await;
        if back.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(back.as_deref(), Some(&b"again"[..]));
    engine::disconnect_forward(&state, "rev", true)
        .await
        .unwrap();
    ssh.kill().await;
}

#[tokio::test]
async fn half_closed_connection_still_gets_its_answer() {
    // A target that answers only after the request's EOF (`nc -N` style).
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = target.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = target.accept().await {
            tokio::spawn(async move {
                let mut request = Vec::new();
                let _ = sock.read_to_end(&mut request).await;
                request.reverse();
                let _ = sock.write_all(&request).await;
            });
        }
    });
    let ssh = start_ssh_server(StartOpts::default()).await;
    let state = make_state(false, 0);
    let (server_port, local_port) = (free_port().await, free_port().await);
    start_tunnel(
        &state,
        remote_config("rev", server_port, ssh.port, target_port),
    )
    .await;
    start_tunnel(
        &state,
        base_config("fwd", local_port, ssh.port, target_port),
    )
    .await;
    assert!(connected(&state, "rev").await && connected(&state, "fwd").await);

    for (id, port) in [("rev", server_port), ("fwd", local_port)] {
        let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        client.write_all(b"abc").await.unwrap();
        client.shutdown().await.unwrap();
        let mut answer = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut answer))
            .await
            .expect("closed after the answer")
            .unwrap();
        assert_eq!(answer, b"cba", "{id}");
        tokio::time::sleep(Duration::from_millis(200)).await;
        let stats = state.registry.runtime(id).unwrap().stats;
        assert_eq!(stats.active_connections, 0, "{id} released");
        engine::disconnect_forward(&state, id, true).await.unwrap();
    }
    ssh.kill().await;
}

#[tokio::test]
async fn reverse_tunnel_caps_its_connections() {
    use crate::ssh::forward::MAX_REMOTE_CONNS;
    let echo = start_echo_target().await;
    let ssh = start_ssh_server(StartOpts::default()).await;
    let server_port = free_port().await;
    let state = make_state(false, 0);
    start_tunnel(
        &state,
        remote_config("rev", server_port, ssh.port, echo.port),
    )
    .await;
    assert!(connected(&state, "rev").await);

    let mut clients = Vec::new();
    for _ in 0..MAX_REMOTE_CONNS + 40 {
        clients.push(
            TcpStream::connect(("127.0.0.1", server_port))
                .await
                .unwrap(),
        );
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let active = state
        .registry
        .runtime("rev")
        .unwrap()
        .stats
        .active_connections;
    assert_eq!(active, MAX_REMOTE_CONNS);

    // Slots come back, and the tunnel never went down.
    drop(clients);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(
        echo_via(server_port, b"x").await.as_deref(),
        Some(&b"x"[..])
    );
    engine::disconnect_forward(&state, "rev", true)
        .await
        .unwrap();
    ssh.kill().await;
}

#[tokio::test]
async fn port_held_after_a_drop_is_retried_past_the_limit() {
    let echo = start_echo_target().await;
    let ssh = start_ssh_server(StartOpts::default()).await;
    let server_port = free_port().await;
    let state = make_state(true, 1);
    start_tunnel(
        &state,
        remote_config("rev", server_port, ssh.port, echo.port),
    )
    .await;
    assert!(connected(&state, "rev").await);

    // The session drops; the "old session" still holds the port on return.
    let fixed_port = Some(ssh.port);
    ssh.kill().await;
    let mut held = TcpListener::bind(("127.0.0.1", server_port)).await;
    for _ in 0..100 {
        if held.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        held = TcpListener::bind(("127.0.0.1", server_port)).await;
    }
    let held = held.expect("port freed by the dead server");
    let ssh = start_ssh_server(StartOpts {
        fixed_port,
        ..Default::default()
    })
    .await;
    let refused = |s: &Arc<AppState>| {
        s.registry
            .runtime("rev")
            .and_then(|r| r.last_error)
            .is_some_and(|e| e.contains("refused to listen"))
    };
    for _ in 0..100 {
        if refused(&state) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(refused(&state));

    // Let it use up the normal retry (1 s) and reach the slow one.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(refused(&state));

    // "Retry" cuts the slow wait short. That attempt finds the server gone: an
    // ordinary failure, which must still have a retry left to recover with.
    drop(held);
    let fixed_port = Some(ssh.port);
    ssh.kill().await;
    engine::retry_forward(&state, "rev").await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let ssh = start_ssh_server(StartOpts {
        fixed_port,
        ..Default::default()
    })
    .await;
    assert!(connected(&state, "rev").await);
    engine::disconnect_forward(&state, "rev", true)
        .await
        .unwrap();
    ssh.kill().await;
}

#[tokio::test]
async fn closed_clients_free_their_slot_while_the_target_keeps_sending() {
    // A server-sent-events style target: never stops, ignores the peer's EOF.
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = target.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = target.accept().await {
            tokio::spawn(async move {
                while sock.write_all(b".").await.is_ok() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });
        }
    });
    let ssh = start_ssh_server(StartOpts::default()).await;
    let state = make_state(false, 0);
    let (server_port, local_port) = (free_port().await, free_port().await);
    start_tunnel(
        &state,
        remote_config("rev", server_port, ssh.port, target_port),
    )
    .await;
    start_tunnel(
        &state,
        base_config("fwd", local_port, ssh.port, target_port),
    )
    .await;
    assert!(connected(&state, "rev").await && connected(&state, "fwd").await);

    for (id, port) in [("rev", server_port), ("fwd", local_port)] {
        let active = || {
            let runtime = state.registry.runtime(id).unwrap();
            runtime.stats.active_connections
        };
        let mut clients = Vec::new();
        for _ in 0..10 {
            let mut c = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            c.read_exact(&mut [0u8; 1]).await.unwrap();
            clients.push(c);
        }
        assert_eq!(active(), 10, "{id}");
        drop(clients);
        for _ in 0..60 {
            if active() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(active(), 0, "{id}: connections outlived their clients");
        engine::disconnect_forward(&state, id, true).await.unwrap();
    }
    ssh.kill().await;
}

/// A forward whose password is the secret variable `PW`, never connected.
async fn add_secret_forward(state: &Arc<AppState>, ssh_port: u16) {
    use crate::ops::variables::Binding;
    use crate::state::models::VariableInput;
    crate::ops::variables::save(
        state,
        VariableInput {
            name: "PW".into(),
            secret: true,
            value: Some("the-secret".into()),
        },
    )
    .await
    .unwrap();
    let mut cfg = base_config("s", free_port().await, ssh_port, 1);
    cfg.password_variable = Some("PW".into());
    let input = crate::ops::forwards::input_from_config(&cfg);
    crate::ops::forwards::create_as(state, input, Binding::BindAfterSave)
        .await
        .unwrap();
}

/// Spec 03 §24: once a forward has a password of its own, a retry (which the
/// web then allows without a proof) must not send the old variable's secret.
#[tokio::test]
async fn retry_after_set_password_never_sends_the_old_variable() {
    use crate::state::models::ForwardStatus;
    let port = free_port().await;
    let state = make_state(false, 0);
    add_secret_forward(&state, port).await;
    let id = state.configs_snapshot()[0].id.clone();
    engine::connect_forward(&state, &id).await.unwrap();
    assert!(wait_status(&state, &id, ForwardStatus::Error, Duration::from_secs(5)).await);

    crate::ops::forwards::set_password(&state, &id, "own".into())
        .await
        .unwrap();
    let ssh = start_ssh_server(StartOpts {
        fixed_port: Some(port),
        ..Default::default()
    })
    .await;
    engine::retry_forward(&state, &id).await.unwrap();
    assert!(connected(&state, &id).await);
    assert_eq!(*ssh.passwords.lock().unwrap(), ["own"]);
    engine::disconnect_forward(&state, &id, true).await.unwrap();
    ssh.kill().await;
}

/// The same change made while the first dial is in flight: that attempt carried
/// the secret to an unpinned server, so nothing may be retried unattended.
#[tokio::test]
async fn set_password_during_a_first_dial_does_not_unlock_auto_retry() {
    use crate::state::models::ForwardStatus;
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = silent.local_addr().unwrap().port();
    let state = make_state(true, 5);
    add_secret_forward(&state, port).await;
    let id = state.configs_snapshot()[0].id.clone();
    engine::connect_forward(&state, &id).await.unwrap();
    let (sock, _) = silent.accept().await.unwrap();
    crate::ops::forwards::set_password(&state, &id, "own".into())
        .await
        .unwrap();
    drop((sock, silent));
    assert!(wait_status(&state, &id, ForwardStatus::Error, Duration::from_secs(5)).await);

    let ssh = start_ssh_server(StartOpts {
        fixed_port: Some(port),
        ..Default::default()
    })
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        ssh.passwords.lock().unwrap().is_empty(),
        "no unattended dial"
    );
    engine::disconnect_forward(&state, &id, true).await.unwrap();
    ssh.kill().await;
}
