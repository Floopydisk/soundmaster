# SoundMaster

SoundMaster is a low-latency audio router and DSP mixer for Windows and Linux. It captures system audio, processes it through a configurable DSP graph, and routes it to multiple output devices with per-device clock-drift compensation.

## Features

- Multi-output audio routing and mixing
- Five-band parametric EQ, Linkwitz-Riley crossovers, gain, phase, and speaker-delay controls
- Per-output resampling and clock-drift compensation
- Desktop control panel and system tray, backed by a separate audio daemon
- Native Windows Core Audio/WASAPI support
- Linux PipeWire support with ALSA fallback

## Platforms

- **Windows 10/11, x64:** Uses WASAPI. A virtual audio endpoint is recommended to capture audio from all applications; the daemon can fall back to loopback capture on the default playback device. A signed virtual driver is bundled with Windows packages.
- **Linux:** Uses PipeWire when available and falls back to ALSA. PipeWire mode creates a user-space virtual sink; no kernel driver is required.

## Quick start

Download a Windows or Linux package from the [GitHub Releases](https://github.com/Floopydisk/soundmaster/releases) page and follow the platform-specific instructions:

- [Windows installation and driver guide](packaging/windows/README.md)
- [Linux installation and service guide](packaging/linux/README.md)
- [Windows virtual audio driver guide](docs/WINDOWS_DRIVER_GUIDE.md)

## Build from source

Install the [Rust toolchain](https://www.rust-lang.org/tools/install) (stable; the workspace declares Rust 1.75 as its minimum).

On Ubuntu/Debian, install the native desktop and audio development libraries used by the Linux build:

```bash
sudo apt-get update
sudo apt-get install -y \
  pkg-config \
  libfontconfig1-dev \
  libfreetype6-dev \
  libxkbcommon-dev \
  libwayland-dev \
  libx11-dev \
  libxcb1-dev \
  libxcb-render0-dev \
  libxcb-shape0-dev \
  libxcb-xfixes0-dev \
  libgl1-mesa-dev \
  libegl1-mesa-dev \
  libgtk-3-dev \
  libayatana-appindicator3-dev \
  libasound2-dev \
  libpipewire-0.3-dev \
  libclang-dev
```

Build the workspace and start the daemon and UI in separate terminals:

```bash
cargo build --workspace
cargo run -p soundmaster-daemon
```

```bash
cargo run -p soundmaster-ui
```

The UI connects to the local daemon over IPC. On Linux, pass `--no-intercept` to the daemon if you do not want it to switch the default audio sink automatically. Use `cargo run -p soundmaster-daemon -- --help` for available daemon options.

To build optimized binaries:

```bash
cargo build --release --workspace
```

## Development checks

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D clippy::all -W clippy::pedantic
cargo test --workspace
```

Linux CI also checks the PipeWire and ALSA configurations:

```bash
cargo check -p backend-linux --features pipewire --all-targets
cargo clippy -p backend-linux --no-default-features --all-targets -- -D clippy::all -W clippy::pedantic
cargo test -p backend-linux --no-default-features
```

## Project layout

| Path | Purpose |
| --- | --- |
| `crates/core-dsp` | Platform-independent real-time DSP |
| `crates/engine-core` | Audio engine interfaces, IPC, profiles, and clock synchronization |
| `crates/backend-windows` | Windows device discovery and WASAPI |
| `crates/backend-linux` | PipeWire and ALSA audio backends |
| `crates/daemon` | Background audio engine |
| `crates/ui-desktop` | Slint desktop UI |
| `docs/` | Architecture, platform, and latency guides |
| `packaging/` | Platform installers and service files |

See the [architecture overview](docs/ARCHITECTURE.md) for signal flow and crate details. Linux real-time and PipeWire tuning guidance is in the [Linux latency guide](docs/LINUX_LATENCY_GUIDE.md).

## License

The Rust workspace is dual-licensed under MIT or Apache-2.0. Bundled drivers and other packaged components may have separate license terms; see their accompanying files and platform documentation.
