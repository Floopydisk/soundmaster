<#
.SYNOPSIS
    Generates a multi-resolution Windows .ico file (16, 32, 48, 64, 128, 256 px)
    from crates\assets\icon.png using built-in .NET System.Drawing (no external tools required).
#>
[CmdletBinding()]
param(
    [string]$SourcePng = "",
    [string]$OutputIco = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($SourcePng)) {
    $SourcePng = Join-Path $RepoRoot "crates\assets\icon.png"
}
if ([string]::IsNullOrWhiteSpace($OutputIco)) {
    $OutputIco = Join-Path $RepoRoot "crates\assets\icon.ico"
}

if (-not (Test-Path $SourcePng)) {
    throw "Source PNG not found: $SourcePng"
}

Add-Type -AssemblyName System.Drawing

$sizes = @(16, 32, 48, 64, 128, 256)
$pngBlobs = [System.Collections.Generic.List[byte[]]]::new()

$srcImg = [System.Drawing.Image]::FromFile((Resolve-Path $SourcePng).Path)
try {
    foreach ($sz in $sizes) {
        $bmp = New-Object System.Drawing.Bitmap($sz, $sz, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
        try {
            $g = [System.Drawing.Graphics]::FromImage($bmp)
            try {
                $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
                $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::HighQuality
                $g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
                $g.CompositingQuality = [System.Drawing.Drawing2D.CompositingQuality]::HighQuality
                $g.Clear([System.Drawing.Color]::Transparent)
                $g.DrawImage($srcImg, 0, 0, $sz, $sz)
            } finally {
                $g.Dispose()
            }

            $ms = New-Object System.IO.MemoryStream
            try {
                $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
                $pngBlobs.Add($ms.ToArray())
            } finally {
                $ms.Dispose()
            }
        } finally {
            $bmp.Dispose()
        }
    }
} finally {
    $srcImg.Dispose()
}

$outDir = Split-Path -Parent $OutputIco
if (-not [string]::IsNullOrWhiteSpace($outDir)) {
    New-Item -ItemType Directory -Force -Path $outDir | Out-Null
}

$fs = [System.IO.File]::Open($OutputIco, [System.IO.FileMode]::Create, [System.IO.FileAccess]::Write)
$bw = New-Object System.IO.BinaryWriter($fs)
try {
    # ICONDIR header (6 bytes)
    $bw.Write([UInt16]0)             # Reserved
    $bw.Write([UInt16]1)             # Type = 1 (ICO)
    $bw.Write([UInt16]$sizes.Count)  # Image count

    $offset = [UInt32](6 + 16 * $sizes.Count)
    for ($i = 0; $i -lt $sizes.Count; $i++) {
        $sz = $sizes[$i]
        $dimByte = if ($sz -ge 256) { [byte]0 } else { [byte]$sz }
        $blob = $pngBlobs[$i]

        # ICONDIRENTRY (16 bytes)
        $bw.Write($dimByte)              # Width
        $bw.Write($dimByte)              # Height
        $bw.Write([byte]0)               # Color palette count
        $bw.Write([byte]0)               # Reserved
        $bw.Write([UInt16]1)             # Color planes
        $bw.Write([UInt16]32)            # Bits per pixel
        $bw.Write([UInt32]$blob.Length)  # Size of PNG data
        $bw.Write($offset)               # Offset to PNG data
        $offset += [UInt32]$blob.Length
    }

    foreach ($blob in $pngBlobs) {
        $bw.Write($blob)
    }
} finally {
    $bw.Dispose()
    $fs.Dispose()
}

Write-Host "Generated multi-resolution icon: $OutputIco ($($sizes -join ', ') px)" -ForegroundColor Green
