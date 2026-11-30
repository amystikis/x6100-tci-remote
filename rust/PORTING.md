# Porting x6100-tci-remote to Rust

The Python app (`../src/x6100_remote`) stays untouched and is the reference. Port behaviour faithfully: read the
Python module (and its tests) in full before writing the Rust one. No `unsafe` (`#![forbid(unsafe_code)]` in both
crates). Do not change the public signatures in the scaffold without telling the other porters (they compile
against them); adding private helpers, fields and extra pub items is fine.

Build / test: `cd rust && cargo build --workspace && cargo test --workspace`. `x6100-core` must keep zero GUI
dependencies (it is the CI "core" job).

## Stack (fixed)

tokio + tokio-tungstenite (websockets), iced **0.14** (features `canvas`, `image`, `tokio`), cpal 0.18 (audio),
hound (WAV), serde + serde_json + toml + directories (settings), clap 4 (CLI), tracing (logs), interprocess 2
(local socket IPC), rfd 0.18 (file/folder dialogs), opener (open the recordings folder), regex, thiserror, chrono,
rand. Versions are pinned in `rust/Cargo.toml` `[workspace.dependencies]`; use `x.workspace = true` in crates.

iced 0.14 API facts (checked against the source in `~/.cargo/registry/src/*/iced*-0.14*`):
- `iced::application(boot, update, view)` where `boot: Fn() -> (State, Task<Message>)`, then `.title()`,
  `.theme()`, `.subscription()`, `.window(window::Settings { exit_on_close_request: false, .. })`, `.run()`.
  `main_window::run` already does this (boot is taken from a `Mutex<Option<Boot>>`).
- `Subscription::run_with(data: impl Hash, fn(&data) -> Stream)` (fn pointer, no captures);
  `iced::time::every(Duration)`; `iced::keyboard::listen()` (→ `keyboard::Event`, `KeyPressed { repeat, .. }`);
  `iced::window::events()` (→ `(Id, window::Event)`, `Focused`/`Unfocused`/`CloseRequested`) and
  `iced::window::close_requests()`; `iced::exit()`.
- `canvas::Program<Message>`: `type State: Default`; `update(&self, &mut State, &Event, Rectangle, Cursor) ->
  Option<canvas::Action<Message>>`; `draw(&self, &State, &Renderer, &Theme, Rectangle, Cursor) -> Vec<Geometry>`;
  `canvas::Cache::{new, clear, draw(renderer, size, |frame| ..)}`.
- `image::Handle::from_rgba(w, h, bytes)`; `Theme::custom(name, Palette { background, text, primary, success,
  warning, danger })`; `button::Style { background, text_color, border, shadow, snap }`.

## Module mapping and ownership

| Python | Rust | Owner |
|---|---|---|
| `tci/protocol.py` | `crates/x6100-core/src/tci/protocol.rs` | A |
| `tci/state.py` | `crates/x6100-core/src/tci/state.rs` | A |
| `tci/stream.py` | `crates/x6100-core/src/tci/stream.rs` | A |
| `tests/test_protocol.py` | `crates/x6100-core/tests/protocol.rs` | A |
| `tci/client.py` | `crates/x6100-core/src/tci/client.rs` | B |
| `fakeradio.py` (+ `__main__`) | `crates/x6100-core/src/fakeradio.rs`, `src/bin/fakeradio.rs` | B |
| `tests/test_client_fake.py` | `crates/x6100-core/tests/client_fake.rs` | B |
| `spectrum.py` | `crates/x6100-core/src/spectrum.rs` | C |
| `panelinfo.py` | `crates/x6100-core/src/panelinfo.rs` | C |
| `cwtuner.py` | `crates/x6100-core/src/cwtuner.rs` | C |
| `audiofile.py` | `crates/x6100-core/src/audiofile.rs` | C |
| `automode.py` | `crates/x6100-core/src/automode.rs` | C |
| `tests/test_spectrum.py` (non-GUI parts) | `crates/x6100-core/tests/spectrum.rs` | C |
| `tests/test_cwtuner.py` (non-GUI parts) | `crates/x6100-core/tests/cwtuner.rs` | C |
| `tests/test_audiofile.py` | `crates/x6100-core/tests/audiofile.rs` | C |
| `tests/test_automode.py` | `crates/x6100-core/tests/automode.rs` | C (extra file, not in the original list) |
| `gui/worker.py` | `crates/x6100-remote/src/worker.rs` | D |
| `gui/audio.py` (+ recorder tap from `MainWindow._on_rx_audio`) | `crates/x6100-remote/src/audio.rs` | D |
| `ipc.py` | `crates/x6100-remote/src/ipc.rs` | D |
| `gui/settings.py` (+ `MainWindow.valid_radio_address`) | `crates/x6100-remote/src/settings.rs` | D |
| `app.py` | `crates/x6100-remote/src/main.rs` | D |
| `gui/main_window.py` | `crates/x6100-remote/src/main_window.rs` | E |
| `gui/widgets.py` | `crates/x6100-remote/src/widgets.rs` | E |
| `gui/spectrum_view.py` | `crates/x6100-remote/src/spectrum_view.rs` | E |
| `gui/themes.py` | `crates/x6100-remote/src/themes.rs` | E |

