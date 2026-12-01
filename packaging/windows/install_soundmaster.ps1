<#
.SYNOPSIS
    Installs SoundMaster (soundmaster-daemon.exe + soundmaster-ui.exe), optional signed
    virtual audio driver, Start Menu shortcut, and Windows Service or per-user autostart.

.PARAMETER SourceDir
    Directory containing built release executables (default: <repo>\target\release).

.PARAMETER InstallDir
    Target installation directory. Defaults to "$env:ProgramFiles\SoundMaster" in Service
    mode, or "$env:LOCALAPPDATA\Programs\SoundMaster" in Autostart mode.

.PARAMETER Mode
    Service   -> installs SoundMasterAudio Windows Service (requires Administrator).
    Autostart -> installs per-user HKCU Run entry (no elevation required).
    Manual    -> copies binaries and Start Menu shortcut without auto-launch registration.

.PARAMETER DriverDir
    Optional directory containing signed soundmaster_vad.inf + soundmaster_vad.sys + .cat.
#>
[CmdletBinding()]
param(
    [string]$SourceDir = "",
    [string]$InstallDir = "",

    [ValidateSet("Service", "Autostart", "Manual")]
    [string]$Mode = "Autostart",

    [string]$DriverDir = "",
    [switch]$LaunchUi
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
if ([string]::IsNullOrWhiteSpace($SourceDir)) {
    $SourceDir = Join-Path $RepoRoot "target\release"
}
if ([string]::IsNullOrWhiteSpace($InstallDir)) {
    $InstallDir = if ($Mode -eq "Service") {
        Join-Path $env:ProgramFiles "SoundMaster"
    } else {
        Join-Path $env:LOCALAPPDATA "Programs\SoundMaster"
    }
}

$DaemonSrc = Join-Path $SourceDir "soundmaster-daemon.exe"
$UiSrc     = Join-Path $SourceDir "soundmaster-ui.exe"
if (-not (Test-Path $DaemonSrc) -or -not (Test-Path $UiSrc)) {
    throw "Release binaries not found in '$SourceDir'. Build first with: cargo build --release"
}

$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)
if ($Mode -eq "Service" -and -not $isAdmin) {
    throw "-Mode Service requires an elevated Administrator PowerShell prompt."
}

Write-Host "[1/5] Stopping any running SoundMaster processes..." -ForegroundColor Cyan
Get-Process -Name "soundmaster-ui", "soundmaster-daemon" -ErrorAction SilentlyContinue |
    Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 300

Write-Host "[2/5] Installing binaries into $InstallDir..." -ForegroundColor Cyan
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$DaemonDst = Join-Path $InstallDir "soundmaster-daemon.exe"
$UiDst     = Join-Path $InstallDir "soundmaster-ui.exe"
Copy-Item $DaemonSrc $DaemonDst -Force
Copy-Item $UiSrc     $UiDst     -Force
Copy-Item (Join-Path $PSScriptRoot "uninstall_soundmaster.ps1") (Join-Path $InstallDir "uninstall_soundmaster.ps1") -Force

if (-not [string]::IsNullOrWhiteSpace($DriverDir) -and (Test-Path (Join-Path $DriverDir "soundmaster_vad.inf"))) {
    Write-Host "[3/5] Staging signed SoundMaster Virtual Audio Driver..." -ForegroundColor Cyan
    $DriverDst = Join-Path $InstallDir "driver"
    New-Item -ItemType Directory -Force -Path $DriverDst | Out-Null
    Copy-Item (Join-Path $DriverDir "*") $DriverDst -Recurse -Force
    if ($isAdmin) {
        & pnputil.exe /add-driver (Join-Path $DriverDst "soundmaster_vad.inf") /install
        if ($LASTEXITCODE -ne 0) {
            Write-Warning "pnputil exited with code $LASTEXITCODE. Ensure driver is attestation/EV signed (or test signing is enabled)."
        }
    } else {
        Write-Warning "Skipping pnputil driver install because prompt is not Administrator."
    }
} else {
    Write-Host "[3/5] No custom driver directory specified; daemon will use installed virtual endpoint or loopback fallback." -ForegroundColor DarkGray
}

Write-Host "[4/5] Configuring startup mode ($Mode)..." -ForegroundColor Cyan
switch ($Mode) {
    "Service" {
        & $DaemonDst --install-service
        if ($LASTEXITCODE -ne 0) { throw "Failed to register SoundMasterAudio Windows Service." }
        & sc.exe start SoundMasterAudio | Out-Null
    }
    "Autostart" {
        & $DaemonDst --install-autostart
        if ($LASTEXITCODE -ne 0) { throw "Failed to register HKCU autostart." }
        Start-Process -FilePath $DaemonDst -WindowStyle Hidden
    }
    "Manual" {
        Write-Host "Manual mode selected; skipping automatic service/autostart registration." -ForegroundColor Gray
    }
}

Write-Host "[5/5] Creating Start Menu shortcut..." -ForegroundColor Cyan
$StartMenuDir = if ($Mode -eq "Service") {
    Join-Path $env:ProgramData "Microsoft\Windows\Start Menu\Programs"
} else {
    Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs"
}
$ShortcutPath = Join-Path $StartMenuDir "SoundMaster.lnk"
$shell = New-Object -ComObject WScript.Shell
$shortcut = $shell.CreateShortcut($ShortcutPath)
$shortcut.TargetPath = $UiDst
$shortcut.WorkingDirectory = $InstallDir
$shortcut.Description = "SoundMaster — Low-Latency Virtual Audio Router & DSP"
$shortcut.Save()

if ($LaunchUi) {
    Start-Process -FilePath $UiDst
}

Write-Host "SoundMaster installation complete ($InstallDir)." -ForegroundColor Green
