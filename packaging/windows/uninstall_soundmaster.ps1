<#
.SYNOPSIS
    Cleanly stops SoundMaster, unregisters service/autostart, removes shortcuts, and deletes installed binaries.
#>
[CmdletBinding()]
param(
    [string]$InstallDir = "",
    [switch]$RemoveDriver
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

if ([string]::IsNullOrWhiteSpace($InstallDir)) {
    $progDir = Join-Path $env:ProgramFiles "SoundMaster"
    $localDir = Join-Path $env:LOCALAPPDATA "Programs\SoundMaster"
    if (Test-Path $progDir) {
        $InstallDir = $progDir
    } elseif (Test-Path $localDir) {
        $InstallDir = $localDir
    } else {
        $InstallDir = $localDir
    }
}

$DaemonExe = Join-Path $InstallDir "soundmaster-daemon.exe"

Write-Host "[1/4] Stopping running SoundMaster processes & unregistering startup..." -ForegroundColor Cyan
if (Test-Path $DaemonExe) {
    & $DaemonExe --uninstall-autostart 2>$null | Out-Null
    $svc = Get-Service -Name "SoundMasterAudio" -ErrorAction SilentlyContinue
    if ($svc) {
        & $DaemonExe --uninstall-service
    }
}

Get-Process -Name "soundmaster-ui", "soundmaster-daemon" -ErrorAction SilentlyContinue |
    Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 300

Write-Host "[2/4] Removing Start Menu shortcuts..." -ForegroundColor Cyan
foreach ($dir in @(
    (Join-Path $env:ProgramData "Microsoft\Windows\Start Menu\Programs"),
    (Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs")
)) {
    $lnk = Join-Path $dir "SoundMaster.lnk"
    if (Test-Path $lnk) {
        Remove-Item $lnk -Force
    }
}

if ($RemoveDriver) {
    Write-Host "[3/4] Removing SoundMaster Virtual Audio driver from Driver Store..." -ForegroundColor Cyan
    $oemInf = Get-ChildItem "$env:SystemRoot\INF\oem*.inf" -ErrorAction SilentlyContinue |
        Select-String -Pattern "SoundMasterVAD" -List
    foreach ($hit in $oemInf) {
        $leaf = Split-Path -Leaf $hit.Path
        & pnputil.exe /delete-driver $leaf /uninstall /force
    }
} else {
    Write-Host "[3/4] Preserving Driver Store package (pass -RemoveDriver to remove)." -ForegroundColor DarkGray
}

Write-Host "[4/4] Cleaning install directory $InstallDir..." -ForegroundColor Cyan
if (Test-Path $InstallDir) {
    Remove-Item -Path $InstallDir -Recurse -Force
}

Write-Host "SoundMaster uninstalled cleanly." -ForegroundColor Green