Shared files (`Cargo.toml`s, `lib.rs`, `tci/mod.rs`, this file): ask before changing; additive `pub use` lines are
fine. GUI tests from `test_gui_smoke.py` / the Qt parts of the spectrum/cwtuner tests are E's to port as unit tests
inside the remote crate if feasible (`#[cfg(test)]` in their own files).

## API decisions everyone must follow

### Types
- Frequencies are `i64` Hz everywhere (`RadioState`, `PanelInfo`, automode, GUI). `SpectrumFrame` keeps the wire
  types (`center_hz`, `span_hz`, `seq`: `u32`; `bins: Vec<u8>`). Fractions/levels are `f64` in core, `f32` in GUI
  drawing.
- Audio is always `Vec<f32>` / `&[f32]` **interleaved** (stereo unless stated); numpy `(n, 2)` arrays become
  interleaved slices of length `2n`.
- Python string results become enums with `as_str()` returning the Python string: `StateField` (from
  `RadioState::apply`), `InfoKind` (from `PanelInfo::apply`). Plan kinds stay `i32` with `PLAN_*` consts.
- `PanelInfo.state` / `.ft8` are `serde_json::Map<String, Value>` (merged like `dict.update`).
- TCI command arguments: `Arg` enum (`Int`, `Float` formatted like `%g`, `Bool` → `true`/`false`, `Str`) with
  `From` impls and the `tci_args![0, true, "tci"]` macro; `format_command(name, &[Arg])`.
- Errors: `thiserror` enums per module (`StreamError`, `ClientError`, `PanelError`, `AudioFileError`, `IpcError`).
  Python `ValueError`s map to the corresponding variant with the same message text.

### Clients (core)
- `TciClient` and `PanelClient` are cheap `Clone` handles over `Arc` inner state. One task awaits `run()` (returns
  when the socket closes); other tasks call the send methods / `close()` concurrently. Sends while disconnected are
  silent no-ops returning `Ok(())`.
- Python callbacks become one event handler each: `set_event_handler(Some(Arc<dyn Fn(TciEvent)|Fn(PanelEvent) +
  Send + Sync>))`. The handler runs on the client's task; keep it cheap (push into a channel). The TCI state is
  updated *before* the `TciEvent::Command` is emitted; read it with `state()` (snapshot) or `with_state(|s| ..)`.
- `TxSource` trait (`tci::client`): `fn read_frames(&self, frames) -> Vec<f32>` (interleaved stereo, `2*frames`);
  `Send + Sync`, interior mutability. `FilePlayer` (core) and `audio::MicTx` (remote) implement it. The client
  answers `STREAM_TX_CHRONO` with `max(1, length/2)` frames.
- Use `std::sync::Mutex` (never held across `.await`), `tokio::sync::mpsc` for queues.

### Panel allowlist (safety boundary, CLAUDE.md)
- `spectrum::is_allowed` is the single gate; every outbound panel string goes through one private checked send.
  There is no public raw send. `send_checked(text)` is the test hook and uses the same gate.
