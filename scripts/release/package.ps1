#requires -Version 5.1
<#
.SYNOPSIS
    Builds the JUMP v0.0.2 Windows x64 portable ZIP from a prebuilt jump.exe and
    the checked-in template.

.DESCRIPTION
    The template under scripts/release/template is binary-free. This script
    copies the template, injects the supplied Windows x64 executable as
    payload/jump.exe, validates its PE architecture, writes SHA256SUMS.txt, and
    creates a ZIP whose top-level folder is JUMP-v0.0.2-windows-x64.

    No network access is used and no binary is committed or installed into the
    real LocalAppData directory. Output files are written only under the
    caller-supplied OutputDirectory.

.PARAMETER BinaryPath
    Path to the prebuilt Windows x64 jump.exe to package.

.PARAMETER OutputDirectory
    Directory in which to write JUMP-v0.0.2-windows-x64.zip and its .sha256
    sidecar. The directory is created if needed.

.PARAMETER Force
    Replace an existing ZIP and sidecar in OutputDirectory.

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\release\package.ps1 -BinaryPath .\target\release\jump.exe -OutputDirectory "$env:TEMP\jump-release"
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$BinaryPath,
    [Parameter(Mandatory = $true)][string]$OutputDirectory,
    [switch]$Force
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression.FileSystem

$workRoot = $null
$exitCode = 0

function Get-NormalizedPath {
    param([Parameter(Mandatory = $true)][string]$Path)
    $full = [System.IO.Path]::GetFullPath($Path)
    $root = [System.IO.Path]::GetPathRoot($full)
    if ($full.Length -gt $root.Length) {
        $full = $full.TrimEnd([System.IO.Path]::DirectorySeparatorChar, [System.IO.Path]::AltDirectorySeparatorChar)
    }
    return $full
}

function Assert-X64PortableExecutable {
    param([Parameter(Mandatory = $true)][string]$Path)
    $stream = $null
    $reader = $null
    try {
        $stream = [System.IO.File]::Open($Path, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::Read)
        if ($stream.Length -lt 64) {
            throw 'not a valid Windows executable (file is too small)'
        }
        $reader = New-Object System.IO.BinaryReader($stream)
        $mz = $reader.ReadUInt16()
        if ($mz -ne 0x5A4D) {
            throw 'not a Windows PE executable (missing MZ header)'
        }
        $stream.Position = 0x3C
        $peOffset = $reader.ReadInt32()
        if ($peOffset -lt 64 -or $peOffset -gt ($stream.Length - 24)) {
            throw 'not a valid Windows PE executable (invalid PE header offset)'
        }
        $stream.Position = $peOffset
        $signature = $reader.ReadUInt32()
        if ($signature -ne 0x00004550) {
            throw 'not a valid Windows PE executable (missing PE signature)'
        }
        $machine = $reader.ReadUInt16()
        if ($machine -ne 0x8664) {
            throw ('not a Windows x64 (AMD64) executable (machine=0x{0:X4})' -f $machine)
        }
    }
    finally {
        if ($null -ne $reader) { $reader.Dispose() }
        elseif ($null -ne $stream) { $stream.Dispose() }
    }
}

