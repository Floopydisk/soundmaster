# Linux PipeWire & Low-Latency Scheduling Guide

SoundMaster's Linux daemon (`soundmaster-daemon`) automatically prefers **native PipeWire** (`linux-pipewire`) and falls back seamlessly to **ALSA** (`linux-alsa`) when PipeWire is unavailable or when `SOUNDMASTER_LINUX_BACKEND=alsa` is set.

No kernel driver is required on Linux: SoundMaster creates a user-space PipeWire virtual sink (`soundmaster_virtual`), captures its monitor source through a lock-free `pw_stream` into the DSP graph, and renders to each configured physical output through dedicated `pw_stream` callbacks.

---

## 1. Latency Presets

You can select a latency preset in **Settings → Audio Engine & Daemon → Latency preset** (or via IPC `SetLatencyPreset`):

| Preset | Quantum (frames @ 48 kHz) | Nominal Callback Latency | Recommended Use |
| :--- | :--- | :--- | :--- |
| **Safe** | `512` | `~10.7 ms` | Everyday desktop listening, Bluetooth / HDMI endpoints, systems without RT scheduling |
| **Low Latency** | `256` | `~5.3 ms` | Gaming, interactive video calls, wired USB DACs with RT scheduling enabled |
| **Pro Audio** | `128` | `~2.7 ms` | DAW monitoring, live instruments, low-jitter USB/PCIe interfaces with `SCHED_FIFO` + PipeWire quantum tuning |

---

## 2. Real-Time Thread Scheduling (`limits.d` & `rtkit`)

SoundMaster attempts to elevate its DSP and audio-adjacent threads to `SCHED_FIFO` (fallback `SCHED_RR`). If elevated privileges are unavailable, **startup never fails**; instead, the **Device Manager** status page shows `STANDARD · SCHED_OTHER` alongside a non-fatal **Scheduling advisory** (distinct from red **Audio device error** banners).

### Option A: PAM `limits.d` (Recommended for Low Latency / Pro Audio)

Create `/etc/security/limits.d/99-soundmaster-realtime.conf`:

```conf
# Allow members of the 'audio' (or 'pipewire') group to use real-time scheduling
@audio   -  rtprio     95
@audio   -  memlock    unlimited
@audio   -  nice       -19
```

Add your user to the `audio` group and log out/in (or reboot):

```bash
sudo usermod -aG audio "$USER"
```

Verify your active limits after logging back in:

```bash
ulimit -r -l
# Expected: real-time priority = 95, max locked memory = unlimited
```

### Option B: `rtkit` (`rtkit-daemon`)

Most modern desktop distributions (Ubuntu, Fedora, Arch) ship `rtkit` alongside PipeWire so PipeWire's own RT data threads automatically receive `SCHED_FIFO` via D-Bus.

Ensure `rtkit-daemon` is installed and active:

```bash
systemctl status rtkit-daemon.service
```

If `rtkit` is active, PipeWire's `pw_stream` RT process threads are promoted by PipeWire's `module-rt`, while PAM `limits.d` above additionally allows SoundMaster's dedicated `soundmaster-dsp` thread to acquire `SCHED_FIFO` directly.

---

## 3. PipeWire Quantum & Sample Rate Configuration

SoundMaster requests **48 kHz** and your configured quantum (`node.latency = <quantum>/48000`) on every `pw_stream`. To ensure PipeWire's graph honors `Low Latency` (`256`) or `Pro Audio` (`128`) quanta without clamping:

Create `~/.config/pipewire/pipewire.conf.d/99-soundmaster.conf`:

```spa
context.properties = {
    default.clock.rate          = 48000
    default.clock.allowed-rates = [ 44100 48000 96000 ]
    default.clock.quantum       = 256
    default.clock.min-quantum   = 64
    default.clock.max-quantum   = 2048
}
```

Restart the PipeWire user service to apply:

```bash
systemctl --user restart pipewire pipewire-pulse wireplumber
```

To temporarily force a specific quantum at runtime for testing without editing config files:

```bash
pw-metadata -n settings 0 clock.force-quantum 128
# Reset back to dynamic negotiation:
pw-metadata -n settings 0 clock.force-quantum 0
```

---

## 4. Virtual Sink (`soundmaster_virtual`) & Default Route Management

When running on PipeWire:
1. SoundMaster creates a user-space virtual sink node named **`soundmaster_virtual`** (`SoundMaster Virtual Output`) with `object.linger = false` so PipeWire cleans it up automatically if the daemon exits.
2. By default (unless `--no-intercept` is passed), SoundMaster switches PipeWire's `"default"` metadata (`default.configured.audio.sink` and `default.audio.sink`) to `soundmaster_virtual` and saves your previous physical default sink.
3. When interception is disabled in the UI or when `soundmaster-daemon` stops, SoundMaster restores your previous physical default sink automatically.
4. Physical output sinks are excluded from the capture target list to prevent audio feedback loops.

### Manual Routing Fallback

If your session manager blocks metadata writes or you launch with `--no-intercept`, you can route desktop audio to SoundMaster manually using WirePlumber (`wpctl`) or `pw-metadata`:

```bash
# Find the ID of "SoundMaster Virtual Output":
wpctl status

# Set SoundMaster as default sink:
wpctl set-default <SOUNDMASTER_VIRTUAL_ID>

# Or via pw-metadata:
pw-metadata -n default 0 default.configured.audio.sink '{"name":"soundmaster_virtual"}'
```

---

## 5. Interpreting Status Page Diagnostics

Open **Device Manager** in `soundmaster-ui` to inspect live Linux health counters:

- **ACTIVE BACKEND**: Shows `linux-pipewire` (native) or `linux-alsa` (fallback).
- **NEGOTIATED LATENCY**: Actual sample rate, negotiated PipeWire quantum (or ALSA period) in frames, and nominal callback latency in milliseconds.
- **REALTIME SCHEDULING**: Green `ACTIVE · SCHED_FIFO (prio 70)` when RT scheduling is active; amber `STANDARD · SCHED_OTHER` with a non-fatal **Scheduling advisory** otherwise.
- **RT CALLBACK HEALTH**:
  - `XRUN`: PipeWire/ALSA stream errors or xruns.
  - `OVR`: Callbacks or DSP blocks whose execution exceeded the quantum time budget.
  - `DROP`: Frames dropped/trimmed from the capture SPSC ring.
  - `UND`: Render underruns across active physical follower outputs.
  - `MAX`: Worst observed callback/DSP execution duration in microseconds (`µs`).
- **Audio device error** (red banner): Hardware disconnect, stream open failure, or backend I/O error — always displayed separately from scheduling advisories.

---

## 6. ALSA Fallback Limitations

When running on the ALSA fallback path (`linux-alsa`, via `cpal`, used only when PipeWire is unavailable or `SOUNDMASTER_LINUX_BACKEND=alsa` is set):

- **Total hardware buffer capacity (`os_buffer_frames`)**: `cpal` does not expose ALSA's total hardware buffer size, so `os_buffer_frames` remains `0` (unknown) while callback timestamps still report `os_padding_frames` and `stream_latency_ms`.
- **Sample-rate mismatch**: If ALSA stream negotiation clamps to a hardware sample rate different from the engine's configured rate (e.g., a 44.1 kHz-only device when the engine runs at 48 kHz), the ALSA fallback does **not** perform rate conversion between the device and the engine. Use **native PipeWire** (`linux-pipewire`, the default) for automatic graph resampling across mixed-rate endpoints, or match the engine sample rate to your ALSA device.

