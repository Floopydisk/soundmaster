<#
.SYNOPSIS
    Builds and signs the SoundMaster Virtual Audio Device (soundmaster_vad.sys) package
    using Visual Studio 2022 + Windows Driver Kit (WDK 10/11).

.PARAMETER Platform
    Target architecture: x64 (default) or ARM64.

.PARAMETER Mode
    TestSign (local self-signed dev cert) or Release (EV / organization cert + timestamp).

.PARAMETER CertSubject
    Certificate subject name for TestSign mode (defaults to "SoundMaster Test Driver Cert").

.PARAMETER CertThumbprint
    SHA-1 certificate thumbprint in Cert:\CurrentUser\My or Cert:\LocalMachine\My for Release signing.

.PARAMETER TimestampUrl
    RFC 3161 timestamp server URL used in Release mode.

.PARAMETER CreateAttestationCab
    Also invoke package_attestation.ps1 after building the driver package.
#>
[CmdletBinding()]
param(
    [ValidateSet("x64", "ARM64")]
    [string]$Platform = "x64",

    [ValidateSet("TestSign", "Release")]
    [string]$Mode = "TestSign",

    [string]$CertSubject = "SoundMaster Test Driver Cert",
    [string]$CertThumbprint = "",
    [string]$TimestampUrl = "http://timestamp.digicert.com",
    [switch]$CreateAttestationCab
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

function Find-MsBuildPath {
    $cmd = Get-Command msbuild.exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }

    $vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
    if (Test-Path $vswhere) {
        $found = & $vswhere -latest -products * -requires Microsoft.Component.MSBuild -find "MSBuild\**\Bin\MSBuild.exe" |
            Select-Object -First 1
        if ($found -and (Test-Path $found)) { return $found }
    }

    $candidates = @(
        (Join-Path $env:ProgramFiles "Microsoft Visual Studio\2022\BuildTools\MSBuild\Current\Bin\MSBuild.exe"),
        (Join-Path $env:ProgramFiles "Microsoft Visual Studio\2022\Community\MSBuild\Current\Bin\MSBuild.exe"),
        (Join-Path $env:ProgramFiles "Microsoft Visual Studio\2022\Professional\MSBuild\Current\Bin\MSBuild.exe"),
        (Join-Path $env:ProgramFiles "Microsoft Visual Studio\2022\Enterprise\MSBuild\Current\Bin\MSBuild.exe"),
        (Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\2022\BuildTools\MSBuild\Current\Bin\MSBuild.exe")
    )
    foreach ($candidate in $candidates) {
        if ($candidate -and (Test-Path $candidate)) { return $candidate }
    }
    return $null
}

function Find-KitTool {
    param(
        [Parameter(Mandatory = $true)][string]$ToolName,
        [string]$Arch = "x64"
    )
    $cmd = Get-Command $ToolName -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }

    $kitBinRoot = Join-Path ${env:ProgramFiles(x86)} "Windows Kits\10\bin"
    if (Test-Path $kitBinRoot) {
        $matches = Get-ChildItem -Path $kitBinRoot -Recurse -Filter $ToolName -ErrorAction SilentlyContinue |
            Where-Object { $_.FullName -match "\\$Arch\\" -or $_.FullName -match "\\x86\\" } |
            Sort-Object FullName -Descending
        if ($matches) {
            return $matches[0].FullName
        }
    }
    return $null
}

function Test-WdkKernelHeadersInstalled {
    $kitInc = Join-Path ${env:ProgramFiles(x86)} "Windows Kits\10\Include"
    if (-not (Test-Path $kitInc)) { return $false }
    $kmHeaders = Get-ChildItem -Path $kitInc -Directory -ErrorAction SilentlyContinue |
        Where-Object { Test-Path (Join-Path $_.FullName "km\portcls.h") }
    return [bool]$kmHeaders
}

$DriverRoot = Split-Path -Parent $PSScriptRoot
$ProjPath   = Join-Path $DriverRoot "soundmaster_vad.vcxproj"
$OutPkg     = Join-Path $DriverRoot "pkg\$Platform"

$msbuildPath = Find-MsBuildPath
if (-not $msbuildPath) {
    throw "MSBuild.exe not found. Install Visual Studio 2022 (Desktop C++ + Spectre-mitigated libs)."
}

if (-not (Test-WdkKernelHeadersInstalled)) {
    throw "Windows Driver Kit (WDK 10/11) kernel headers (Windows Kits\10\Include\*\km\portcls.h) are not installed on this machine. Install WDK 10/11 matching your Windows SDK before building soundmaster_vad.sys."
}

