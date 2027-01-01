# Tunnel Pilot (v2)

Cross-platform SSH port-forwarding manager (local `-L` and reverse `-R`, spec 03 §25) (macOS, Windows, Linux). Lives in the
system tray — no Dock icon on macOS by default; the webview is destroyed while the window
is hidden so idle footprint stays small.

**Stack:** Rust + Tauri v2 backend, Svelte 5 + TypeScript + Vite frontend. SSH via
`russh` 0.67 (pure-Rust async on tokio). State persisted as JSON in the OS app-config dir;
passwords in the OS keychain (`keyring`) with a plaintext-fallback file when no keychain is
available. Signed self-updates via `tauri-plugin-updater` (minisign).

> The `spec/` directory is the authoritative contract for this rewrite. This file is the
> at-a-glance brief; deep detail lives in the spec. Start at `spec/00-README.md`, then
> `spec/02-ARCHITECTURE.md` (IPC/event catalog + module tree) and `spec/AGENTS.md`
> (the detailed conventions every agent must follow). `spec/PROGRESS.md` tracks build state.

## Quick Reference

- **Bundle identifier**: `com.kalfian.tunnelpilot` (`tauri.conf.json`; duplicated as `cli::IDENTIFIER`)
- **App version**: 2.6.0
- **Toolchain**: Rust via rustup (do not use asdf-rust) · Node + pnpm via asdf

### CLI

The app binary is also the CLI (`tunnel-pilot list|status|connect|…`, spec 03 §20). It puts
itself on `$PATH` — first run symlinks `tunnel-pilot` into `~/.local/bin` when that is
writable (`settings.autoInstallCli`), Settings exposes install/remove, and
`tunnel-pilot install-cli|uninstall-cli` do the same from a shell. A `target/` build is
refused (`TUNNEL_PILOT_ALLOW_DEV_SHIM=1` overrides for testing).

**Two products, one codebase** (spec 03 §21–22, identical features): `tunnel-pilot`
(desktop, feature `gui`, `src/main.rs`) and `tunnel-pilot-cli` (server, feature `server`,
`src/bin/tunnel-pilot-cli.rs`, own config `com.kalfian.tunnelpilot.cli`). The server runs
`daemon [--web]` (headless `AppState` owner; web UI = the same Svelte app over HTTP +
WebSocket on `127.0.0.1:1855`, admin login required), `service install|uninstall|status`
(systemd/launchd) and `web set-password`. All command logic lives in Tauri-free `ops/`;
`commands/*` are thin Tauri wrappers and `ops/dispatch.rs` is the web binding. Desktop-only
modules are `#[cfg(feature = "gui")]`. Install/uninstall: `docs/install.sh`,
`docs/uninstall.sh`, `docs/cli/install.sh`, `docs/cli/uninstall.sh`.

### Dev commands

```bash
pnpm install                 # frontend deps
pnpm tauri dev               # run app (Rust core + Vite HMR)
pnpm tauri build             # release bundle for the current OS

# Frontend (from repo root)
pnpm check                   # svelte-check / tsc
pnpm lint                    # prettier --check + eslint
pnpm test                    # vitest (component/unit)
pnpm build:web               # web UI bundle (dist-web/) embedded by tunnel-pilot-cli
pnpm dev:web                 # web UI dev server, proxies /api to a running `daemon --web`

# Rust (from src-tauri/)
cargo build
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt
# Server product (must stay green too — CI job `cli-headless`); `pnpm build:web` first
# to embed the web UI (without it the server still builds and explains the missing UI)
cargo clippy --no-default-features --features server --all-targets -- -D warnings
cargo test --no-default-features --features server
```

### CLI (macOS/Linux — talks to the RUNNING app or daemon over its control socket)

```bash
"/Applications/Tunnel Pilot.app/Contents/MacOS/tunnel-pilot" list
sudo ln -sf "/Applications/Tunnel Pilot.app/Contents/MacOS/tunnel-pilot" /usr/local/bin/tunnel-pilot
tunnel-pilot connect prod-db --json    # exits 0 connected / 5 error / 6 timeout / 3 app not running
```

## Project Structure

```
src/                                  # Svelte 5 + TS frontend (presentation only)
  main.ts                             # mount app, hydrate on boot, subscribe to events
  App.svelte                          # shell: tab nav (Connections/Logs/Settings) + palette
  app.css
  lib/
    ipc.ts                            # typed wrappers over invoke() — one fn per command (contract)
    events.ts                         # typed listen() subscriptions -> store updates
    types.ts                          # TS types mirroring Rust models (04-DATA-MODEL.md)
    hydrate.ts                        # app_hydrate() reconciliation into stores
    fuzzy.ts                          # command-palette fuzzy match
    validation.ts                     # ForwardForm validation
    components/                       # ConnectionRow/List, ForwardForm, CommandPalette, TrayPopover, ...
    routes/                           # ConnectionsView, LogsView, SettingsView
    stores/                           # forwards, groups, settings, logs, updater, palette, ...
    ui/                               # design-system primitives (Button, Dialog, Input, Menu, Icon, ...)
  styles/                            # tokens.css, base.css

src-tauri/                            # Rust + Tauri v2 core (owns tray, tokio, SSH, state)
  Cargo.toml  tauri.conf.json  build.rs  icons/
  src/
    main.rs                           # entrypoint: builder, plugins, setup, run
    lib.rs                            # shared for integration tests
    error.rs                          # AppError (thiserror), serde-serializable across IPC
    events.rs                         # event name constants + payload structs (Rust -> FE)
    logging.rs                        # tracing setup + LogEntry buffer bridge
    state/                            # AppState, tunnel_registry, settings_state, log_buffer
    ssh/                              # engine (per-tunnel supervisor), client, forward, health, reconnect, wake, stats
    storage/                          # config_file (atomic RMW), migration (v1->v2), backup
    credentials/                      # keychain via keyring; plaintext fallback + warning flag
    tray/                             # dynamic count icon + native menu build/rebuild
    window/                           # hide-on-close, show/focus, single-instance re-show
    platform/                         # dock/activation policy, autostart, notifications
    updater/                          # tauri-plugin-updater wiring; check/download/install
    commands/                         # thin #[tauri::command] handlers: forwards, groups, settings, logs, backup, updater, app
    cli/                              # local control socket + CLI client (subcommand dispatch from main.rs)
    bin/tunnel-pilot-cli.rs           # server product entry (feature `server`)
    web/                              # web UI server: auth, sessions, router, embedded assets (feature `server`)
    daemon/                           # headless AppState owner + systemd/launchd service (unix, `server`)
    ops/                              # Tauri-free service fns for every command + web dispatcher

assets/icons/                         # tray icons (idle grey + numbered 1-9), app + menu icons (embedded via include_bytes!)
docs/                                 # landing page (GitHub Pages) + screenshots + install scripts
spec/                                 # full v2 spec package (00-07 + AGENTS.md + design-tokens.md + PROGRESS.md)
```

