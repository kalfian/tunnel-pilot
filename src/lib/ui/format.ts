import type { ForwardConfig } from "../types";

/**
 * Pure formatters for technical/numeric values rendered in the mono stack
 * (spec 05 §4.3, design-tokens §4). Kept side-effect-free so they're unit
 * testable and reused across the card, stat chips, and log view.
 */

/** Human byte count, base-1000 (matches v1 + `ls -h` intuition). */
export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB", "PB"];
  const exp = Math.min(units.length - 1, Math.floor(Math.log10(bytes) / 3));
  const value = bytes / Math.pow(1000, exp);
  const digits = exp === 0 ? 0 : value >= 100 ? 0 : value >= 10 ? 1 : 2;
  return `${value.toFixed(digits)} ${units[exp]}`;
}

/** Compact uptime from an RFC3339 start timestamp. `2h 14m`, `41s`, `3d 2h`. */
export function formatUptime(connectedSince: string | null): string {
  if (!connectedSince) return "—";
  const startMs = Date.parse(connectedSince);
  if (Number.isNaN(startMs)) return "—";
  const secs = Math.max(0, Math.floor((Date.now() - startMs) / 1000));
  const d = Math.floor(secs / 86400);
  const h = Math.floor((secs % 86400) / 3600);
  const m = Math.floor((secs % 3600) / 60);
  const s = secs % 60;
  if (d > 0) return `${d}d ${h}h`;
  if (h > 0) return `${h}h ${m}m`;
  if (m > 0) return `${m}m ${s}s`;
  return `${s}s`;
}

/** Latency in ms, or an em dash when we have no sample yet. */
export function formatLatency(ms: number | null): string {
  if (ms === null || !Number.isFinite(ms)) return "—";
  return `${Math.round(ms)} ms`;
}

/** The fields that make up a tunnel's route. */
export type Route = Pick<
  ForwardConfig,
  "direction" | "localBindAddress" | "localPort" | "remoteHost" | "remotePort"
>;

/**
 * `listener → target`, whichever side listens: this machine for a local
 * tunnel, the SSH server for a reverse one.
 */
export function formatRoute(r: Route): string {
  if (r.direction === "remote") {
    return `${formatHostPort(r.remoteHost, r.remotePort)} → ${formatHostPort(r.localBindAddress, r.localPort)}`;
  }
  return `${r.localBindAddress}:${r.localPort} → ${r.remoteHost}:${r.remotePort}`;
}

/** The port clients connect to, on whichever side listens. */
export function listenPort(r: Route): number {
  return r.direction === "remote" ? r.remotePort : r.localPort;
}

/** A reverse route in words, for tooltips and screen readers. */
export function describeReverseRoute(r: Route): string {
  return `Reverse tunnel: the SSH server listens on ${formatHostPort(r.remoteHost, r.remotePort)} and delivers to ${formatHostPort(r.localBindAddress, r.localPort)}`;
}

/** Extra words that find a reverse tunnel in the filter and the palette. */
export function directionKeywords(r: Pick<ForwardConfig, "direction">): string {
  return r.direction === "remote" ? "reverse remote" : "";
}

/** `host:port`, bracketing a bare IPv6 address (`[::1]:22`). */
export function formatHostPort(host: string, port: number): string {
  const h = host.includes(":") && !host.startsWith("[") ? `[${host}]` : host;
  return `${h}:${port}`;
}

/**
 * A pin's RFC3339 timestamp as a short local date + time ("6 Nov 2026, 14:03").
 * Falls back to the raw string when it does not parse.
 */
export function formatPinnedAt(rfc3339: string): string {
  const d = new Date(rfc3339);
  if (Number.isNaN(d.getTime())) return rfc3339;
  return d.toLocaleString(undefined, {
    year: "numeric",
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
}