Write-Host "[1/4] Building soundmaster_vad.sys ($Platform Release) via $msbuildPath..." -ForegroundColor Cyan
& $msbuildPath $ProjPath /t:Rebuild /p:Configuration=Release /p:Platform=$Platform /m
if ($LASTEXITCODE -ne 0) {
    throw "MSBuild failed with exit code $LASTEXITCODE"
}

New-Item -ItemType Directory -Force -Path $OutPkg | Out-Null
$BuiltSys = Join-Path $DriverRoot "$Platform\Release\soundmaster_vad.sys"
if (-not (Test-Path $BuiltSys)) {
    throw "Expected driver binary not found at $BuiltSys"
}

Copy-Item $BuiltSys (Join-Path $OutPkg "soundmaster_vad.sys") -Force
Copy-Item (Join-Path $DriverRoot "soundmaster_vad.inf") (Join-Path $OutPkg "soundmaster_vad.inf") -Force
$BuiltPdb = Join-Path $DriverRoot "$Platform\Release\soundmaster_vad.pdb"
if (Test-Path $BuiltPdb) {
    Copy-Item $BuiltPdb (Join-Path $OutPkg "soundmaster_vad.pdb") -Force
}

$inf2catPath  = Find-KitTool -ToolName "inf2cat.exe" -Arch "x86"
$signtoolPath = Find-KitTool -ToolName "signtool.exe" -Arch "x64"
if (-not $inf2catPath -or -not $signtoolPath) {
    Write-Warning "inf2cat.exe or signtool.exe not found under Windows Kits\10\bin. Unsigned output staged at $OutPkg."
    exit 0
}

Write-Host "[2/4] Generating driver catalog (soundmaster_vad.cat)..." -ForegroundColor Cyan
$osTag = if ($Platform -eq "ARM64") { "10_ARM64" } else { "10_X64" }
& $inf2catPath /driver:$OutPkg /os:$osTag
if ($LASTEXITCODE -ne 0) {
    throw "inf2cat.exe failed with exit code $LASTEXITCODE"
}

$catPath = Join-Path $OutPkg "soundmaster_vad.cat"
$sysPkgPath = Join-Path $OutPkg "soundmaster_vad.sys"

if ($Mode -eq "Release") {
    if ([string]::IsNullOrWhiteSpace($CertThumbprint)) {
        throw "Release signing requires -CertThumbprint (SHA-1 thumbprint of your EV / Code Signing certificate)."
    }
    Write-Host "[3/4] Release signing catalog and driver ($CertThumbprint)..." -ForegroundColor Cyan
    & $signtoolPath sign /v /sha1 $CertThumbprint /fd SHA256 /tr $TimestampUrl /td SHA256 $catPath $sysPkgPath
    if ($LASTEXITCODE -ne 0) {
        throw "signtool.exe Release signing failed with exit code $LASTEXITCODE"
    }
} else {
    Write-Host "[3/4] Test signing catalog and driver with '$CertSubject'..." -ForegroundColor Cyan
    $cert = Get-ChildItem Cert:\LocalMachine\My |
        Where-Object { $_.Subject -eq "CN=$CertSubject" } |
        Select-Object -First 1
    if (-not $cert) {
        Write-Host "Creating self-signed test certificate CN=$CertSubject..." -ForegroundColor Yellow
        $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject "CN=$CertSubject" -CertStoreLocation "Cert:\LocalMachine\My"
        $cerFile = Join-Path $OutPkg "SoundMasterTest.cer"
        Export-Certificate -Cert $cert -FilePath $cerFile | Out-Null
        Import-Certificate -FilePath $cerFile -CertStoreLocation "Cert:\LocalMachine\Root" | Out-Null
        Import-Certificate -FilePath $cerFile -CertStoreLocation "Cert:\LocalMachine\TrustedPublisher" | Out-Null
    }
    & $signtoolPath sign /v /fd SHA256 /s My /n $CertSubject $catPath $sysPkgPath
    if ($LASTEXITCODE -ne 0) {
        throw "signtool.exe TestSign failed with exit code $LASTEXITCODE"
    }
}

if ($CreateAttestationCab) {
    Write-Host "[4/4] Creating Microsoft Attestation submission CAB..." -ForegroundColor Cyan
    $attScript = Join-Path $PSScriptRoot "package_attestation.ps1"
    & $attScript -Platform $Platform -CertThumbprint $CertThumbprint -TimestampUrl $TimestampUrl
} else {
    Write-Host "[4/4] Skipping Attestation CAB (pass -CreateAttestationCab to generate it)." -ForegroundColor DarkGray
}

Write-Host "Done! Driver package ready at: $OutPkg" -ForegroundColor Green