## Architecture & Conventions

The full rules live in `spec/AGENTS.md`; do not duplicate them here. The essentials:

- **The IPC contract is the source of truth.** Every backend capability is a
  `#[tauri::command]` with a typed wrapper in `src/lib/ipc.ts` and a matching TS type in
  `src/lib/types.ts`. Never call `invoke()` with raw strings from components. Rust structs
  use `#[serde(rename_all = "camelCase")]`; TS types are camelCase. See the command/event
  catalog in `spec/02-ARCHITECTURE.md` §6/§7 — changing the IPC surface means updating the
  Rust command, the `invoke_handler`, `ipc.ts`, `types.ts`, and the §6/§7 tables together.
- **State ownership**: Rust `AppState` is the single source of truth. Svelte stores are
  read-through mirrors kept in sync by events; a window reopen must fully rehydrate via
  `app_hydrate()`. The frontend holds no authoritative tunnel state.
- **SSH engine**: one long-lived per-tunnel supervisor task that owns its russh session and
  loops across reconnect attempts (stable `JoinHandle`). Two-level `CancellationToken`
  (durable parent + per-attempt child); disconnect = cancel parent + await join before
  releasing the port. Liveness comes from russh keepalive + the session-future signal — no
  app-level ping-failure counter. A single shared 3s sampler emits `tunnel://stats`.
- **Guarded state machine**: 5-state status (disconnected/connecting/connected/
  disconnecting/error) written only via `set_status` under the registry lock — supervisor
  owns connecting/connected/error, command handler owns disconnecting/disconnected.
- **Rust style**: tokio only, never block the runtime; no `unwrap()`/`expect()` in prod
  code; `Result<T, AppError>` return types; `tracing` for logs. `cargo fmt` +
  `cargo clippy -D warnings` must pass.
- **Svelte/TS style**: strict mode, no `any`; components are presentational (props in,
  store-writes/events out) and never call `invoke()` directly. Visual details (tokens,
  spacing, states) are owned by the design spec (`spec/05-UI-UX-SPEC.md` +
  `spec/design-tokens.md`).
- **CLI control socket**: `cli/` serves NDJSON over a Unix socket at `<appConfigDir>/cli/cli.sock`
  (0700 dir / 0600 socket, `#[cfg(unix)]`). It is a second *driver* of the same service fns
  (`ssh::engine::*`, `run_start_all`/`run_stop_all`) — not a second state owner, and it adds
  no `#[tauri::command]` and no event. No secret crosses it (`hasStoredPassword` flag only).
  See `spec/02-ARCHITECTURE.md` §9 + `spec/03-TECH-SPEC.md` §20.
- **Variables** (spec 03 §24): plain ones render into `sshUsername` as `{{NAME}}`, secret
  ones are a forward's `passwordVariable` (value in the credential store under `var:<NAME>`,
  never returned anywhere). Resolved at dial time in `ops/variables.rs`; roles never mix.
- **Tray/window**: native tray menu rebuilt on state change; dynamic icon (idle grey / blue
  badge with connection count, clamp 9). macOS uses `LSUIElement=true` with runtime
  activation-policy switching — window shown ⇒ Regular policy (Dock visible), hidden ⇒
  Accessory (tray only).

## Security (non-negotiable)

- **No secrets in config when a keychain is available.** Passwords go to the OS keychain via
  `credentials/`; the config JSON stores only `hasStoredPassword`. Plaintext fallback lives
  in a separate secrets file (with a visible UI warning) only when no keychain exists —
  never in the main config or backups.
- **Never** log, emit over IPC, include in `copy_ssh_command`, or write to backups any
  password. Use placeholders when a value must be referenced (org policy: no credentials in
  output).
- **Signed updates only**: `tauri-plugin-updater` with the embedded minisign public key; the
  private key lives solely in CI secrets. Never weaken signature verification.
- macOS is deliberately **unsandboxed** — do not add App Sandbox without a spec change.

## Branch & Release Model

- Active work is on branch **`rewrite/tauri`**. The Flutter v1 app has been removed; the
  last Flutter build is archived at tag **`v1.4.2-flutter-final`**.
- **Never `git push` from the CLI.** Commit locally; releases are tag-triggered in CI
  (push tag `v2.*` → `tauri-release.yml`). See `spec/06-MIGRATION-REPO.md`.
