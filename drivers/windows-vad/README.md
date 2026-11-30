# SoundMaster Virtual Audio Device (`ROOT\SoundMasterVAD`)

This directory contains the standalone **Windows 10/11 Universal WDM PortCls WaveRT Virtual Audio Driver** for SoundMaster, plus automated build, signing, and installation scripts.

## Architecture
- **Minimal single-endpoint WaveRT render driver** (`soundmaster_vad.sys`):
  - `src/adapter.cpp`: PortCls adapter registration (`WaveSpeaker` + `TopoSpeaker` subdevices with physical pin connection).
  - `src/wave_miniport.cpp`: `IMiniportWaveRT` + `IMiniportWaveRTStream` with cyclic DMA buffer allocation and `KeQueryPerformanceCounter`-paced hardware play-cursor simulation (`44.1 / 48 / 96 kHz`, `2..8` channels, `IEEE_FLOAT` 32-bit & `PCM` 16/24/32-bit).
  - `src/topology_miniport.cpp`: `IMiniportTopology` exposing `KSNODETYPE_SPEAKER`.
  - `soundmaster_vad.inf`: Universal Windows 10/11 (`NTamd64` & `NTarm64`) `MEDIA` class INF (`PnpLockdown = 1`).
- **Zero custom kernel IOCTLs**: Windows' Core Audio engine mixes all system applications into `SoundMaster Virtual Audio`, and `soundmaster-daemon` reads the mixed stream cleanly in user mode via WASAPI loopback (`AUDCLNT_STREAMFLAGS_LOOPBACK`).

## Building & Signing (WDK 10/11)
1. Install **Visual Studio 2022** (*Desktop development with C++* + Spectre-mitigated libs) and **Windows Driver Kit (WDK 10/11)**.
2. Open a **Visual Studio Developer PowerShell** as Administrator and run:
   ```powershell
   .\scripts\build_driver.ps1 -Platform x64
   ```
3. For local development without WHQL certification, enable Test Signing once and reboot:
   ```powershell
   bcdedit /set testsigning on
   ```
4. Install the virtual device:
   ```powershell
   .\scripts\install_driver.ps1
   ```

## Production Standalone Distribution (Secure Boot Enabled)
To ship SoundMaster to end-user PCs with Secure Boot enabled:
1. Build `pkg\x64\soundmaster_vad.sys` + `soundmaster_vad.inf` and submit the `.cab` to the **Microsoft Hardware Developer Center** for **Attestation Signing** (requires an EV code-signing certificate).
2. Bundle the Microsoft counter-signed `soundmaster_vad.sys`, `soundmaster_vad.inf`, and `soundmaster_vad.cat` inside your app installer and invoke `scripts\install_driver.ps1` during setup.
3. **Compatibility mode:** On machines that already have a Microsoft-signed third-party virtual cable installed (such as **VB-Audio Virtual Cable**), `soundmaster-daemon` automatically detects the stereo virtual render endpoint (`CABLE Input`), switches Windows' default playback device to it via `IPolicyConfig`, and cleanly restores the user's original physical speakers on exit.
