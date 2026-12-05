# SoundMaster Architecture

SoundMaster is a low-latency, cross-platform-ready virtual audio router, multi-output DSP engine, and system audio manager written in **Rust**. Phase 1 targets **Windows 10/11 (x64)** via native Core Audio / WASAPI; Phase 2 plugs **Linux (PipeWire / ALSA)** into the exact same `engine-core` trait boundaries without modifying a single line of DSP or UI code.

---

## 1. End-to-End Signal Flow

```mermaid
flowchart LR
    Apps["System Applications\n(Browser, DAW, Games, Spotify)"] --> VDev["Virtual Audio Endpoint\n(SysVAD / Virtual Cable\nor WASAPI Loopback Fallback)"]
    VDev --> Cap["Capture Thread\n(MMCSS Pro Audio)\nwasapi_cap.rs"]
    Cap -->|"SPSC RingBuffer<f32>\n(rtrb)"| DSP["DSP Graph Thread\n(MMCSS Pro Audio)\ncore-dsp/graph.rs"]

    subgraph DSP_Pipeline["Per-Quantum Real-Time DSP Pipeline (Zero Alloc / Zero Locks)"]
        Deint["Input Conditioning\n(i16/i24/i32/f32 -> Planar f32)"] --> Matrix["Routing Matrix\n(L, R, Mono, Diff, Sub\nGain + Phase Invert)"]
        Matrix --> XO["Linkwitz-Riley Crossover\n(LR2 / LR4 / LR8\n40–200 Hz HP / LP)"]
        XO --> PEQ["Multi-Band Parametric EQ\n(TDF-II Smoothed Biquads)"]
        PEQ --> Delay["Fractional Delay Line\n(0–2000 ms Alignment)"]
        Delay --> Meter["Lock-Free Atomic\nPeak & RMS Meters"]
    end

    DSP --> DSP_Pipeline
    DSP_Pipeline --> Sync1["PI Drift Controller +\nCubic Hermite Resampler"]
    DSP_Pipeline --> Sync2["PI Drift Controller +\nCubic Hermite Resampler"]

    Sync1 -->|"SPSC RingBuffer 1"| Out1["WASAPI Render Thread 1\n(USB DAC — 10 ms target)"]
    Sync2 -->|"SPSC RingBuffer 2"| Out2["WASAPI Render Thread 2\n(Bluetooth A2DP — 50 ms target)"]

    UI["soundmaster-ui\n(Slint 1.x + tray-icon)"] <-->|"Named Pipe / Unix Socket\nLength-Prefixed JSON"| IPC["Daemon IPC Server\n(Tokio Control Plane)"]
    IPC -->|"ArcSwap<DspGraphConfig>\n(Wait-Free Pointer Swap)"| DSP
    Meter -.->|"Relaxed AtomicU32/U64"| IPC
```

---

## 2. Crate Responsibilities & Platform Decoupling

| Crate | OS Dependencies | Role |
| :--- | :--- | :--- |
| `core-dsp` | **None** (`#![forbid(unsafe_code)]`) | Biquad EQ (`biquad.rs`), LR2/LR4/LR8 crossovers (`crossover.rs`), circular delay lines (`delay_line.rs`), cubic Hermite resampler (`resampler.rs`), routing matrix (`matrix.rs`), atomic meters (`metering.rs`), master `DspGraph` (`graph.rs`). |
| `engine-core` | Tokio IPC (`cfg` gated) | Backend traits (`AudioBackend`, `DeviceEnumerator`, `AudioOutputStream`, `AudioInputStream`, `StreamFactory`), PI drift controller (`clock_sync.rs`), Named Pipe / Unix Socket IPC (`ipc.rs`), TOML/JSON presets (`profile.rs`), lock-free `SharedEngineState` (`ArcSwap`). |
| `backend-windows` | `windows-rs` (`#[cfg(windows)]`) | `IMMDeviceEnumerator` + `IMMNotificationClient` hot-plug (`enumerator.rs`), MMCSS `"Pro Audio"` RAII guard (`mmcss.rs`), event-driven WASAPI shared/exclusive render (`wasapi_out.rs`), WASAPI loopback capture (`wasapi_cap.rs`), SysVAD virtual endpoint binding (`virtual_dev.rs`). |
| `backend-linux` | Native PipeWire (`pipewire` feature, default) + ALSA (`cpal`) fallback + `libc` RT scheduling | PipeWire registry discovery & hot-plug (`Audio/Sink`, `Audio/Source`, default-route & format-change), user-space `soundmaster_virtual` sink & monitor capture with automatic default-sink restoration, native `pw_stream` RT callbacks over SPSC rings, ALSA fallback, and `SCHED_FIFO`/`SCHED_RR` scheduling with graceful degradation. |
| `daemon` | Platform backend selected via `cfg` | Headless background audio engine service + IPC server. Runs uninterrupted when UI is closed. |
| `ui-desktop` | `Slint 1.x` (winit + femtovg) + `tray-icon` | Native, sub-30 MB RAM control panel & system tray client (~0% CPU when hidden in tray). |

