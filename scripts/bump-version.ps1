<#
.SYNOPSIS
    Bumps SoundMaster's SemVer version across Cargo.toml, Cargo.lock,
    .release-please-manifest.json, and Windows installer templates.

.PARAMETER Bump
    Either 'major', 'minor', 'patch', or an explicit SemVer string (e.g. '0.2.0' or '0.2.0-rc.1').

.PARAMETER Tag
    Optionally create a git commit and annotated tag `v<version>` after bumping.

.PARAMETER DryRun
    Preview the version change without modifying files.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true, Position = 0)]
    [string]$Bump,

    [switch]$Tag,
    [switch]$DryRun
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot
$CargoTomlPath = Join-Path $RepoRoot "Cargo.toml"
$ManifestPath  = Join-Path $RepoRoot ".release-please-manifest.json"
$IssPath       = Join-Path $RepoRoot "packaging\windows\soundmaster.iss"
$WxsPath       = Join-Path $RepoRoot "packaging\windows\soundmaster.wxs"

$cargoContent = Get-Content $CargoTomlPath -Raw
if (-not ($cargoContent -match '(?ms)(\[workspace\.package\].*?^\s*version\s*=\s*")([^"]+)(")')) {
    throw "Could not find [workspace.package] version in Cargo.toml"
}
$current = $Matches[2]

if (-not ($current -match '^(\d+)\.(\d+)\.(\d+)')) {
    throw "Current version '$current' is not valid SemVer."
}
$maj = [int]$Matches[1]
$min = [int]$Matches[2]
$pat = [int]$Matches[3]

$next = switch ($Bump.ToLowerInvariant()) {
    "major" { "$($maj + 1).0.0" }
    "minor" { "$maj.$($min + 1).0" }
    "patch" { "$maj.$min.$($pat + 1)" }
    default { $Bump.TrimStart('v') }
}

if (-not ($next -match '^(\d+)\.(\d+)\.(\d+)(-[0-9A-Za-z.-]+)?$')) {
    throw "Target version '$next' is not valid SemVer (expected X.Y.Z or X.Y.Z-prerelease)."
}
$msiVersion = "$($Matches[1]).$($Matches[2]).$($Matches[3]).0"

Write-Host "Version bump: $current -> $next (MSI: $msiVersion)" -ForegroundColor Cyan
if ($DryRun) {
    Write-Host "[DryRun] No files modified." -ForegroundColor Yellow
    exit 0
}

# 1. Cargo.toml
$newCargo = [regex]::Replace(
    $cargoContent,
    '(?ms)(\[workspace\.package\].*?^\s*version\s*=\s*")([^"]+)(")',
    { param($m) $m.Groups[1].Value + $next + $m.Groups[3].Value },
    1
)
Set-Content -Path $CargoTomlPath -Value $newCargo -NoNewline

# 2. .release-please-manifest.json
if (Test-Path $ManifestPath) {
    $manifest = Get-Content $ManifestPath -Raw
    $manifest = [regex]::Replace($manifest, '"\."\s*:\s*"[^"]+"', "`".`": `"$next`"")
    Set-Content -Path $ManifestPath -Value $manifest -NoNewline
}

# 3. Inno Setup template
if (Test-Path $IssPath) {
    $iss = Get-Content $IssPath -Raw
    $iss = [regex]::Replace($iss, '(#define\s+MyAppVersion\s+")[^"]+(")', "`${1}$next`${2}")
    Set-Content -Path $IssPath -Value $iss -NoNewline
}

# 4. WiX v4 MSI template
if (Test-Path $WxsPath) {
    $wxs = Get-Content $WxsPath -Raw
    $wxs = [regex]::Replace($wxs, '(<\?define\s+ProductVersion\s*=\s*")[^"]+("\?>)', "`${1}$msiVersion`${2}")
    Set-Content -Path $WxsPath -Value $wxs -NoNewline
}

# 5. Refresh Cargo.lock workspace package versions
Push-Location $RepoRoot
try {
    & cargo update --workspace
    if ($LASTEXITCODE -ne 0) {
        throw "cargo update --workspace failed with exit code $LASTEXITCODE"
    }
    if ($Tag) {
        & git add Cargo.toml Cargo.lock .release-please-manifest.json packaging/windows/soundmaster.iss packaging/windows/soundmaster.wxs
        & git commit -m "chore(release): v$next"
        & git tag -a "v$next" -m "Release v$next"
        Write-Host "Created commit and tag v$next. Push with: git push origin main --follow-tags" -ForegroundColor Green
    } else {
        Write-Host "Updated files to v$next. Review with 'git diff' and commit when ready." -ForegroundColor Green
    }
} finally {
    Pop-Location
}
