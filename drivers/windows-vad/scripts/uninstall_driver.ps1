<#
.SYNOPSIS
    Cleanly removes the bundled Virtual Audio Driver (`ROOT\VirtualAudioDriver` /
    `ROOT\SoundMasterVAD`) and deletes its driver package(s) from the Windows Driver Store.
#>
[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)
if (-not $isAdmin) {
    throw "Driver uninstallation requires an Administrator PowerShell prompt."
}

foreach ($hwid in @("ROOT\VirtualAudioDriver*", "ROOT\SoundMasterVAD*")) {
    $devs = Get-PnpDevice -InstanceId $hwid -ErrorAction SilentlyContinue
    if ($devs) {
        foreach ($d in $devs) {
            Write-Host "Removing device $($d.InstanceId)..." -ForegroundColor Cyan
            & pnputil.exe /remove-device $d.InstanceId
        }
    }
}

$drivers = & pnputil.exe /enum-drivers | Out-String
$matches = [regex]::Matches($drivers, '(oem\d+\.inf)\s+Original Name:\s+(virtualaudiodriver\.inf|soundmaster_vad\.inf)', [System.Text.RegularExpressions.RegexOptions]::IgnoreCase)
if ($matches.Count -gt 0) {
    foreach ($m in $matches) {
        $oemInf = $m.Groups[1].Value
        $origName = $m.Groups[2].Value
        Write-Host "Deleting driver store package $oemInf ($origName)..." -ForegroundColor Cyan
        & pnputil.exe /delete-driver $oemInf /uninstall /force
    }
} else {
    Write-Host "No VirtualAudioDriver.inf or soundmaster_vad.inf package found in Driver Store." -ForegroundColor Yellow
}

Write-Host "Uninstall complete." -ForegroundColor Green
