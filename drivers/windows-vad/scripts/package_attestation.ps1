<#
.SYNOPSIS
    Packages soundmaster_vad.sys (+ INF / PDB) into a Cabinet (.cab) file for
    Microsoft Hardware Developer Center Attestation Signing (Secure Boot support),
    or verifies a Microsoft-signed driver package returned from Partner Center.

.PARAMETER Platform
    Target architecture: x64 (default) or ARM64.

.PARAMETER CertThumbprint
    Optional SHA-1 thumbprint of an EV Code Signing certificate used to sign
    the submission CAB before uploading to Partner Center.

.PARAMETER TimestampUrl
    RFC 3161 timestamp server URL (default: http://timestamp.digicert.com).

.PARAMETER VerifySignedDir
    Optional directory containing the Microsoft-returned signed .sys / .cat / .inf
    to verify kernel-mode signature validity with signtool verify /kp /v.
#>
[CmdletBinding()]
param(
    [ValidateSet("x64", "ARM64")]
    [string]$Platform = "x64",

    [string]$CertThumbprint = "",
    [string]$TimestampUrl = "http://timestamp.digicert.com",
    [string]$VerifySignedDir = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

function Find-SignTool {
    $cmd = Get-Command signtool.exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    $kitBinRoot = Join-Path ${env:ProgramFiles(x86)} "Windows Kits\10\bin"
    if (Test-Path $kitBinRoot) {
        $found = Get-ChildItem -Path $kitBinRoot -Recurse -Filter "signtool.exe" -ErrorAction SilentlyContinue |
            Where-Object { $_.FullName -match "\\x64\\" } |
            Sort-Object FullName -Descending |
            Select-Object -First 1
        if ($found) { return $found.FullName }
    }
    return $null
}

$signtool = Find-SignTool

if (-not [string]::IsNullOrWhiteSpace($VerifySignedDir)) {
    if (-not $signtool) {
        throw "signtool.exe not found under Windows Kits\10\bin."
    }
    $signedSys = Join-Path $VerifySignedDir "soundmaster_vad.sys"
    $signedCat = Join-Path $VerifySignedDir "soundmaster_vad.cat"
    if (-not (Test-Path $signedSys) -or -not (Test-Path $signedCat)) {
        throw "Expected signed soundmaster_vad.sys and soundmaster_vad.cat inside $VerifySignedDir"
    }
    Write-Host "Verifying Microsoft Attestation / WHQL kernel-mode signature..." -ForegroundColor Cyan
    & $signtool verify /kp /v $signedSys
    if ($LASTEXITCODE -ne 0) { throw "signtool verify failed on $signedSys" }
    & $signtool verify /pa /v $signedCat
    if ($LASTEXITCODE -ne 0) { throw "signtool verify failed on $signedCat" }
    Write-Host "Kernel-mode driver signatures verified cleanly!" -ForegroundColor Green
    exit 0
}

$DriverRoot = Split-Path -Parent $PSScriptRoot
$PkgDir     = Join-Path $DriverRoot "pkg\$Platform"
$SysPath    = Join-Path $PkgDir "soundmaster_vad.sys"
$InfPath    = Join-Path $PkgDir "soundmaster_vad.inf"
$PdbPath    = Join-Path $PkgDir "soundmaster_vad.pdb"

if (-not (Test-Path $SysPath) -or -not (Test-Path $InfPath)) {
    throw "Driver artifacts missing in $PkgDir. Run .\scripts\build_driver.ps1 -Platform $Platform first."
}

$makecab = Get-Command makecab.exe -ErrorAction SilentlyContinue
if (-not $makecab) {
    throw "makecab.exe not found on PATH."
}

$CabDir  = Join-Path $PkgDir "attestation"
New-Item -ItemType Directory -Force -Path $CabDir | Out-Null
$CabName = "SoundMasterVad_${Platform}_Attestation.cab"
$CabPath = Join-Path $CabDir $CabName
$DdfPath = Join-Path $CabDir "SoundMasterVad_${Platform}.ddf"

$ddfLines = @(
    ".OPTION EXPLICIT",
    ".Set CabinetNameTemplate=$CabName",
    ".Set DiskDirectoryTemplate=$CabDir",
    ".Set CompressionType=MSZIP",
    ".Set Cabinet=ON",
    ".Set Compress=ON",
    ".Set DestinationDir=SoundMasterVAD",
    "`"$SysPath`"",
    "`"$InfPath`""
)
if (Test-Path $PdbPath) {
    $ddfLines += "`"$PdbPath`""
}

Set-Content -Path $DdfPath -Value $ddfLines -Encoding ASCII

Write-Host "[1/2] Creating Attestation Cabinet $CabPath..." -ForegroundColor Cyan
& $makecab.Source /f $DdfPath
if ($LASTEXITCODE -ne 0 -or -not (Test-Path $CabPath)) {
    throw "makecab.exe failed to produce $CabPath"
}

if (-not [string]::IsNullOrWhiteSpace($CertThumbprint)) {
    if (-not $signtool) {
        throw "signtool.exe not found to sign attestation CAB."
    }
    Write-Host "[2/2] EV-signing $CabName ($CertThumbprint)..." -ForegroundColor Cyan
    & $signtool sign /v /sha1 $CertThumbprint /fd SHA256 /tr $TimestampUrl /td SHA256 $CabPath
    if ($LASTEXITCODE -ne 0) {
        throw "signtool EV signing failed with exit code $LASTEXITCODE"
    }
    Write-Host "Attestation CAB signed and ready for Partner Center upload: $CabPath" -ForegroundColor Green
} else {
    Write-Warning "[2/2] No -CertThumbprint provided; unsigned CAB written to $CabPath. Sign with your EV certificate before uploading to Microsoft Partner Center."
}
