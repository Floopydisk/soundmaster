# Windows Virtual Audio Endpoint Driver Guide

This guide explains why a companion virtual audio endpoint driver is required on Windows, how to build and test-sign a minimal **SysVAD**-derived virtual playback soundcard, and how SoundMaster binds to it (with automatic WASAPI loopback fallback for day-one development).

---

## 1. Why Windows Requires a Virtual Audio Driver

Unlike Linux PipeWire (which allows user-mode applications to instantiate virtual `Audio/Sink` nodes on the fly), Windows Core Audio (`MMDevice` / WASAPI) restricts audio endpoint registration to the Windows Audio Driver stack (**WDM PortCls / WaveRT** or **UMDF / ACX**).

For SoundMaster to sit cleanly in front of every Windows application (Chrome, Spotify, games, Discord, DAWs) as the system's **Default Playback Device**:
1. Windows must see a virtual render device (e.g., **"Speakers (SoundMaster Virtual Audio)"**) in *Sound Settings*.
2. Applications render audio into that virtual endpoint.
3. SoundMaster's `soundmaster-daemon` opens a low-latency **WASAPI Loopback Capture** stream (`AUDCLNT_STREAMFLAGS_LOOPBACK`) on that virtual endpoint (`crates/backend-windows/src/virtual_dev.rs`), processes the audio through `core-dsp`, and fans it out to all physical outputs (USB DAC, onboard speakers, subwoofer, Bluetooth).

> **Immediate Day-One Testing Without Installing a Driver:**
> If no virtual endpoint is detected, `VirtualEndpointManager::resolve_capture_endpoint()` automatically falls back to **WASAPI Loopback Capture** on the active default playback device (and skips routing back into that same device to prevent feedback). Alternatively, you can install any existing signed virtual cable driver (such as **VB-Cable**) — SoundMaster detects devices matching `"Virtual"` / `"Cable"` automatically!

---

## 2. Microsoft SysVAD (System Virtual Audio Device) Overview

Microsoft publishes the official reference virtual audio driver in the Windows Driver Samples repository:
- Repository: <https://github.com/microsoft/Windows-driver-samples/tree/main/audio/sysvad>

SysVAD is a **WaveRT (Wave Real-Time)** PortCls miniport driver supporting:
- Multiple virtual render and capture endpoints (Speaker, Headphone, HDMI, Microphone)
- Shared and Exclusive WASAPI modes
- Standard PCM & IEEE Float formats (`44.1 kHz`, `48 kHz`, `96 kHz`, `192 kHz`, 16/24/32-bit)
- Clean Win10/Win11 x64 & ARM64 support

For SoundMaster, you only need a **single stereo (or 7.1) virtual render endpoint** — all other SysVAD subdevices (tablet speaker, mic array, Bluetooth HFP) can be disabled in the adapter initialization table to keep the driver minimal and rock-solid.

---

## 3. Prerequisites & Building SysVAD

### Required Tooling
1. **Visual Studio 2022** with the *Desktop development with C++* workload and *MSVC v143 Spectre-mitigated libs (x64)*.
2. **Windows 11 SDK** (matching your WDK version).
3. **Windows Driver Kit (WDK)** (integrated Visual Studio extension).

### Step-by-Step Build
1. Clone Microsoft's driver samples:
   ```powershell
   git clone --depth 1 https://github.com/microsoft/Windows-driver-samples.git
   cd Windows-driver-samples\audio\sysvad
   ```
2. Open `sysvad.sln` in Visual Studio 2022.
3. Strip unnecessary endpoints in `TabletAudioSample\adapter.cpp`:
   - Keep `InstallSubdevice` for `SpeakerWave` / `SpeakerTopo` only (rename friendly name strings to `"SoundMaster Virtual Audio"`).
   - Ensure the virtual WaveRT render pin exposes `48000 Hz`, `44100 Hz`, `96000 Hz` stereo `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT` and `KSDATAFORMAT_SUBTYPE_PCM` in `speakerwavtable.h`.
   - Note: Because WaveRT virtual buffers are serviced by Windows' audio engine, enabling loopback on the render pin requires no extra kernel-to-user IOCTL code — WASAPI's built-in `AUDCLNT_STREAMFLAGS_LOOPBACK` reads the rendered mix directly at lowest latency!
