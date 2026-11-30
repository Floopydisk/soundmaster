<#
.SYNOPSIS
    Installs the SoundMaster Virtual Audio Device driver package on Windows 10/11,
    or verifies that a compatible signed virtual audio endpoint is already active.

.DESCRIPTION
    Run from an elevated (Administrator) PowerShell prompt.
    If a signed `pkg\<Arch>\soundmaster_vad.inf` package is present, stages it into
    the Windows Driver Store via `pnputil` and creates the `ROOT\SoundMasterVAD`
    device node via `devcon` (or `pnputil /add-driver ... /install`).
#>
[CmdletBinding()]
param(
    [string]$PackageDir = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$DriverRoot = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($PackageDir)) {
    $arch = if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") { "ARM64" } else { "x64" }
    $PackageDir = Join-Path $DriverRoot "pkg\$arch"
}

$InfPath = Join-Path $PackageDir "soundmaster_vad.inf"
$SysPath = Join-Path $PackageDir "soundmaster_vad.sys"

Write-Host "Checking existing virtual audio endpoints..." -ForegroundColor Cyan
$existing = Get-PnpDevice -Class AudioEndpoint -Status OK -ErrorAction SilentlyContinue |
    Where-Object { $_.FriendlyName -match 'SoundMaster Virtual|CABLE Input|Virtual Audio Cable' }
if ($existing) {
    Write-Host "Active compatible virtual audio endpoint(s) already detected:" -ForegroundColor Green
    $existing | ForEach-Object { Write-Host "  - $($_.FriendlyName)" }
}

if (-not (Test-Path $InfPath) -or -not (Test-Path $SysPath)) {
    Write-Warning "Built driver package not found at $PackageDir."
    Write-Host "Options to provide a virtual audio endpoint:" -ForegroundColor Yellow
    Write-Host "  1. Build our first-party driver with WDK:  .\scripts\build_driver.ps1"
    Write-Host "  2. Or install a pre-signed virtual cable (e.g., VB-Audio Virtual Cable) — SoundMaster detects and manages it automatically."
    exit 1
}

$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)
if (-not $isAdmin) {
    throw "Driver installation requires an Administrator PowerShell prompt."
}

Write-Host "Staging driver into Windows Driver Store via pnputil..." -ForegroundColor Cyan
& pnputil.exe /add-driver $InfPath /install
if ($LASTEXITCODE -ne 0) {
    throw "pnputil failed with exit code $LASTEXITCODE. If using a test-signed driver, ensure Test Signing is enabled (`bcdedit /set testsigning on`)."
}

$devcon = Get-Command devcon -ErrorAction SilentlyContinue
if ($devcon) {
    Write-Host "Creating ROOT\SoundMasterVAD virtual device node..." -ForegroundColor Cyan
    & $devcon.Source install $InfPath "ROOT\SoundMasterVAD"
} else {
    Write-Warning "devcon.exe not found on PATH; driver staged in Driver Store. Run 'devcon install soundmaster_vad.inf ROOT\SoundMasterVAD' (or use Device Manager -> Add legacy hardware) if the endpoint does not appear automatically."
}

Write-Host "SoundMaster Virtual Audio Device installation complete." -ForegroundColor Green
