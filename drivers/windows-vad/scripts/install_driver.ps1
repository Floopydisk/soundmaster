<#
.SYNOPSIS
    Installs the signed Virtual Audio Driver package on Windows 10/11
    (defaults to the pre-signed kernel driver in `drivers\mit-signed-vad`,
    with optional support for a locally built `soundmaster_vad` package).

.DESCRIPTION
    Run from an elevated (Administrator) PowerShell prompt.
    Stages the INF/SYS/CAT package into the Windows Driver Store via `pnputil`
    and creates the root-enumerated virtual audio device node (`ROOT\VirtualAudioDriver`
    or `ROOT\SoundMasterVAD`) using native Windows SetupAPI (no WDK/devcon required).
#>
[CmdletBinding()]
param(
    [string]$PackageDir = "",

    [ValidateSet("Auto", "MitSigned", "FirstParty")]
    [string]$Flavor = "Auto"
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$DriverRoot = Split-Path -Parent $PSScriptRoot
$DriversBase = Split-Path -Parent $DriverRoot

function Resolve-DriverPackage {
    param([string]$ExplicitDir, [string]$RequestedFlavor)

    if (-not [string]::IsNullOrWhiteSpace($ExplicitDir)) {
        $mitInf = Join-Path $ExplicitDir "VirtualAudioDriver.inf"
        $mitSys = Join-Path $ExplicitDir "VirtualAudioDriver.sys"
        if ((Test-Path $mitInf) -and (Test-Path $mitSys)) {
            return @{
                Dir        = (Resolve-Path $ExplicitDir).Path
                InfPath    = (Resolve-Path $mitInf).Path
                HardwareId = "ROOT\VirtualAudioDriver"
                Label      = "Virtual Audio Driver by MTT (MIT Signed Kernel VAD)"
            }
        }
        $smInf = Join-Path $ExplicitDir "soundmaster_vad.inf"
        $smSys = Join-Path $ExplicitDir "soundmaster_vad.sys"
        if ((Test-Path $smInf) -and (Test-Path $smSys)) {
            return @{
                Dir        = (Resolve-Path $ExplicitDir).Path
                InfPath    = (Resolve-Path $smInf).Path
                HardwareId = "ROOT\SoundMasterVAD"
                Label      = "SoundMaster Virtual Audio Device"
            }
        }
        return $null
    }

    $mitDir = Join-Path $DriversBase "mit-signed-vad"
    $arch = if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") { "ARM64" } else { "x64" }
    $smDir = Join-Path $DriverRoot "pkg\$arch"

    if ($RequestedFlavor -eq "MitSigned" -or $RequestedFlavor -eq "Auto") {
        $mitInf = Join-Path $mitDir "VirtualAudioDriver.inf"
        $mitSys = Join-Path $mitDir "VirtualAudioDriver.sys"
        if ((Test-Path $mitInf) -and (Test-Path $mitSys)) {
            return @{
                Dir        = (Resolve-Path $mitDir).Path
                InfPath    = (Resolve-Path $mitInf).Path
                HardwareId = "ROOT\VirtualAudioDriver"
                Label      = "Virtual Audio Driver by MTT (MIT Signed Kernel VAD)"
            }
        }
    }

    if ($RequestedFlavor -eq "FirstParty" -or $RequestedFlavor -eq "Auto") {
        $smInf = Join-Path $smDir "soundmaster_vad.inf"
        $smSys = Join-Path $smDir "soundmaster_vad.sys"
        if ((Test-Path $smInf) -and (Test-Path $smSys)) {
            return @{
                Dir        = (Resolve-Path $smDir).Path
                InfPath    = (Resolve-Path $smInf).Path
                HardwareId = "ROOT\SoundMasterVAD"
                Label      = "SoundMaster Virtual Audio Device"
            }
        }
    }

    return $null
}

function Install-RootEnumeratedDevice {
    param(
        [Parameter(Mandatory = $true)][string]$InfPath,
        [Parameter(Mandatory = $true)][string]$HardwareId
    )

    $devcon = Get-Command devcon -ErrorAction SilentlyContinue
    if ($devcon) {
        Write-Host "Creating $HardwareId device node via devcon..." -ForegroundColor Cyan
        & $devcon.Source install $InfPath $HardwareId
        if ($LASTEXITCODE -eq 0) {
            return
        }
        Write-Warning "devcon exited with code $LASTEXITCODE; falling back to native SetupAPI."
    }

    if (-not ("SoundMaster.NativeDeviceInstaller" -as [type])) {
        Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
using System.Text;

namespace SoundMaster {
    public static class NativeDeviceInstaller {
        private const uint DICD_GENERATE_ID = 0x00000001;
        private const uint SPDRP_HARDWAREID = 0x00000001;
        private const uint DIF_REGISTERDEVICE = 0x00000019;
        private const uint INSTALLFLAG_FORCE = 0x00000001;
        private static readonly IntPtr INVALID_HANDLE_VALUE = new IntPtr(-1);

        [StructLayout(LayoutKind.Sequential)]
        private struct SP_DEVINFO_DATA {
            public uint cbSize;
            public Guid ClassGuid;
            public uint DevInst;
            public IntPtr Reserved;
        }

        [DllImport("setupapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern bool SetupDiGetINFClassW(
            string infName,
            out Guid classGuid,
            StringBuilder className,
            uint classNameSize,
            out uint requiredSize);

        [DllImport("setupapi.dll", SetLastError = true)]
        private static extern IntPtr SetupDiCreateDeviceInfoList(ref Guid classGuid, IntPtr hwndParent);

        [DllImport("setupapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern bool SetupDiCreateDeviceInfoW(
            IntPtr deviceInfoSet,
            string deviceName,
            ref Guid classGuid,
            string deviceDescription,
            IntPtr hwndParent,
            uint creationFlags,
            ref SP_DEVINFO_DATA deviceInfoData);

        [DllImport("setupapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern bool SetupDiSetDeviceRegistryPropertyW(
            IntPtr deviceInfoSet,
            ref SP_DEVINFO_DATA deviceInfoData,
            uint property,
            byte[] propertyBuffer,
            uint propertyBufferSize);

        [DllImport("setupapi.dll", SetLastError = true)]
        private static extern bool SetupDiCallClassInstaller(
            uint installFunction,
            IntPtr deviceInfoSet,
            ref SP_DEVINFO_DATA deviceInfoData);

        [DllImport("setupapi.dll", SetLastError = true)]
        private static extern bool SetupDiDestroyDeviceInfoList(IntPtr deviceInfoSet);

        [DllImport("newdev.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern bool UpdateDriverForPlugAndPlayDevicesW(
            IntPtr hwndParent,
            string hardwareId,
            string fullInfPath,
            uint installFlags,
            out bool rebootRequired);

        public static bool InstallRootDevice(string infPath, string hardwareId, out bool rebootRequired, out int lastError) {
            rebootRequired = false;
            lastError = 0;

            Guid classGuid;
            var className = new StringBuilder(256);
            uint required;
            if (!SetupDiGetINFClassW(infPath, out classGuid, className, (uint)className.Capacity, out required)) {
                lastError = Marshal.GetLastWin32Error();
                return false;
            }

            IntPtr devInfoSet = SetupDiCreateDeviceInfoList(ref classGuid, IntPtr.Zero);
            if (devInfoSet == INVALID_HANDLE_VALUE) {
                lastError = Marshal.GetLastWin32Error();
                return false;
            }

            try {
                var devInfoData = new SP_DEVINFO_DATA();
                devInfoData.cbSize = (uint)Marshal.SizeOf(typeof(SP_DEVINFO_DATA));

                if (!SetupDiCreateDeviceInfoW(
                    devInfoSet,
                    className.ToString(),
                    ref classGuid,
                    null,
                    IntPtr.Zero,
                    DICD_GENERATE_ID,
                    ref devInfoData)) {
                    lastError = Marshal.GetLastWin32Error();
                    return false;
                }

                // Multi-SZ UTF-16 string terminated with double NUL.
                byte[] hwidBytes = Encoding.Unicode.GetBytes(hardwareId + "\0\0");
                if (!SetupDiSetDeviceRegistryPropertyW(
                    devInfoSet,
                    ref devInfoData,
                    SPDRP_HARDWAREID,
                    hwidBytes,
                    (uint)hwidBytes.Length)) {
                    lastError = Marshal.GetLastWin32Error();
                    return false;
                }

                if (!SetupDiCallClassInstaller(DIF_REGISTERDEVICE, devInfoSet, ref devInfoData)) {
                    lastError = Marshal.GetLastWin32Error();
                    return false;
                }
            } finally {
                SetupDiDestroyDeviceInfoList(devInfoSet);
            }

            if (!UpdateDriverForPlugAndPlayDevicesW(IntPtr.Zero, hardwareId, infPath, INSTALLFLAG_FORCE, out rebootRequired)) {
                lastError = Marshal.GetLastWin32Error();
                return false;
            }

            return true;
        }
    }
}
"@
    }

    Write-Host "Creating $HardwareId device node via Windows SetupAPI..." -ForegroundColor Cyan
    $reboot = $false
    $win32Err = 0
    $ok = [SoundMaster.NativeDeviceInstaller]::InstallRootDevice($InfPath, $HardwareId, [ref]$reboot, [ref]$win32Err)
    if (-not $ok) {
        throw "SetupAPI failed to register/install '$HardwareId' from '$InfPath' (Win32 error $win32Err)."
    }
    if ($reboot) {
        Write-Warning "Windows reported that a reboot is required to complete driver activation."
    }
}

Write-Host "Checking existing virtual audio endpoints..." -ForegroundColor Cyan
$existingEndpoints = Get-PnpDevice -Class AudioEndpoint -Status OK -ErrorAction SilentlyContinue |
    Where-Object { $_.FriendlyName -match 'SoundMaster Virtual|Virtual Audio Driver by MTT|CABLE Input|Virtual Audio Cable' }
if ($existingEndpoints) {
    Write-Host "Active compatible virtual audio endpoint(s) already detected:" -ForegroundColor Green
    $existingEndpoints | ForEach-Object { Write-Host "  - $($_.FriendlyName)" }
}

$pkg = Resolve-DriverPackage -ExplicitDir $PackageDir -RequestedFlavor $Flavor
if ($null -eq $pkg) {
    Write-Warning "No virtual audio driver package found (checked drivers\mit-signed-vad and drivers\windows-vad\pkg)."
    exit 1
}

$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)
if (-not $isAdmin) {
    throw "Driver installation requires an Administrator PowerShell prompt."
}

Write-Host "Selected driver: $($pkg.Label)" -ForegroundColor Cyan
Write-Host "INF: $($pkg.InfPath)" -ForegroundColor DarkGray

Write-Host "Staging driver into Windows Driver Store via pnputil..." -ForegroundColor Cyan
& pnputil.exe /add-driver $pkg.InfPath /install
if ($LASTEXITCODE -ne 0 -and $LASTEXITCODE -ne 259) {
    throw "pnputil failed with exit code $LASTEXITCODE."
}

$existingNode = Get-PnpDevice -InstanceId "$($pkg.HardwareId)*" -ErrorAction SilentlyContinue
if ($existingNode) {
    Write-Host "Device node $($pkg.HardwareId) is already present; driver updated cleanly." -ForegroundColor Green
} else {
    Install-RootEnumeratedDevice -InfPath $pkg.InfPath -HardwareId $pkg.HardwareId
}

Write-Host "Virtual Audio Driver installation complete." -ForegroundColor Green