4. Select **Release | x64** and build `TabletAudioSample`.
   Outputs land in `x64\Release\TabletAudioSample\` (`tabletaudiosample.sys`, `tabletaudiosample.inf`, `tabletaudiosample.cat`).

---

## 4. Minimal INF Skeleton (`soundmaster_vad.inf`)

Customize the INF file so Windows displays **"SoundMaster Virtual Audio"** cleanly in Device Manager and Sound Settings:

```ini
;
; SoundMaster Virtual Audio Endpoint (SysVAD-derived WaveRT Driver)
;
[Version]
Signature   = "$WINDOWS NT$"
Class       = MEDIA
ClassGuid   = {4d36e96c-e325-11ce-bfc1-08002be10318}
Provider    = %ProviderName%
CatalogFile = soundmaster_vad.cat
DriverVer   = 11/28/2026,0.1.0.0
PnpLockdown = 1

[Manufacturer]
%MfgName% = SoundMasterDevice,NTamd64.10.0...16299

[SoundMasterDevice.NTamd64.10.0...16299]
%SoundMaster.DeviceDesc% = SoundMaster_Install, ROOT\SoundMasterVAD

[SoundMaster_Install.NT]
Include    = ks.inf, wdmaudio.inf
Needs      = KS.Registration, WDMAUDIO.Registration
CopyFiles  = SoundMaster_CopyList
AddReg     = SoundMaster_AddReg

[SoundMaster_Install.NT.Interfaces]
AddInterface = %KSCATEGORY_AUDIO%,    %KSNAME_WaveSpeaker%, SoundMaster.I.WaveSpeaker
AddInterface = %KSCATEGORY_RENDER%,   %KSNAME_WaveSpeaker%, SoundMaster.I.WaveSpeaker
AddInterface = %KSCATEGORY_REALTIME%, %KSNAME_WaveSpeaker%, SoundMaster.I.WaveSpeaker
AddInterface = %KSCATEGORY_AUDIO%,    %KSNAME_TopoSpeaker%, SoundMaster.I.TopoSpeaker
AddInterface = %KSCATEGORY_TOPOLOGY%, %KSNAME_TopoSpeaker%, SoundMaster.I.TopoSpeaker

[SoundMaster.I.WaveSpeaker]
AddReg = SoundMaster.I.WaveSpeaker.AddReg

[SoundMaster.I.WaveSpeaker.AddReg]
HKR,,CLSID,,%Proxy.CLSID%
HKR,,FriendlyName,,%SoundMaster.WaveSpeaker.szPname%

[SoundMaster.I.TopoSpeaker]
AddReg = SoundMaster.I.TopoSpeaker.AddReg

[SoundMaster.I.TopoSpeaker.AddReg]
HKR,,CLSID,,%Proxy.CLSID%
HKR,,FriendlyName,,%SoundMaster.TopoSpeaker.szPname%

[SoundMaster_Install.NT.Services]
AddService = SoundMasterVAD, 0x00000002, SoundMaster_Service_Inst

[SoundMaster_Service_Inst]
DisplayName   = %SoundMaster.SvcDesc%
ServiceType   = 1               ; SERVICE_KERNEL_DRIVER
StartType     = 3               ; SERVICE_DEMAND_START
ErrorControl  = 1               ; SERVICE_ERROR_NORMAL
ServiceBinary = %13%\soundmaster_vad.sys

[SoundMaster_CopyList]
soundmaster_vad.sys

[DestinationDirs]
DefaultDestDir = 13