try {
    if ($env:OS -ne 'Windows_NT') {
        throw 'Packaging must run on Windows.'
    }

    $scriptDir = Get-NormalizedPath $PSScriptRoot
    $templateDir = Join-Path $scriptDir 'template'
    if (-not (Test-Path -LiteralPath $templateDir -PathType Container)) {
        throw ("Template directory not found: {0}" -f $templateDir)
    }

    $resolvedBinary = (Resolve-Path -LiteralPath $BinaryPath -ErrorAction Stop).Path
    if (-not (Test-Path -LiteralPath $resolvedBinary -PathType Leaf)) {
        throw ("Binary not found or not a file: {0}" -f $resolvedBinary)
    }
    $resolvedBinary = Get-NormalizedPath $resolvedBinary
    try {
        Assert-X64PortableExecutable -Path $resolvedBinary
    }
    catch {
        throw ("The supplied binary is not usable for the Windows x64 package: {0}" -f $_.Exception.Message)
    }
    $binaryHash = (Get-FileHash -LiteralPath $resolvedBinary -Algorithm SHA256).Hash.ToLowerInvariant()
    $binarySize = (Get-Item -LiteralPath $resolvedBinary).Length

    $templateFiles = @('README.md', 'VERSION', 'install.cmd', 'install.ps1', 'uninstall.cmd', 'uninstall.ps1')
    foreach ($name in $templateFiles) {
        $path = Join-Path $templateDir $name
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            throw ("Required template file is missing: {0}" -f $path)
        }
    }

    $version = ([System.IO.File]::ReadAllText((Join-Path $templateDir 'VERSION'))).Trim()
    if ($version -notmatch '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$') {
        throw ("Template VERSION contains an invalid release number: '{0}'." -f $version)
    }

    $readmeText = [System.IO.File]::ReadAllText((Join-Path $templateDir 'README.md'))
    if ($readmeText.IndexOf((('JUMP v{0}' -f $version)), [System.StringComparison]::Ordinal) -lt 0 -or
        $readmeText.IndexOf(('JUMP\{0}\jump.exe' -f $version), [System.StringComparison]::Ordinal) -lt 0) {
        throw ("Template README.md does not consistently reference release {0}. Update the template before packaging." -f $version)
    }

    $outputFull = Get-NormalizedPath $OutputDirectory
    $existingOutput = Get-Item -LiteralPath $outputFull -Force -ErrorAction SilentlyContinue
    if ($null -ne $existingOutput -and -not $existingOutput.PSIsContainer) {
        throw ("OutputDirectory exists and is not a directory: {0}" -f $outputFull)
    }

    $packageName = "JUMP-v$version-windows-x64"
    $zipName = "$packageName.zip"
    $zipPath = Join-Path $outputFull $zipName
    $shaPath = "$zipPath.sha256"

    $existingZip = Get-Item -LiteralPath $zipPath -Force -ErrorAction SilentlyContinue
    $existingSidecar = Get-Item -LiteralPath $shaPath -Force -ErrorAction SilentlyContinue
    if (-not $Force) {
        if ($null -ne $existingZip) {
            throw ("Output ZIP already exists: {0}. Use -Force to replace it." -f $zipPath)
        }
        if ($null -ne $existingSidecar) {
            throw ("Output checksum file already exists: {0}. Use -Force to replace it." -f $shaPath)
        }
    }
    if (($null -ne $existingZip -and $existingZip.PSIsContainer) -or ($null -ne $existingSidecar -and $existingSidecar.PSIsContainer)) {
        throw ("An output path is a directory and cannot be replaced by a file: {0}" -f $outputFull)
    }

    $workRoot = Join-Path ([System.IO.Path]::GetTempPath()) ('jump-package-' + [Guid]::NewGuid().ToString('N'))
    $packageDir = Join-Path $workRoot $packageName
    [void][System.IO.Directory]::CreateDirectory($packageDir)

    foreach ($name in $templateFiles) {
        [System.IO.File]::Copy((Join-Path $templateDir $name), (Join-Path $packageDir $name), $false)
    }

    $payloadDir = Join-Path $packageDir 'payload'
    [void][System.IO.Directory]::CreateDirectory($payloadDir)
    $packagedExe = Join-Path $payloadDir 'jump.exe'
    [System.IO.File]::Copy($resolvedBinary, $packagedExe, $false)

    $packagedHash = (Get-FileHash -LiteralPath $packagedExe -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($packagedHash -ne $binaryHash) {
        throw 'Copied payload checksum does not match the supplied binary.'
    }

    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    $sumLines = New-Object System.Collections.ArrayList
    $filesForSums = @(Get-ChildItem -LiteralPath $packageDir -Recurse -File | Sort-Object FullName)
    foreach ($file in $filesForSums) {
        $relative = $file.FullName.Substring($packageDir.Length + 1).Replace('\', '/')
        $hash = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
        [void]$sumLines.Add(("{0} *{1}" -f $hash, $relative))
    }
    $sumsPath = Join-Path $packageDir 'SHA256SUMS.txt'
    [System.IO.File]::WriteAllText($sumsPath, (($sumLines -join "`n") + "`n"), $utf8NoBom)

    $tempZip = Join-Path $workRoot 'package.zip'
    [System.IO.Compression.ZipFile]::CreateFromDirectory($packageDir, $tempZip, [System.IO.Compression.CompressionLevel]::Optimal, $true)

    $zipHash = (Get-FileHash -LiteralPath $tempZip -Algorithm SHA256).Hash.ToLowerInvariant()
    $zipSize = (Get-Item -LiteralPath $tempZip).Length

    [void][System.IO.Directory]::CreateDirectory($outputFull)
    $tempSidecar = Join-Path $workRoot 'package.zip.sha256'
    [System.IO.File]::WriteAllText($tempSidecar, ("{0}  {1}`n" -f $zipHash, $zipName), $utf8NoBom)

    [System.IO.File]::Copy($tempZip, $zipPath, $true)
    [System.IO.File]::Copy($tempSidecar, $shaPath, $true)

    Write-Host ("Packaged:      {0}" -f $zipPath)
    Write-Host ("Checksum file: {0}" -f $shaPath)
    Write-Host ("ZIP SHA-256:   {0}" -f $zipHash)
    Write-Host ("ZIP bytes:     {0}" -f $zipSize)
    Write-Host ("jump.exe:      {0} ({1} bytes)" -f $resolvedBinary, $binarySize)
    Write-Host ("jump.exe hash: {0}" -f $binaryHash)
    Write-Host ("Top-level ZIP folder: {0}" -f $packageName)
    Write-Host ("Install folder on target: %LOCALAPPDATA%\JUMP\{0}" -f $version)
}
catch {
    $exitCode = 1
    Write-Host ''
    Write-Host 'Packaging failed.' -ForegroundColor Red
    Write-Host $_.Exception.Message
}
finally {
    if ($null -ne $workRoot -and [System.IO.Directory]::Exists($workRoot)) {
        try {
            [System.IO.Directory]::Delete($workRoot, $true)
        }
        catch {
            Write-Warning ("Could not remove temporary packaging folder '{0}': {1}" -f $workRoot, $_.Exception.Message)
        }
    }
}

exit $exitCode
