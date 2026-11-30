# AGENT.md — renode-tui

## What's this?

`renode-tui` is a terminal-based frontend for [Renode](https://github.com/renode/renode),
an alternative to the official web UI ([renode-ui](https://github.com/antmicro/renode-ui)).
It speaks Renode's [ws-api protocol](https://github.com/antmicro/renode-ws-api) over WebSockets.

- Language: **Rust, stable toolchain, edition 2024** (`rustc 1.100.1` known-good).
- TUI: **Ratatui 0.30** + `crossterm` (with `event-stream`) + `tokio` (full) + `color-eyre`.
- Renode itself is a **git submodule** at `renode/` — do not edit files under `renode/`.
  It is the protocol/server reference, not our code.

## How to run Renode server

```sh
./renode/renode --server-mode --server-mode-port <PORT>
```

- The `renode/build.sh` script builds `output/bin/{Release,Debug}/Renode.dll` via `dotnet`.
- The `renode/renode` script runs `output/bin/{Release,Debug}/Renode.dll` via `dotnet`.
- Relevant options (`renode/src/Infrastructure/src/UI/Options.cs`, `renode/src/Renode/Program.cs`):
  - `--server-mode` — expose `localhost:port/proxy` instead of opening a window.
  - `--server-mode-port` — default `21234` (falls back to scanning `21234–31234`).
  - `--server-mode-work-dir` — default `working-dir` (per-connection workspace dir).
- Default WS base the TUI should target: `ws://localhost:21234`.
- Protocol version is currently `1.11.0` (see below). Always check compatibility.

## Repo layout

```text
renode-tui/
  src/
    main.rs    # #[tokio::main], ratatui::init(), App::new().run()
    app.rs     # App state machine (Prompt -> Connecting -> Main/Error) + per-pane pumps
    event.rs   # EventHandler: Tick (30 FPS) + Crossterm + App events via mpsc
    ui.rs      # impl Widget for &App (connection prompt, tab bar, tiled panes)
  renode-tui-wm/  # tabbed tiling window manager (split tree + tabs + focus)
  renode-ws-api-rs/  # ws-api client lib (proxy session + monitor/logs streams)
  Cargo.toml / Cargo.lock
  renode/      # SUBMODULE — read-only reference (C# server, TS client, Svelte UI)
  .github/workflows/ci.yml  # cargo fmt --check, clippy, docs
```

`src/` implements the connection prompt plus a tabbed tiling workspace backed by
`renode-tui-wm` (split tree + tabs + focus) and `renode-ws-api-rs`
(`vt100` parsers + cell rendering in `ui.rs`).
Terminal state lives in shared backends (one connection, parser, and
scrollback per endpoint kind); panes are views onto a backend, so splits
show full history instantly and closing a pane never drops history.
Each pane keeps its own scrollback viewport into the shared buffer.
UART panes also auto-open on the server's `uart-opened` event.
A dropped stream (e.g. the server disposes UART connections on `clear`)
reconnects with backoff instead of dropping to the error screen; only a dead
`/proxy` session does that. On `clear-command` UART panes close outright
(their backends are dropped — fresh UARTs auto-open via `uart-opened`).
Key bindings: `Ctrl-B` prefix then `←/→/↑/↓`/`o`/`1`-`9` switches pane/tab
(tmux-style, so terminals never lose keys), `a`/`z` select parent group /
descend back (split panes show a yellow border when their group is selected),
`%`/`"` splits, `x` closes a pane (or the whole selected group), `c`/`&`
new/close tab, `p` opens a command palette (fuzzy search over commands
including UART connect), `Shift`+arrows moves panes/groups i3-style (swap,
relocate into nested splits, or bubble out at edges), `Ctrl`+arrows resizes
borders — navigation repeats without re-arming while its modifier is held
(`Shift` = move, `Ctrl` = resize; plain arrows keep moving focus for 1s),
`Ctrl-B PgUp` enters scrollback mode
(`↑↓/PgUp/PgDn` navigate, `q`/`Esc` exits), mouse click focuses and the wheel
scrolls, keystrokes go straight to the focused terminal
(xterm sequences: arrows/Home/End, `Ctrl+letter`, F-keys), `Ctrl-C` quits.

## ws-api protocol reference (reimplement in Rust)

### Transport / envelope

Server core: `renode/src/Renode/WebSockets/WebSocketAPI.cs`
(`Version = "1.11.0"`, endpoint `/proxy`, multi-connection allowed).

- Connect: `ws://<host>:<port>/proxy/<workspace>` (`workspace` becomes server CWD;
  empty string is what the official UI uses — see `mount.ts:registerWSProxy`).
- Request (client → server), JSON:
  ```json
  { "action": "<name>", "payload": { "...": "..." }, "version": "1.11.0", "id": 1 }
  ```
  `payload` keys map 1:1 to C# handler method params by name
  (`WebSocketAPI.cs:HandleRequest`).
- Response (server → client), JSON:
  ```json
  { "version": "1.11.0", "status": "success", "id": 1, "data": {} }
  { "version": "1.11.0", "status": "failure", "id": 1, "error": "..." }
  ```
- Event (server → client, no `id`), JSON:
  ```json
  { "version": "1.11.0", "event": "<name>", "data": {} }
  ```
- TS client behavior to mirror (`renode/ws-api/ts/src/index.ts`, `RenodeProxySession`):
  - Incrementing numeric `id` per request, `Map<id, callback>`.
  - Default timeout 60 s (`exec-monitor` uses 10 s).
  - Validate response with a schema, throw on `status !== success`.
  - Semver check: `server.major == client.major && server.minor >= client.minor`
    (`version.ts:isServerCompatible`). Reject otherwise.

### Actions (server authoritative)

From `renode/src/Renode/WebSockets/Providers/EmulationInfoProvider.cs`
and `FilesystemProvider.cs`. TS wrappers in `renode/ws-api/ts/src/index.ts`:

| `action` | payload | returns (`schema.ts`) |
|---|---|---|
| `kill` | `{ name: "renode" }` | `{}` |
| `status` / `command` | `{ _: ... }` (stub, empty response) | `{}` |
| `exec-renode` | `{ command, args }`, commands: `machines` (no args), `peripherals`/`uarts`/`buttons`/`leds`/`spis` (`{ machine }`), `button-set` (`{ machine, peripheral, value: bool }`) | `string[]` or `{name, types[]}[]`; `button-set` → `"ok"` |
| `sensor-list` | `{ machine }` | `{name, measurands: Record<string, string[]>}[]` |
| `sensor-source-read` | `{ machine, peripheral, measurand, type: raw\|percent\|discrete }` | `{ type, value }` |
| `sensor-source-set` / `sensor-source-set-relative` | same + `{ data }` | `"ok"` |
| `exec-monitor` | `{ commands: string[] }` | `string[]` (monitor output lines) |
| `term-resize` | `{ endpoint, width, height }` | `"ok"` |
| `fs/list` | `{ args: [path] }` | `{name, isfile, islink}[]` |
| `fs/stat` | `{ args: [path] }` | `{size, isfile, ctime, mtime}` |
| `fs/dwnl`, `fs/getui` | `{ args: [path] }` / `{}` | base64 `string` |
| `fs/upld` | `{ args: [path], data: base64 }` | `{ path }` |
| `fs/remove` | `{ args: [path] }` | `{ path }` |
| `fs/move`, `fs/copy` | `{ args: [from, to] }` | `{ from, to }` |
| `fs/fetch` | `{ args: [url] }` | `{ path }` |
| `fs/zip` | `{ args: [url] }` | `{ path }` |
| `fs/mkdir` | `{ args: [path] }` | `{}` |
| `tweak/socket` | `{ args: [path] }` (replace analyzers) | `{}` |
| `filter-events` | `{ args: [eventName...] }` — TS-only surface; **no C# handler exists** (server ignores unknown actions). Treat as optional/client-side. | `{}` |

Zod schemas in `renode/ws-api/ts/src/schema.ts` are the exact wire-shape spec —
port them to `serde` structs (note: CAN frame has `Id: int`, `Data: base64`,
`DecodedMessage: nullable`).

### Events

C# source: `EmulationInfoProvider.cs:418-443`. TS names in `events.ts`:

- `uart-opened` `{ name, machineName }`
- `display-opened` `{ name, machineName }`
- `can-opened` `{ hubName }`
- `spi-opened` `{ name, machineName }`
- `led-state-changed` `{ machineName, name, value }`
- `button-state-changed` `{ machineName, name, value }`
- `renode-quitted` (empty), `clear-command` (empty)
- `ui-command` `{ action, arguments }`

TS dispatches by `event` key to a listener list; unknown events log an error.
Rust equivalent: a `broadcast`/`mpsc` fan-out or callback registry keyed by event name.

### Raw streaming endpoints (NOT `/proxy`)

Separate plain/binary WebSockets, one per resource
(see `renode/src/UI/frontend/src/lib/utils.ts:typeToEndpoint`,
`WebSocketUartServer`, `WebSocketVideoAnalyzer`, `WebSocketStreamProxy`):

- `ws://host:port/monitor` — text, Renode monitor console.
- `ws://host:port/logs` — text, Renode logs.
- `ws://host:port/uart/{machine}/{uart}` — text, UART bytes.
- `ws://host:port/display/{machine}/{display}` — **binary video** (see below).
- `ws://host:port/can/{hub}` — CAN frames (JSON per `CANFrameSchema`).
- `ws://host:port/spi/{machine}/{spi}` — SPI exchanges (JSON per `SpiExchangeSchema`).
- `ws://host:port/run/...` — gdb proxy (`WebSocketStreamProxy`, spawns `gdb-multiarch`).

The official UI opens these lazily per panel (`openSocket`/`getSocketConsole`
in `store.svelte.ts`, `binaryType = 'arraybuffer'`).

### Display video binary format

Spec: `renode-ws-api/ts/src/video.ts` (`DisplayDecoder`); encoder documented in
`WebSocketVideoAnalyzer`. Message types (first byte): `1 = Config`, `2 = Frame`,
`3 = Stats`.

- Config: `u8 type=1, u16LE width, u16LE height, u8 tileSize, u8 formatLen, format[formatLen]` (utf-8).
- Frame: `u8 type=2, deflate-raw(compressed tiles)` — tiles applied over running
  framebuffer; bitmask of `tileCount` bits first, then changed tiles row-major.
  Frames must be decoded **in order** (TS serializes via a promise queue).
- Stats: `u8 type=3, f32LE framesPerSecond` (~1/s).

### Sensors

Types/conversions in `renode/ws-api/ts/src/sensor.ts` (port the scaling!):
`temperature /1e3 °C`, `acceleration vec3 /1e6 g`, `angular-rate vec3 /1e5 rad/s`,
`voltage /1e6 V`, `ecg nV`, `humidity /1e3 %RH`, `pressure /1e3 Pa`,
`magnetic-flux-density nT`, `illuminance /1e3 lx`, percent `/1e3 %`, discrete `string`.

## Official UI reference (feature parity guide)

`renode/src/UI/frontend/src/` (Svelte + dockview):

- `lib/store.svelte.ts` — `RenodeProxySession` singleton, socket factory, panel registries
  (`openPanelsManager`, `openDisplaysManager`, `openCansManager`, `openSpisManager`).
- `lib/components/dockview/mount.ts` — connection flow (`tryConnect`), panel creation,
  event→panel wiring (`uart-opened` → UART panel, etc.).
- `lib/utils.ts` — panel list: `Monitor`, `Renode Logs`, `UARTs`, `Sensors`,
  `Displays`, `CAN`, `SPI` (+ `Empty`, prefs, docs).
- `lib/components/panels/` — per-panel behavior to mirror in TUI panes
  (`Term.svelte`/`ExtendedHterm.ts` for terminals, `Sensors.svelte`,
  `display/DisplayView.svelte`, `CAN.svelte`, `SPI.svelte`).

## Rust implementation guidance

- Reimplement `RenodeProxySession` as a Rust `WsApiClient`:
  - Suggested crates: `tokio-tungstenite` (WS), `serde` + `serde_json` (envelope;
    untagged enum on `status`/`event` vs `id`), `semver` (compat check),
    `base64`, `flate2` (video `deflate-raw` inflate), `thiserror`/`color-eyre`.
    Check `Cargo.lock`-era versions; prefer what is already cached.
  - Structure suggestion: `src/ws/{client.rs, actions.rs, events.rs, schema.rs, sensors.rs, video.rs}`.
    The `renode-ws-api-rs` package version tracks the protocol major.minor
    (`PROTOCOL_VERSION` comes from `CARGO_PKG_VERSION`); enforce the semver rule on every response.
  - Request path: `HashMap<u32, oneshot::Sender>` + atomic `id`, per-request `tokio::time::timeout`.
    Read loop splits `id`-responses vs `event`-messages (same as `onData` in TS).
  - Streaming endpoints: separate lightweight WS connections with text/binary handling;
    video needs the ordered tile decoder from `video.ts`.
- TUI: keep the existing `App`/`EventHandler` pattern (`event.rs`); add a
  `WsEvent` variant bridged from the WS read loop via the existing `mpsc` channel.
  One widget/pane per official-UI panel; `Monitor` console is the MVP.
- Do not add async runtimes other than `tokio`; do not spawn threads for WS IO —
  use tokio tasks like `event.rs:EventTask` does.

## Workflow / conventions

- Build/check: `cargo build`, `cargo test`, `cargo fmt -- --check`, `cargo clippy -- -D warnings`
  (CI enforces fmt + clippy + docs; see `.github/workflows/ci.yml`).
- Network sandbox: Renode downloads/binaries need explicit host grants; prefer running an
  already-built local Renode (`./renode/renode --help`) over fetching.
- Never commit `renode/` submodule changes or `target/` output (`.gitignore` covers `target/`).
- Keep changes minimal and scoped; update this file if the protocol version or endpoint list changes.
