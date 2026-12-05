# SoundMaster Windows Packaging, Driver Signing & Service Guide

## 1. Build Release Binaries

```powershell
cargo build --release --workspace
```

Outputs:
- `target\release\soundmaster-daemon.exe`
- `target\release\soundmaster-ui.exe`

---

## 2. Signed Kernel Virtual Audio Driver (`drivers\mit-signed-vad`)

SoundMaster bundles a pre-signed, MIT-licensed kernel-level Virtual Audio Driver (`Virtual Audio Driver by MTT`, `ROOT\VirtualAudioDriver`) in `drivers\mit-signed-vad\`:

- `VirtualAudioDriver.inf`
- `VirtualAudioDriver.sys` (SignPath Foundation signed)
- `virtualaudiodriver.cat` (SignPath Foundation signed)

Install or uninstall standalone (Administrator PowerShell):
```powershell
.\drivers\windows-vad\scripts\install_driver.ps1
.\drivers\windows-vad\scripts\uninstall_driver.ps1
```

Both `packaging\windows\install_soundmaster.ps1` and the Inno Setup installer (`packaging\windows\soundmaster.iss`) automatically bundle and install this signed driver without requiring WDK or Test Signing.

### Optional: Building First-Party `soundmaster_vad.sys` (WDK 10/11 Required)

Compiling the WaveRT kernel driver requires **Visual Studio 2022 (Desktop C++ + Spectre-mitigated libraries)** and **Windows Driver Kit (WDK 10/11)** matching your Windows SDK version.

### Local Test Signing (Development Only)

```powershell
# Once per machine (Administrator PowerShell + reboot):
bcdedit /set testsigning on

# Build & self-sign into drivers\windows-vad\pkg\x64:
.\drivers\windows-vad\scripts\build_driver.ps1 -Platform x64 -Mode TestSign
.\drivers\windows-vad\scripts\install_driver.ps1
```

### Production Secure Boot Distribution (EV + Microsoft Attestation Signing)

End-user Windows 10/11 PCs with Secure Boot enabled require Microsoft's counter-signature:

1. Obtain an **EV Code Signing certificate** (hardware token / HSM) and register in **Microsoft Partner Center (Hardware Program)**.
2. Build & sign the Release driver package + Attestation submission CAB:
   ```powershell
   .\drivers\windows-vad\scripts\build_driver.ps1 `
       -Platform x64 `
       -Mode Release `
       -CertThumbprint "<YOUR_EV_CERT_SHA1>" `
       -CreateAttestationCab
   ```
3. Upload `drivers\windows-vad\pkg\x64\attestation\SoundMasterVad_x64_Attestation.cab` to Partner Center under **Hardware -> Submit new hardware -> Attestation Signing**.
4. Download the Microsoft-signed `.sys`, `.cat`, and `.inf` into `drivers\windows-vad\pkg\x64\signed` and verify locally:
   ```powershell
   .\drivers\windows-vad\scripts\package_attestation.ps1 -VerifySignedDir .\drivers\windows-vad\pkg\x64\signed
   ```

---

## 3. Standalone Installer Options

### Option A — Built-in PowerShell Installer (Immediate, Zero Extra Tools)

**Per-user autostart (non-elevated):**
```powershell
.\packaging\windows\install_soundmaster.ps1 -Mode Autostart -LaunchUi
```

**System Windows Service (`SoundMasterAudio`) + signed driver (Administrator):**
```powershell
.\packaging\windows\install_soundmaster.ps1 -Mode Service -DriverDir .\drivers\windows-vad\pkg\x64\signed -LaunchUi
```

**Uninstall:**
```powershell
.\packaging\windows\uninstall_soundmaster.ps1
```

### Option B — Inno Setup EXE (`iscc.exe`)

```powershell
iscc.exe .\packaging\windows\soundmaster.iss
```

### Option C — WiX v4 MSI (`wix.exe`)

```powershell
wix build .\packaging\windows\soundmaster.wxs -arch x64 -o .\packaging\windows\out\SoundMaster-0.1.0-x64.msi
```

---

## 4. Daemon Service & Autostart CLI Flags

- `soundmaster-daemon --service`: Runs under Windows Service Control Manager (`SoundMasterAudio`).
- `soundmaster-daemon --install-service` / `--uninstall-service`: Registers or removes the Windows Service (requires Administrator).
- `soundmaster-daemon --install-autostart` / `--uninstall-autostart`: Manages `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\SoundMasterDaemon`.
- Single-instance mutex (`Local\SoundMasterDaemon_v1` / `Global\SoundMasterDaemon_v1` / `Local\SoundMasterUi_v1`) prevents duplicate instances from colliding on WASAPI endpoints or IPC pipes.
- Local IPC Named Pipe (`\\.\pipe\soundmaster-engine`) restricts access via `SDDL` (`SY`, `BA`, `IU`, `OW`) and rejects remote clients.
