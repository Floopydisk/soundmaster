# Linux Hardware Validation Matrix & Soak Test Guide

Automated CI compiles and tests both the **native PipeWire** (`pipewire` feature) and **ALSA fallback** (`--no-default-features`) paths on Ubuntu, including unit tests for stream negotiation, registry hot-plug state, calibration persistence, and real-time zero-allocation guarantees.

Because CI runners lack physical audio hardware, every release must be validated against the manual hardware matrix below and accompanied by repeatable soak-test telemetry from `scripts/linux-soak-test.sh` (also bundled directly in the Linux release tarball as `linux-soak-test.sh` alongside `LINUX_HARDWARE_VALIDATION.md`).

> **Current Bench Validation Status:** Automated CI and unit/integration suites pass, while **physical Linux hardware bench validation (H1–H8 below) is PENDING** execution on a real Linux desktop host with attached audio interfaces. Attach signed-off Section 4 results and JSON soak reports from `linux-soak-test.sh` to the release before declaring hardware sign-off complete.

---

## 1. Automated CI Coverage

| Check | Command | Purpose |
| :--- | :--- | :--- |
| Format | `cargo fmt --all -- --check` | Consistent formatting |
| Workspace Clippy (PipeWire + ALSA) | `cargo clippy --workspace --all-targets -- -D clippy::all -W clippy::pedantic` | Static analysis with default `pipewire` feature |
| PipeWire Feature Explicit Check | `cargo check -p backend-linux --features pipewire --all-targets` | Ensures PipeWire FFI & stream code compiles |
| ALSA-Only Fallback Clippy & Tests | `cargo clippy -p backend-linux --no-default-features --all-targets` & `cargo test -p backend-linux --no-default-features` | Verifies ALSA fallback builds without `libpipewire` |
| Daemon ALSA-Only Compile Check | `cargo check -p soundmaster-daemon --no-default-features` | Ensures daemon compiles cleanly without PipeWire |
| Packaging & Script Syntax | `bash -n packaging/linux/*.sh scripts/*.sh` | Validates installer and soak-test shell scripts |
| Workspace Tests | `cargo test --workspace` | DSP, IPC, stream negotiation, hot-plug reconciliation, drift convergence, RT zero-alloc |

---

## 2. Manual Hardware Validation Matrix

Run each row on a physical Linux test bench before cutting a release. Record the results in the release sign-off table in Section 4.

| # | Hardware / Host Target | Backend | Desktop / Session | Verification Checklist |
| :--- | :--- | :--- | :--- | :--- |
| **H1** | **USB DAC** (48 kHz stereo or multichannel) | `linux-pipewire` | GNOME Wayland | Enumerates with stable `pw:` ID; `soundmaster_virtual` captures desktop audio; unplug/replug reattaches stream & updates UI without daemon restart; `Low Latency` (256 f) & `Pro Audio` (128 f) run with 0 XRUNs. |
| **H2** | **HDMI / DisplayPort Audio** | `linux-pipewire` | KDE Plasma Wayland | Enumerates as HDMI; survives monitor sleep/wake hot-plug; cross-output `Auto Align` compensates display latency. |
| **H3** | **Bluetooth A2DP Headset / Speaker** | `linux-pipewire` | GNOME / KDE | Enumerates as Bluetooth (`50 ms` default watermark); acoustic calibration measures true wireless delay; delay persists across Bluetooth disconnect/reconnect via stable `pw:` ID. |
| **H4** | **Onboard Analog Audio** (HDA Intel / Realtek) | `linux-pipewire` | X11 & Wayland | Default sink interception routes desktop apps into `soundmaster_virtual`; stopping daemon restores onboard sink as PipeWire default. |
| **H5** | **Mono Microphone** (USB or 3.5 mm) | `linux-pipewire` & `linux-alsa` | GNOME / KDE | Appears in Device Manager calibration input selector; acoustic chirp calibration detects peak cleanly on mono input without channel-index errors; permission errors produce clear diagnostics if mic access is blocked. |
| **H6** | **PipeWire Desktop UI & Tray** | `linux-pipewire` | GNOME (no AppIndicator), GNOME (+AppIndicator), KDE Plasma | Wayland & X11 window drag/minimize/maximize/close work; KDE & GNOME+AppIndicator minimize to tray; stock GNOME without AppIndicator shows tray guidance and exits UI cleanly on close while `soundmaster-daemon` keeps running. |
| **H7** | **ALSA-Only Host** (`SOUNDMASTER_LINUX_BACKEND=alsa` or PipeWire stopped) | `linux-alsa` | Minimal Linux / TTY / X11 | Automatic fallback to `linux-alsa`; UI reports `linux-alsa` and ALSA fallback status; 48 kHz playback & capture work; non-48 kHz limitation documented. |
| **H8** | **systemd User Service** | `linux-pipewire` | systemd Linux | `./install_soundmaster.sh` or `soundmaster-daemon --install-service` enables & starts `soundmaster-daemon.service` after PipeWire; survives logout/login; `--uninstall-service` stops and cleans up cleanly. |