- Keys are the typed `RadioKey` enum (PRE/AB/VM/FST/ATU only); `press(RadioKey, hold)` checks role
  operate/admin (`PanelError::ControlDenied` with the Python message) and always sends the key-up and
  `control release` (even if the hold is interrupted). The Python test "press POWER raises" becomes
  "`RadioKey::from_name("POWER")` is `None`" plus "`send_checked("key POWER 1")` is `NotAllowed`".
- Tokens are validated (`is_valid_token`, 16..128 hex); an invalid token is dropped, never sent (`token()` → None).

### Worker ↔ GUI boundary (remote)
- `WorkerHandle::spawn(rx_audio: Arc<dyn RxAudioSink>) -> (WorkerHandle, EventStream<WorkerEvent>)` starts a
  dedicated OS thread with its own tokio runtime. The GUI sends `WorkerCommand`s (unbounded mpsc) via the handle's
  methods; the worker sends `WorkerEvent`s back; `EventStream::subscription()` turns them into an iced
  `Subscription` (`.map(Message::Worker)`). The same `EventStream` bridge carries IPC requests.
- Events carry snapshots: `Changed { field, state: Arc<RadioState> }` (fresh state per connection attempt),
  `PanelInfo { kind, info: Arc<PanelInfo> }`, `Spectrum(Arc<SpectrumFrame>)`. The App keeps the latest `Arc`s;
  it never mutates worker state directly (Python `clear_cw` mutated `worker.info` → `WorkerCommand::ClearCw`).
- RX audio bypasses iced: worker → `RxAudioSink` (`audio::RxFeed`: playback buffer + recorder tap). cpal streams
  stay on the GUI thread (`RxAudio`, `MicSource` owned by the App).
- `Disconnect` / `Shutdown` send `trx:0,false` first. `shutdown()` drains key presses (≤4 s), disconnects panel
  then TCI, blocks ≤6 s. `WorkerHandle` calls `shutdown` on `Drop` too.
- Reconnect: both sessions independently, backoff 1,2,4,8,10,10… s; status detail `"<reason> - retrying in Ns"`.
- `StartDemo` runs the fake radio + panel (port 0) on the worker runtime and answers `DemoReady { tci_url,
  panel_url }`; the App then connects (Python did this in `app.py`).
- The App's PTT guard uses `tci_up` (set on `Status(Connected)`, cleared on `Connecting`/`Disconnected`).

### IPC
- `interprocess` local socket, name `ipc::default_name()` (`$X6100_TCI_REMOTE_IPC` or `x6100-tci-remote-<user>`),
  user-only. `CommandServer::start(name, &worker.runtime())` → `AlreadyRunning` if a ping is answered. `ping` is
  answered by the server; PTT commands become `IpcRequest { action, .. }` → `Message::Ipc`; the App answers with
  `request.reply(App::remote_command(action))`. `send_command` is blocking (used by `--ptt` before any GUI).

### Settings
- One `Settings` struct (serde, TOML at `directories` config dir `x6100-tci-remote/settings.toml`, mode 0600 on
  Unix, atomic write). Python `flag_<name>` / `choice_<name>` keys keep their names in `flags` / `choices`
  maps. Band memory: `band_memory["40"] = { hz, mode }`. Window geometry: size (+ position if known).

### GUI (iced)
- Elm architecture in `main_window.rs`: `App`, `Message`, `update` / `view` / `subscription`; dialogs are in-window
  `Overlay`s; file/folder pickers via `rfd::AsyncFileDialog` in `Task::perform`.
- Custom widgets are `canvas::Program`s that emit their own small event enums (`FreqEvent`, `SpectrumEvent`),
  mapped with `Element::map`. Each holds a `canvas::Cache` that is cleared when its data changes (the spectrum's on
  every frame).
- The waterfall is an RGBA buffer scrolled one row per frame (shifted sideways when the VFO moves) shown with
  `image::Handle::from_rgba`; colour schemes are LUTs (`make_lut`).
- Timers: 250 ms `time::every` tick (clock, auto-unkey watchdog, playback progress, recorder limit, freq-target
  expiry, audio rate follow); 70 ms TX row tick only while keyed.
- CW tuning: `cwtuner::target_hz(mode, info.cw_pitch())` — the radio's `kt`; a hard-coded 700 is a regression.
