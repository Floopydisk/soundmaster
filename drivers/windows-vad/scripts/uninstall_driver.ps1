<#
.SYNOPSIS
    Cleanly removes the SoundMaster Virtual Audio Device (`ROOT\SoundMasterVAD`)
    and deletes its driver package from the Windows Driver Store.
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

$dev = Get-PnpDevice -InstanceId "ROOT\SoundMasterVAD*" -ErrorAction SilentlyContinue
if ($dev) {
    foreach ($d in $dev) {
        Write-Host "Removing device $($d.InstanceId)..." -ForegroundColor Cyan
        & pnputil.exe /remove-device $d.InstanceId
    }
}

$drivers = & pnputil.exe /enum-drivers | Out-String
if ($drivers -match '(oem\d+\.inf)\s+Original Name:\s+soundmaster_vad\.inf') {
    $oemInf = $Matches[1]
    Write-Host "Deleting driver store package $oemInf..." -ForegroundColor Cyan
    & pnputil.exe /delete-driver $oemInf /uninstall /force
} else {
    Write-Host "No soundmaster_vad.inf package found in Driver Store." -ForegroundColor Yellow
}

Write-Host "Uninstall complete." -ForegroundColor Green