---

## 3. Threading & Real-Time Safety Model

SoundMaster strictly separates **Real-Time Audio Threads** from **Control Plane Threads**:

```text
+-----------------------------------------------------------------------------+
| CONTROL PLANE (Normal OS Priority, Tokio Runtime)                           |
|  - IPC Server (Named Pipe \\.\pipe\soundmaster-engine / Unix Socket)        |
|  - ProfileManager (TOML/JSON Disk I/O)                                      |
|  - IMMNotificationClient Hot-Plug Events                                    |
+-------------------------------+---------------------------------------------+
                                |
           ArcSwap::store()     |     AtomicU32/U64::load(Relaxed)
          (immutable snapshot)  |     (Peak, RMS, Drift PPM, Fill %)
                                v
+-----------------------------------------------------------------------------+
| REAL-TIME AUDIO PLANE (Windows MMCSS "Pro Audio" / AVRT_PRIORITY_CRITICAL)  |
|                                                                             |
|  [Capture Thread] --rtrb SPSC--> [DSP Thread] --rtrb SPSC--> [Render 1..N]  |
|                                                                             |
|  INVARIANT: Zero heap allocations, zero Mutex/RwLock, zero I/O, zero logs.  |
+-----------------------------------------------------------------------------+
```

### How Live Parameter Updates Remain Wait-Free
1. When a user drags an EQ node, crossover slider, or delay fader in `ui-desktop`, the UI sends an `IpcCommand` over Named Pipe.
2. The daemon's Tokio IPC handler clones the `EngineProfile`, applies the edit, compiles an immutable `DspGraphConfig` with an incremented `generation: u64`, and publishes it via `ArcSwap::store`.
3. At the start of each audio quantum, the DSP thread calls `state.dsp_config.load()`. If `config.generation` changed, `DspGraph::apply_config` updates coefficients/delays in-place into pre-allocated fixed arrays (`[SmoothedBiquad; 10]`, `[Option<RouteConfig>; 5]`).
4. `SmoothedBiquad` ramps biquad coefficients linearly over 64 samples (~1.33 ms @ 48 kHz) and `SmoothedDelayLine` ramps delay positions over 256 samples (~5.33 ms) so live slider drags never click or zipper.

---

## 4. Multi-Output Clock-Drift Compensation Math

Every physical DAC, motherboard codec, HDMI receiver, and Bluetooth A2DP sink runs off its own independent crystal oscillator. Typical tolerances are **±20 ppm to ±100 ppm**. At 48 kHz, a 50 ppm mismatch drifts by **2.4 samples/second** (~8,640 samples = 180 ms/hour), inevitably causing buffer underruns (glitches) or latency runaway unless compensated.

### Master Clock + Follower Sink Architecture
1. The **Virtual Input / Loopback Capture** stream defines the **Master Sample Cadence**.
2. Each output endpoint owns a dedicated **SPSC Ring Buffer** (`rtrb`) drained by its own event-driven WASAPI render thread.
3. On every DSP quantum, [`DriftController`](../crates/engine-core/src/clock_sync.rs) measures the current ring-buffer fill level $f[n]$ (in samples) and filters out single-quantum OS scheduling jitter via an Exponential Moving Average (EMA):
   $$\tilde{f}[n] = \alpha \, f[n] + (1 - \alpha) \, \tilde{f}[n-1], \qquad \alpha = 0.15$$
4. The watermark error relative to the device's target setpoint $T$ (e.g., 10 ms for USB DACs, 50 ms for Bluetooth) is:
   $$e[n] = T - \tilde{f}[n]$$