[Strings]
ProviderName                    = "SoundMaster Audio"
MfgName                         = "SoundMaster Audio"
SoundMaster.DeviceDesc          = "SoundMaster Virtual Audio Device"
SoundMaster.SvcDesc             = "SoundMaster Virtual Audio Driver Service"
SoundMaster.WaveSpeaker.szPname = "SoundMaster Virtual Audio"
SoundMaster.TopoSpeaker.szPname = "SoundMaster Virtual Mixer"
KSNAME_WaveSpeaker              = "WaveSpeaker"
KSNAME_TopoSpeaker              = "TopoSpeaker"
Proxy.CLSID                     = "{17CCA744-ECD0-11D0-B908-00A0C9223196}"
KSCATEGORY_AUDIO                = "{6994AD04-93EF-11D0-A3CC-00A0C9223196}"
KSCATEGORY_RENDER               = "{65E8773E-8F56-11D0-A3B9-00A0C9223196}"
KSCATEGORY_REALTIME             = "{EB115FFC-10C8-4964-831D-6DCB02E6F23F}"
KSCATEGORY_TOPOLOGY             = "{DDA54A40-1E4C-11D1-A050-405705C10000}"
```

---

## 5. Test Signing & Installing for Local Development

Windows x64 requires kernel-mode drivers to be signed. For development machines:

### Step 1: Enable Test Signing (Administrator PowerShell)
```powershell
bcdedit /set testsigning on
# Reboot Windows once after running this command.
```
*(Note: Secure Boot must be disabled in UEFI/BIOS while `testsigning` is active.)*

### Step 2: Create a Self-Signed Test Certificate
```powershell
$cert = New-SelfSignedCertificate `
    -Type CodeSigningCert `
    -Subject "CN=SoundMaster Test Driver Cert" `
    -CertStoreLocation "Cert:\LocalMachine\My"

Export-Certificate -Cert $cert -FilePath "SoundMasterTest.cer"
Import-Certificate -FilePath "SoundMasterTest.cer" -CertStoreLocation "Cert:\LocalMachine\Root"
Import-Certificate -FilePath "SoundMasterTest.cer" -CertStoreLocation "Cert:\LocalMachine\TrustedPublisher"
```

### Step 3: Generate Catalog & Sign the Driver Package
From a WDK **x64 Native Tools Command Prompt**:
```cmd
inf2cat /driver:.\pkg /os:10_X64
signtool sign /v /fd SHA256 /s My /n "SoundMaster Test Driver Cert" /t http://timestamp.digicert.com .\pkg\soundmaster_vad.cat .\pkg\soundmaster_vad.sys
```

### Step 4: Install the Virtual Audio Device
Using `devcon.exe` (included in the WDK under `Tools\x64`):
```cmd
devcon install .\pkg\soundmaster_vad.inf ROOT\SoundMasterVAD
```
Verify in **Windows Sound Settings** (`mmsys.cpl`) that **"SoundMaster Virtual Audio"** appears under Playback devices, and set it as the **Default Device**.

---

## 6. How SoundMaster Binds to the Virtual Endpoint

Inside `crates/backend-windows/src/virtual_dev.rs`:
1. `VirtualEndpointManager` enumerates all active `eRender` endpoints via `IMMDeviceEnumerator`.
2. It searches for an endpoint whose friendly name matches `EngineProfile::virtual_input_pattern` (default `"SoundMaster Virtual"`), or any endpoint classified as `DeviceType::Virtual`.
3. It binds a `WasapiLoopbackCapture` stream (`AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`) to that endpoint on an MMCSS `"Pro Audio"` thread.
4. Captured audio flows into `DspGraph` and out to every selected physical device with per-device PI clock-drift compensation.

---

## 7. Production Distribution & WHQL Attestation Signing

For distributing SoundMaster to end users without enabling Test Signing:
1. Obtain an **Extended Validation (EV) Code Signing Certificate** from a Microsoft-trusted CA.
2. Register a **Microsoft Hardware Developer Center** account.
3. Package the built driver as a `.cab` file, sign it with your EV certificate, and submit it for **Attestation Signing** (or full HLK/WHQL certification for Windows Update distribution).
4. Microsoft counter-signs the `.cat` and `.sys` files so they install seamlessly on Secure Boot Windows 10/11 systems via `pnputil /add-driver soundmaster_vad.inf /install`.