---

## 3. Repeatable Latency / XRUN Soak Test

Use `scripts/linux-soak-test.sh` to run a repeatable timed soak test and collect structured JSON telemetry:

```bash
# Default 60-second PipeWire soak test with periodic connectivity chimes:
./scripts/linux-soak-test.sh --duration 60 --tone

# 5-minute Pro Audio soak test (set preset in UI or profile first):
./scripts/linux-soak-test.sh --duration 300 --out soak-pro-audio.json

# ALSA fallback soak test:
./scripts/linux-soak-test.sh --backend alsa --duration 60 --out soak-alsa.json
```

Pass criteria for a healthy Linux bench run:
- `last_error`: `null`
- `xruns`: `0`
- `callback_overruns`: `0`
- `worst_callback_us`: strictly below nominal quantum budget (`< 10666 µs` Safe, `< 5333 µs` Low Latency, `< 2666 µs` Pro Audio)
- `capture_frames > 0` and `render_frames > 0` when an output bus is assigned

---

## 4. Release Hardware Sign-Off Template

Copy this table into release notes / PR validation comments for each Linux release:

```markdown
### Linux Hardware Validation — vX.Y.Z
- **Kernel / Distro**:
- **PipeWire / WirePlumber Version**:
- **Desktop Session**: (GNOME Wayland / KDE Wayland / X11)
- **RT Scheduling**: (`SCHED_FIFO prio 70` / `SCHED_OTHER`)

| Target | Backend | Preset / Quantum | Callback Period / Est. Pipeline Latency | Worst CB (µs) | XRUNs / Underruns | Result |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| H1 USB DAC | linux-pipewire | Low Latency (256 f) | 5.3 ms / | | 0 / 0 | PENDING / PASS / FAIL |
| H2 HDMI | linux-pipewire | Safe (512 f) | 10.7 ms / | | 0 / 0 | PENDING / PASS / FAIL |
| H3 Bluetooth A2DP | linux-pipewire | Safe (512 f) | 10.7 ms / | | 0 / 0 | PENDING / PASS / FAIL |
| H4 Onboard Audio | linux-pipewire | Low Latency (256 f) | 5.3 ms / | | 0 / 0 | PENDING / PASS / FAIL |
| H5 Mono Mic Calibration | linux-pipewire | Safe (512 f) | 10.7 ms / | | 0 / 0 | PENDING / PASS / FAIL |
| H6 Tray / No-Tray UI | linux-pipewire | — | — | — | — | PENDING / PASS / FAIL |
| H7 ALSA-Only Host | linux-alsa | Safe (512 f) | 10.7 ms / | | 0 / 0 | PENDING / PASS / FAIL |
| H8 systemd --user | linux-pipewire | — | — | — | — | PENDING / PASS / FAIL |
```
