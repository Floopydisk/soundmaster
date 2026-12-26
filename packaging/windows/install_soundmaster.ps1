<#
.SYNOPSIS
    Installs SoundMaster (soundmaster-daemon.exe + soundmaster-ui.exe), the bundled
    signed kernel Virtual Audio Driver (`drivers\mit-signed-vad`), Start Menu shortcut,
    and Windows Service or per-user autostart.

.PARAMETER SourceDir
    Directory containing built release executables (default: <repo>\target\release or $PSScriptRoot).

.PARAMETER InstallDir
    Target installation directory. Defaults to "$env:ProgramFiles\SoundMaster" in Service
    mode, or "$env:LOCALAPPDATA\Programs\SoundMaster" in Autostart mode.

.PARAMETER Mode
    Service   -> installs SoundMasterAudio Windows Service (requires Administrator).
    Autostart -> installs per-user HKCU Run entry (no elevation required).
    Manual    -> copies binaries and Start Menu shortcut without auto-launch registration.

.PARAMETER DriverDir
    Optional directory containing VirtualAudioDriver.inf/.sys/.cat (or soundmaster_vad.inf/.sys/.cat).
    Defaults to `<repo>\drivers\mit-signed-vad` (or `<script dir>\driver` in packaged archives).

.PARAMETER SkipDriver
    Skip staging and installing the virtual audio driver.
#>
[CmdletBinding()]
param(
    [string]$SourceDir = "",
    [string]$InstallDir = "",

    [ValidateSet("Service", "Autostart", "Manual")]
    [string]$Mode = "Autostart",

    [string]$DriverDir = "",
    [switch]$SkipDriver,
    [switch]$LaunchUi
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
if ([string]::IsNullOrWhiteSpace($SourceDir)) {
    if (Test-Path (Join-Path $PSScriptRoot "soundmaster-daemon.exe")) {
        $SourceDir = $PSScriptRoot
    } else {
        $SourceDir = Join-Path $RepoRoot "target\release"
    }
}
if ([string]::IsNullOrWhiteSpace($InstallDir)) {
    $InstallDir = if ($Mode -eq "Service") {
        Join-Path $env:ProgramFiles "SoundMaster"
    } else {
        Join-Path $env:LOCALAPPDATA "Programs\SoundMaster"
    }
}
if (-not $SkipDriver -and [string]::IsNullOrWhiteSpace($DriverDir)) {
    $localDriver = Join-Path $PSScriptRoot "driver"
    $repoMitDriver = Join-Path $RepoRoot "drivers\mit-signed-vad"
    if (Test-Path (Join-Path $localDriver "VirtualAudioDriver.inf")) {
        $DriverDir = $localDriver
    } elseif (Test-Path (Join-Path $repoMitDriver "VirtualAudioDriver.inf")) {
        $DriverDir = $repoMitDriver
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
$IconDst   = Join-Path $InstallDir "icon.ico"
Copy-Item $DaemonSrc $DaemonDst -Force
Copy-Item $UiSrc     $UiDst     -Force
$IconSrc = if (Test-Path (Join-Path $PSScriptRoot "icon.ico")) {
    Join-Path $PSScriptRoot "icon.ico"
} else {
    Join-Path $RepoRoot "crates\assets\icon.ico"
}
if (Test-Path $IconSrc) {
    Copy-Item $IconSrc $IconDst -Force
}
if (Test-Path (Join-Path $PSScriptRoot "uninstall_soundmaster.ps1")) {
    Copy-Item (Join-Path $PSScriptRoot "uninstall_soundmaster.ps1") (Join-Path $InstallDir "uninstall_soundmaster.ps1") -Force
}

$hasMitDriver = (-not [string]::IsNullOrWhiteSpace($DriverDir)) -and (Test-Path (Join-Path $DriverDir "VirtualAudioDriver.inf"))
$hasSmDriver  = (-not [string]::IsNullOrWhiteSpace($DriverDir)) -and (Test-Path (Join-Path $DriverDir "soundmaster_vad.inf"))

if (-not $SkipDriver -and ($hasMitDriver -or $hasSmDriver)) {
    Write-Host "[3/5] Staging signed Virtual Audio Driver into $InstallDir\driver..." -ForegroundColor Cyan
    $DriverDst = Join-Path $InstallDir "driver"
    New-Item -ItemType Directory -Force -Path $DriverDst | Out-Null
    Copy-Item (Join-Path $DriverDir "*") $DriverDst -Recurse -Force

    $installScriptSrc = Join-Path $RepoRoot "drivers\windows-vad\scripts\install_driver.ps1"
    $uninstallScriptSrc = Join-Path $RepoRoot "drivers\windows-vad\scripts\uninstall_driver.ps1"
    if (Test-Path $installScriptSrc) {
        Copy-Item $installScriptSrc (Join-Path $DriverDst "install_driver.ps1") -Force
    }
    if (Test-Path $uninstallScriptSrc) {
        Copy-Item $uninstallScriptSrc (Join-Path $DriverDst "uninstall_driver.ps1") -Force
    }

    $driverInstallScript = Join-Path $DriverDst "install_driver.ps1"
    if ($isAdmin) {
        if (Test-Path $driverInstallScript) {
            & $driverInstallScript -PackageDir $DriverDst
        } else {
            $infName = if ($hasMitDriver) { "VirtualAudioDriver.inf" } else { "soundmaster_vad.inf" }
            & pnputil.exe /add-driver (Join-Path $DriverDst $infName) /install
        }
    } else {
        Write-Warning "Skipping kernel driver installation because prompt is not Administrator. Re-run elevated or execute '$driverInstallScript -PackageDir `"$DriverDst`"' as Administrator."
    }
} else {
    Write-Host "[3/5] Skipping virtual audio driver installation; daemon will use any installed virtual endpoint or loopback fallback." -ForegroundColor DarkGray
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
$shortcut.Arguments = "--show"
$shortcut.WorkingDirectory = $InstallDir
$shortcut.Description = "SoundMaster — Low-Latency Virtual Audio Router & DSP"
if (Test-Path $IconDst) {
    $shortcut.IconLocation = $IconDst
}
$shortcut.Save()

if ($LaunchUi) {
    Start-Process -FilePath $UiDst -ArgumentList "--minimized"
}

Write-Host "SoundMaster installation complete ($InstallDir)." -ForegroundColor Green
