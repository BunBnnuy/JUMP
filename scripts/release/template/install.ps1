#requires -Version 5.1
<#
.SYNOPSIS
    Per-user installer for JUMP v0.0.1 (Windows x64).

.DESCRIPTION
    Installs the bundled jump.exe into a new version-specific folder under
    %LOCALAPPDATA%\JUMP\0.0.1. No administrator rights, network access, Rust
    toolchain, or .env file are required.

    The installer never overwrites an existing folder, never stops processes,
    and never modifies other JUMP versions or shared files such as
    %LOCALAPPDATA%\JUMP\apps-cache.json. All new files are prepared in a
    private staging folder and moved into place only after validation passes.
#>
[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$script:BaseDir = $null
$script:InstalledTarget = $null
$script:StagingDir = $null
$script:CreatedBase = $false
$script:Installed = $false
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

function Test-IsStrictChild {
    param(
        [Parameter(Mandatory = $true)][string]$Child,
        [Parameter(Mandatory = $true)][string]$Parent
    )
    $childFull = Get-NormalizedPath $Child
    $parentFull = Get-NormalizedPath $Parent
    $prefix = $parentFull
    if (-not $prefix.EndsWith('\')) { $prefix += '\' }
    return ($childFull.Length -gt $prefix.Length -and $childFull.StartsWith($prefix, [System.StringComparison]::OrdinalIgnoreCase))
}

function Test-IsReparsePoint {
    param([Parameter(Mandatory = $true)][string]$Path)
    try {
        $attributes = [System.IO.File]::GetAttributes($Path)
        return (($attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0)
    }
    catch {
        return $false
    }
}

function Get-Sha256Lower {
    param([Parameter(Mandatory = $true)][string]$Path)
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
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

function Get-ExpectedPayloadHash {
    param([Parameter(Mandatory = $true)][string]$SumsPath)
    $found = $null
    foreach ($rawLine in [System.IO.File]::ReadAllLines($SumsPath)) {
        $line = $rawLine.Trim()
        if ($line.Length -eq 0) { continue }
        if ($line -match '^([0-9A-Fa-f]{64})[ \t]+\*?(.+)$') {
            $hash = $Matches[1].ToLowerInvariant()
            $relative = $Matches[2].Trim().Replace('\', '/')
            if ($relative -ieq 'payload/jump.exe') {
                if ($null -ne $found -and $found -ne $hash) {
                    throw 'SHA256SUMS.txt contains conflicting checksums for payload/jump.exe.'
                }
                $found = $hash
            }
        }
    }
    if ($null -eq $found) {
        throw 'SHA256SUMS.txt has no valid checksum entry for payload/jump.exe.'
    }
    return $found
}

try {
    if ($env:OS -ne 'Windows_NT') {
        throw 'This package can only be installed on Windows.'
    }
    if (-not [Environment]::Is64BitOperatingSystem) {
        throw 'This package requires 64-bit Windows.'
    }
    $architecture = $env:PROCESSOR_ARCHITEW6432
    if ([string]::IsNullOrWhiteSpace($architecture)) {
        $architecture = $env:PROCESSOR_ARCHITECTURE
    }
    if ($architecture -ne 'AMD64') {
        throw ("This package requires Windows on x64 (AMD64); detected architecture '{0}'." -f $architecture)
    }

    $sourceRoot = Get-NormalizedPath $PSScriptRoot
    $versionFile = Join-Path $sourceRoot 'VERSION'
    $payloadFile = Join-Path (Join-Path $sourceRoot 'payload') 'jump.exe'
    $readmeFile = Join-Path $sourceRoot 'README.md'
    $uninstallPs1 = Join-Path $sourceRoot 'uninstall.ps1'
    $uninstallCmd = Join-Path $sourceRoot 'uninstall.cmd'
    $sumsFile = Join-Path $sourceRoot 'SHA256SUMS.txt'
    $installCmd = Join-Path $sourceRoot 'install.cmd'
    $installPs1 = Join-Path $sourceRoot 'install.ps1'

    foreach ($required in @($versionFile, $payloadFile, $readmeFile, $uninstallPs1, $uninstallCmd, $sumsFile, $installCmd, $installPs1)) {
        if (-not (Test-Path -LiteralPath $required -PathType Leaf)) {
            throw ("The package is incomplete; required file is missing: {0}. Extract the entire ZIP again." -f $required)
        }
    }

    $version = ([System.IO.File]::ReadAllText($versionFile)).Trim()
    if ($version -notmatch '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$') {
        throw ("VERSION contains an invalid release number: '{0}'." -f $version)
    }

    try {
        Assert-X64PortableExecutable -Path $payloadFile
    }
    catch {
        throw ("The bundled payload\jump.exe is not usable: {0}." -f $_.Exception.Message)
    }

    $expectedPayloadHash = Get-ExpectedPayloadHash -SumsPath $sumsFile
    $actualPayloadHash = Get-Sha256Lower -Path $payloadFile
    if ($actualPayloadHash -ne $expectedPayloadHash) {
        throw ("Payload checksum mismatch for payload\jump.exe. Expected {0}, got {1}. The package is corrupted or modified; nothing was installed." -f $expectedPayloadHash, $actualPayloadHash)
    }

    $localAppDataRaw = [Environment]::GetEnvironmentVariable('LOCALAPPDATA', 'Process')
    if ([string]::IsNullOrWhiteSpace($localAppDataRaw)) {
        throw 'LOCALAPPDATA is not defined for this user session; cannot choose the per-user install location.'
    }
    if (-not [System.IO.Path]::IsPathRooted($localAppDataRaw)) {
        throw ("LOCALAPPDATA is not an absolute path: '{0}'." -f $localAppDataRaw)
    }
    $localAppData = Get-NormalizedPath $localAppDataRaw
    $base = Join-Path $localAppData 'JUMP'
    $target = Join-Path $base $version

    if (-not (Test-IsStrictChild -Child $base -Parent $localAppData)) {
        throw ("Refusing unsafe install base path: '{0}'." -f $base)
    }
    if (-not (Test-IsStrictChild -Child $target -Parent $base)) {
        throw ("Refusing unsafe version folder path: '{0}'." -f $target)
    }

    $baseItem = Get-Item -LiteralPath $base -Force -ErrorAction SilentlyContinue
    if ($null -ne $baseItem) {
        if (-not $baseItem.PSIsContainer) {
            throw ("Cannot create the JUMP folder because a file already exists at: {0}. Nothing was changed." -f $base)
        }
        if (Test-IsReparsePoint -Path $base) {
            throw ("Refusing to install through a reparse point (junction or symbolic link): {0}. Nothing was changed." -f $base)
        }
    }

    $targetItem = Get-Item -LiteralPath $target -Force -ErrorAction SilentlyContinue
    if ($null -ne $targetItem) {
        throw ("JUMP {0} is already installed, or a folder already exists at: {1}. Nothing was overwritten. Close any clients using it and run uninstall.cmd from the installed folder before reinstalling." -f $version, $target)
    }

    if ($null -eq $baseItem) {
        [void][System.IO.Directory]::CreateDirectory($base)
        $script:CreatedBase = $true
    }
    $script:BaseDir = $base
    $script:StagingDir = Join-Path $base ('.staging-' + [Guid]::NewGuid().ToString('N'))
    [void][System.IO.Directory]::CreateDirectory($script:StagingDir)

    $copyItems = @(
        @{ Source = $payloadFile; Name = 'jump.exe' },
        @{ Source = $readmeFile; Name = 'README.md' },
        @{ Source = $versionFile; Name = 'VERSION' },
        @{ Source = $uninstallPs1; Name = 'uninstall.ps1' }
    )

    $fileHashes = @{}
    foreach ($item in $copyItems) {
        $destination = Join-Path $script:StagingDir $item.Name
        [System.IO.File]::Copy($item.Source, $destination, $false)
        $fileHashes[$item.Name] = Get-Sha256Lower -Path $destination
    }
    if ($fileHashes['jump.exe'] -ne $expectedPayloadHash) {
        throw 'The staged jump.exe failed its checksum verification; nothing was installed.'
    }
    Assert-X64PortableExecutable -Path (Join-Path $script:StagingDir 'jump.exe')

    $manifestFiles = @()
    foreach ($name in @($fileHashes.Keys | Sort-Object)) {
        $manifestFiles += [ordered]@{
            path   = $name
            sha256 = $fileHashes[$name]
        }
    }
    $manifest = [ordered]@{
        product      = 'JUMP'
        version      = $version
        release      = 'v' + $version
        architecture = 'x64'
        installedUtc = [DateTime]::UtcNow.ToString('o')
        files        = $manifestFiles
    }
    $manifestPath = Join-Path $script:StagingDir 'install-manifest.json'
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    $manifestJson = ConvertTo-Json -InputObject $manifest -Depth 6
    [System.IO.File]::WriteAllText($manifestPath, $manifestJson + [Environment]::NewLine, $utf8NoBom)

    try {
        [System.IO.Directory]::Move($script:StagingDir, $target)
    }
    catch {
        throw ("Could not move the validated files into '{0}': {1}. Nothing was overwritten." -f $target, $_.Exception.Message)
    }
    $script:StagingDir = $null
    $script:InstalledTarget = $target
    $script:Installed = $true

    $installedExe = Join-Path $target 'jump.exe'
    $quotedExe = ConvertTo-Json -InputObject $installedExe -Compress
    $observeJson = @"
{
  "mcpServers": {
    "jump": {
      "command": $quotedExe,
      "args": ["mcp"]
    }
  }
}
"@
    $autonomousJson = @"
{
  "mcpServers": {
    "jump": {
      "command": $quotedExe,
      "args": ["mcp"],
      "env": {
        "JUMP_PROFILE": "autonomous"
      }
    }
  }
}
"@

    Write-Host ("JUMP v{0} installed successfully for the current user." -f $version) -ForegroundColor Green
    Write-Host ("Install folder: {0}" -f $target)
    Write-Host ("Executable:     {0}" -f $installedExe)
    Write-Host ("SHA-256:        {0}" -f $expectedPayloadHash)
    Write-Host ''
    Write-Host 'Default MCP configuration (observe profile; restricted to inspection/read operations):'
    Write-Host $observeJson
    Write-Host ''
    Write-Host 'Optional configuration for a TRUSTED client only (autonomous profile; full desktop control):'
    Write-Host $autonomousJson
    Write-Host ''
    Write-Host 'Use the absolute path shown above in your MCP client, pass "mcp" as the argument,'
    Write-Host 'and restart the client completely after changing its configuration.'
    Write-Host 'No .env file, API key, Rust toolchain, administrator rights, or download is required.'
    Write-Host 'To uninstall, close JUMP clients and either double-click uninstall.cmd in the extracted'
    Write-Host 'package, or run this command in PowerShell:'
    Write-Host ('  powershell -NoProfile -ExecutionPolicy Bypass -File "{0}"' -f (Join-Path $target 'uninstall.ps1'))
}
catch {
    $exitCode = 1
    Write-Host ''
    if ($script:Installed) {
        $exitCode = 0
        Write-Host ('JUMP was installed at {0}, but the final message could not be displayed completely: {1}' -f $script:InstalledTarget, $_.Exception.Message) -ForegroundColor Yellow
    }
    else {
        Write-Host 'JUMP installation failed.' -ForegroundColor Red
        Write-Host $_.Exception.Message
        Write-Host 'No existing installation or user data was modified.'
    }
}
finally {
    if (-not $script:Installed) {
        if ($null -ne $script:StagingDir -and $null -ne $script:BaseDir) {
            $stagingName = [System.IO.Path]::GetFileName($script:StagingDir)
            if ($stagingName.StartsWith('.staging-', [System.StringComparison]::Ordinal) -and
                (Test-IsStrictChild -Child $script:StagingDir -Parent $script:BaseDir) -and
                [System.IO.Directory]::Exists($script:StagingDir)) {
                try {
                    [System.IO.Directory]::Delete($script:StagingDir, $true)
                }
                catch {
                    Write-Warning ("Could not remove temporary staging folder '{0}': {1}" -f $script:StagingDir, $_.Exception.Message)
                }
            }
        }
        if ($script:CreatedBase -and $null -ne $script:BaseDir -and [System.IO.Directory]::Exists($script:BaseDir)) {
            try {
                [System.IO.Directory]::Delete($script:BaseDir, $false)
            }
            catch {
                # The folder is not empty (for example, another process wrote there); leave it untouched.
            }
        }
    }
}

exit $exitCode