5. A **Proportional-Integral (PI)** controller computes the fractional playback ratio $r[n] = f_{\text{out}} / f_{\text{in}}$:
   $$I[n] = \operatorname{clamp}\!\left(I[n-1] + e[n],\; -\frac{\Delta_{\max}}{K_i},\; +\frac{\Delta_{\max}}{K_i}\right)$$
   $$r[n] = 1.0 + \operatorname{clamp}\!\left(K_p \, e[n] + K_i \, I[n],\; -\Delta_{\max},\; +\Delta_{\max}\right)$$
   with conservative defaults:
   - $K_p = 1 \times 10^{-6}$ (damps short-term drift without audible pitch wobble)
   - $K_i = 1 \times 10^{-8}$ (eliminates steady-state crystal offset to zero error)
   - $\Delta_{\max} = 5 \times 10^{-4}$ ($\pm 500\text{ ppm} \approx \pm 0.86\text{ cents}$, well below human pitch perception)
6. The ratio $r[n]$ drives the 4-point **Cubic Hermite (Catmull-Rom)** fractional resampler (`core-dsp/src/resampler.rs`) per channel immediately before pushing into that output's SPSC ring buffer:
   - If the follower DAC runs *faster* than the master, $f[n] < T \implies e[n] > 0 \implies r[n] > 1.0$ (generates slightly more samples per quantum to keep the buffer locked at $T$).
   - If the follower runs *slower* than the master, $f[n] > T \implies e[n] < 0 \implies r[n] < 1.0$ (generates slightly fewer samples to prevent latency growth).

### Manual Latency Alignment vs. Drift Compensation
Manual speaker delay (`0.0 ms – 2000.0 ms` in `delay_line.rs`) is intentionally decoupled from clock-drift compensation:
- **`delay_line.rs`** shifts the acoustic arrival time of fast wired speakers (e.g., `+145 ms` on desk monitors) to line up with a high-latency Bluetooth or TV path.
- **`clock_sync.rs` + `resampler.rs`** holds that alignment rock-solid over hours of continuous playback.

---

## 5. Buffer Sizing Guidelines

| Endpoint Class | Callback Period | Clock-Sync Target Watermark ($T$) | SPSC Ring Capacity ($4 \times T$) |
| :--- | :--- | :--- | :--- |
| Wired USB DAC / Onboard (Shared) | 480 frames (10 ms @ 48 kHz) | 10 ms | 40 ms |
| Wired USB DAC (Exclusive) | 128–256 frames (2.7–5.3 ms) | 6–10 ms | 24–40 ms |
| HDMI / DisplayPort Receiver | 480 frames (10 ms) | 25 ms | 100 ms |
| Bluetooth A2DP Headset / Speaker | 480–960 frames (10–20 ms) | 50–60 ms | 200–240 ms |

---

## 6. Linux PipeWire / ALSA Architecture

`backend-linux` automatically prefers **native PipeWire** (`linux-pipewire`, behind the default `pipewire` Cargo feature flag) and falls back cleanly to **ALSA** (`linux-alsa`, via `cpal`) when PipeWire is unavailable or disabled (`--no-default-features` or `SOUNDMASTER_LINUX_BACKEND=alsa`).

Key components:
1. **PipeWire Registry & Hot-Plug (`pipewire.rs`)**: Enumerates `Audio/Sink` and `Audio/Source` nodes with stable `pw:<node.name>` identifiers, listens to add, remove, `"default"` metadata route changes, and `ParamType::Format` changes, and forwards them to `DeviceChangeListener` -> `SinkManager` + UI auto-refresh.
2. **Virtual Sink & Monitor Capture (`soundmaster_virtual`)**: Creates a user-space PipeWire `support.null-audio-sink` node (`object.linger = false`), captures its monitor source into the capture SPSC ring, and manages/restores the user's previous default sink via PipeWire `"default"` metadata.
3. **Native `pw_stream` Real-Time Transport**: One capture `pw_stream` for the virtual-sink monitor and one render `pw_stream` per physical follower output (`DONT_RECONNECT`). Process callbacks only transfer interleaved `f32` samples via preallocated `rtrb` SPSC rings (zero allocations, locks, logging, or IPC) and report negotiated rate/quantum/latency.
4. **Linux Real-Time Scheduling & Telemetry (`rt_sched.rs`)**: Attempts `SCHED_FIFO` / `SCHED_RR` on DSP and audio-adjacent threads with graceful fallback, tracks callback overruns, XRUNs, capture drops, render underruns, and worst callback duration, and documents `limits.d`, `rtkit`, and PipeWire quantum settings in [LINUX_LATENCY_GUIDE.md](LINUX_LATENCY_GUIDE.md).
