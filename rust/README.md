# x6100-tci-remote (Rust)

The native Rust build of X6100 TCI Remote: one self-contained executable with an [iced](https://iced.rs) GUI and no
Python or Qt runtime. It does the same job as the Python app in `../src`: tuning, mode, filter and audio over the
radio's TCI server (port 50001), and spectrum, waterfall, band plan, spots and key presses over its panel server
(port 50002). It only works with radios running the [OpenX6X00](https://openx6x00.org/) firmware.

The workspace has two crates:

| Crate | What it is |
|---|---|
| `crates/x6100-core` | Protocol, TCI/panel clients and the fake radio. No GUI dependencies. Also builds the `fakeradio` binary. |
| `crates/x6100-remote` | The desktop app (`x6100-tci-remote` binary). |

All commands below are run from this `rust/` folder.

## Requirements

- **Rust 1.88 or newer**, installed with [rustup](https://rustup.rs). Check with `cargo --version`.
- A GPU driver with Vulkan, Metal, DX12 or OpenGL support (iced draws with wgpu).

### Linux

Install a C toolchain and the ALSA headers (needed by the audio library):

```bash
# Debian / Ubuntu / Raspberry Pi OS
sudo apt install build-essential pkg-config libasound2-dev

# Fedora
sudo dnf install gcc pkgconf-pkg-config alsa-lib-devel

# Arch
sudo pacman -S base-devel alsa-lib
```

At run time the app also needs the usual desktop libraries (xkbcommon, Wayland or X11, Vulkan/EGL). A normal desktop
install already has them. The file dialogs (choosing a WAV file or the recordings folder) use the
`xdg-desktop-portal` service.

### Windows

1. Install **Visual Studio 2017 or later** (2022 is fine) or the standalone *Build Tools for Visual Studio*, with the
   **Desktop development with C++** workload ticked. Rust's MSVC toolchain needs its linker and the Windows SDK. If
   Visual Studio is already installed, add the workload from *Visual Studio Installer* > *Modify*.
2. Install Rust with `rustup-init.exe` from <https://rustup.rs>, accepting the default (MSVC) toolchain.
3. Open a **new** terminal so `cargo` is on the `PATH`.

## Build

```bash
cargo build --release --workspace
```

The first build takes a few minutes. The results are in `target/release/`:

- `x6100-tci-remote` (`x6100-tci-remote.exe` on Windows): the app
- `fakeradio` (`fakeradio.exe`): a stand-alone fake radio for testing

Run the tests with:

```bash
cargo test --workspace
```

## Run

```bash
cargo run --release -p x6100-remote -- --demo            # built-in fake radio, no hardware needed
cargo run --release -p x6100-remote -- 192.168.0.150     # a real radio (host or host:port)
cargo run --release -p x6100-remote                      # reconnect to the last radio used
```

Or run the built executable directly, e.g. `./target/release/x6100-tci-remote --demo` or
`.\target\release\x6100-tci-remote.exe --demo`.

| Option | Meaning |
|---|---|
| `ADDRESS` | Radio address, e.g. `192.168.0.150` or `192.168.0.150:50001` |
| `--demo` | Start against a built-in fake radio (pairing code `123456`) |
| `--ptt on\|off\|toggle` | Don't open a window; key or unkey the **already running** app. Bind this to an OS keyboard shortcut. |

In demo mode, click **Sound** to hear audio: the fake radio sends a steady 440 Hz test tone, not band noise.

Fake radio on its own (for example to point another TCI client at it):

```bash
cargo run --release -p x6100-core --bin fakeradio -- --port 50001        # add --listen-only, --panel-port N|-1
```

Logging goes to stderr. Set `RUST_LOG` for more detail, e.g. `RUST_LOG=debug` (PowerShell:
`$env:RUST_LOG = "debug"`).

## Install

### Linux: .deb package (Debian, Ubuntu, Raspberry Pi OS)

```bash
cargo install cargo-deb
cargo deb -p x6100-remote
sudo apt install ./target/debian/x6100-tci-remote_*.deb
```

The package installs `/usr/bin/x6100-tci-remote`, a desktop menu entry and the icon. Remove it with
`sudo apt remove x6100-tci-remote`.

### Linux: any distribution (per user)

```bash
cargo install --path crates/x6100-remote          # installs ~/.cargo/bin/x6100-tci-remote
install -Dm644 ../packaging/x6100-tci-remote.desktop ~/.local/share/applications/x6100-tci-remote.desktop
install -Dm644 ../packaging/x6100-tci-remote.svg ~/.local/share/icons/hicolor/scalable/apps/x6100-tci-remote.svg
```

Make sure `~/.cargo/bin` is on your `PATH` (rustup sets this up), or the menu entry won't find the program. Remove
it with `cargo uninstall x6100-remote` and delete the two files above.

### Windows

There is no installer for the Rust build yet; the program is a single `.exe`.

1. Build it (see above), or install it to `%USERPROFILE%\.cargo\bin` with:

   ```powershell
   cargo install --path crates/x6100-remote
   ```

2. Or copy `target\release\x6100-tci-remote.exe` to a folder of your choice, e.g.
   `%LOCALAPPDATA%\Programs\x6100-tci-remote\`.
3. For a Start menu entry: right-click the `.exe` > *Show more options* > *Create shortcut*, and move the shortcut
   to `%APPDATA%\Microsoft\Windows\Start Menu\Programs`. To pass a radio address, add it after the path in the
   shortcut's *Target* field.
4. PTT hotkey: make a second shortcut whose *Target* ends in `--ptt toggle`, and set its *Shortcut key*
   (shortcut *Properties*).

Notes for Windows:

- A console window opens next to the app window. It shows the app's log and closing it closes the app.
- The `.exe` uses the Visual C++ runtime, which almost every Windows PC has. If it fails to start on a clean PC,
  install the *Microsoft Visual C++ Redistributable (x64)*.

## Where the app keeps its files

| | Linux | Windows |
|---|---|---|
| Settings (window, paired radios, band memory) | `~/.config/x6100-tci-remote/settings.toml` | `%APPDATA%\x6100-tci-remote\config\settings.toml` |
| Recordings (default, changeable in the app) | `~/Documents/x6100-recordings` | `%USERPROFILE%\Documents\x6100-recordings` |

The settings file holds the radio pairing keys, so keep it private.

## Development

See [PORTING.md](PORTING.md) for how the Rust modules map to the Python ones and the API conventions. `x6100-core`
must stay free of GUI dependencies.
