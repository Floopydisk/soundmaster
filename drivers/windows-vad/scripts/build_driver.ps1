<#
.SYNOPSIS
    Builds and signs the SoundMaster Virtual Audio Device (soundmaster_vad.sys) package
    using Visual Studio + Windows Driver Kit (WDK 10/11).

.PARAMETER Platform
    Target architecture: x64 (default) or ARM64.

.PARAMETER CertSubject
    Certificate subject name for signing (defaults to local dev test cert).
#>
[CmdletBinding()]
param(
    [ValidateSet("x64", "ARM64")]
    [string]$Platform = "x64",
    [string]$CertSubject = "SoundMaster Test Driver Cert"
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$DriverRoot = Split-Path -Parent $PSScriptRoot
$ProjPath   = Join-Path $DriverRoot "soundmaster_vad.vcxproj"
$OutPkg     = Join-Path $DriverRoot "pkg\$Platform"

$msbuild = Get-Command msbuild -ErrorAction SilentlyContinue
if (-not $msbuild) {
    throw "msbuild.exe not found. Run this script from a Visual Studio 2022 Developer PowerShell with WDK 10/11 installed."
}

Write-Host "[1/3] Building soundmaster_vad.sys ($Platform Release)..." -ForegroundColor Cyan
& $msbuild.Source $ProjPath /t:Rebuild /p:Configuration=Release /p:Platform=$Platform /m

New-Item -ItemType Directory -Force -Path $OutPkg | Out-Null
$BuiltSys = Join-Path $DriverRoot "$Platform\Release\soundmaster_vad.sys"
if (-not (Test-Path $BuiltSys)) {
    throw "Expected driver binary not found at $BuiltSys"
}

Copy-Item $BuiltSys (Join-Path $OutPkg "soundmaster_vad.sys") -Force
Copy-Item (Join-Path $DriverRoot "soundmaster_vad.inf") (Join-Path $OutPkg "soundmaster_vad.inf") -Force

$inf2cat = Get-Command inf2cat -ErrorAction SilentlyContinue
$signtool = Get-Command signtool -ErrorAction SilentlyContinue
if (-not $inf2cat -or -not $signtool) {
    Write-Warning "inf2cat/signtool not on PATH; package copied to $OutPkg unsigned. Sign before installation."
    exit 0
}

Write-Host "[2/3] Generating driver catalog (soundmaster_vad.cat)..." -ForegroundColor Cyan
$osTag = if ($Platform -eq "ARM64") { "10_ARM64" } else { "10_X64" }
& $inf2cat.Source /driver:$OutPkg /os:$osTag

Write-Host "[3/3] Signing catalog and driver with '$CertSubject'..." -ForegroundColor Cyan
$cert = Get-ChildItem Cert:\LocalMachine\My | Where-Object { $_.Subject -eq "CN=$CertSubject" } | Select-Object -First 1
if (-not $cert) {
    Write-Host "Creating self-signed test certificate CN=$CertSubject..." -ForegroundColor Yellow
    $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject "CN=$CertSubject" -CertStoreLocation "Cert:\LocalMachine\My"
    $cerFile = Join-Path $OutPkg "SoundMasterTest.cer"
    Export-Certificate -Cert $cert -FilePath $cerFile | Out-Null
    Import-Certificate -FilePath $cerFile -CertStoreLocation "Cert:\LocalMachine\Root" | Out-Null
    Import-Certificate -FilePath $cerFile -CertStoreLocation "Cert:\LocalMachine\TrustedPublisher" | Out-Null
}

& $signtool.Source sign /v /fd SHA256 /s My /n $CertSubject `
    (Join-Path $OutPkg "soundmaster_vad.cat") `
    (Join-Path $OutPkg "soundmaster_vad.sys")

Write-Host "Done! Signed package ready at: $OutPkg" -ForegroundColor Green
