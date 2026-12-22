#requires -Version 5.1
<#
.SYNOPSIS
    Per-user uninstaller for JUMP v0.0.1 (Windows x64).

.DESCRIPTION
    Removes only the files owned by the JUMP 0.0.1 installation under
    %LOCALAPPDATA%\JUMP\0.0.1. Ownership is established by the installation
    manifest and per-file SHA-256 hashes created by install.ps1.

    The uninstaller never kills processes, never removes shared files such as
    %LOCALAPPDATA%\JUMP\apps-cache.json, never removes other version folders,
    and never recursively deletes the version folder. Unlisted or modified
    files are preserved. Running this script from either the installed folder
    or the extracted package acts on the same version-specific install folder.
#>
[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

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

function Get-ObjectProperty {
    param($Object, [Parameter(Mandatory = $true)][string]$Name)
    if ($null -eq $Object) { return $null }
    $property = $Object.PSObject.Properties[$Name]
    if ($null -eq $property) { return $null }
    return $property.Value
}

try {
    $versionFile = Join-Path (Get-NormalizedPath $PSScriptRoot) 'VERSION'
    if (-not (Test-Path -LiteralPath $versionFile -PathType Leaf)) {
        throw ("VERSION is missing next to this uninstaller ({0}). Nothing was removed." -f $versionFile)
    }
    $version = ([System.IO.File]::ReadAllText($versionFile)).Trim()
    if ($version -notmatch '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$') {
        throw ("VERSION contains an invalid release number: '{0}'. Nothing was removed." -f $version)
    }

    $localAppDataRaw = [Environment]::GetEnvironmentVariable('LOCALAPPDATA', 'Process')
    if ([string]::IsNullOrWhiteSpace($localAppDataRaw) -or -not [System.IO.Path]::IsPathRooted($localAppDataRaw)) {
        throw 'LOCALAPPDATA is missing or is not an absolute path. Nothing was removed.'
    }
    $localAppData = Get-NormalizedPath $localAppDataRaw
    $base = Join-Path $localAppData 'JUMP'
    $target = Join-Path $base $version

    if (-not (Test-IsStrictChild -Child $base -Parent $localAppData) -or
        -not (Test-IsStrictChild -Child $target -Parent $base)) {
        throw ("Refusing unsafe uninstall path: '{0}'. Nothing was removed." -f $target)
    }

    $baseItem = Get-Item -LiteralPath $base -Force -ErrorAction SilentlyContinue
    if ($null -ne $baseItem) {
        if (-not $baseItem.PSIsContainer) {
            throw ("The JUMP install base is not a directory: {0}. Nothing was removed." -f $base)
        }
        if (Test-IsReparsePoint -Path $base) {
            throw ("Refusing to uninstall through a reparse point (junction or symbolic link): {0}. Nothing was removed." -f $base)
        }
    }

    $targetItem = Get-Item -LiteralPath $target -Force -ErrorAction SilentlyContinue
    if ($null -eq $targetItem) {
        Write-Host ("JUMP v{0} is not installed at {1}. Nothing to remove." -f $version, $target)
        exit 0
    }
    if (-not $targetItem.PSIsContainer) {
        throw ("The expected version folder is not a directory: {0}. Nothing was removed." -f $target)
    }
    if (Test-IsReparsePoint -Path $target) {
        throw ("Refusing to uninstall a reparse point (junction or symbolic link): {0}. Nothing was removed." -f $target)
    }

    $manifestPath = Join-Path $target 'install-manifest.json'
    $manifestItem = Get-Item -LiteralPath $manifestPath -Force -ErrorAction SilentlyContinue
    if ($null -eq $manifestItem -or $manifestItem.PSIsContainer) {
        throw ("Cannot verify ownership of '{0}' because install-manifest.json is missing. Nothing was removed. Remove the folder manually only if you are sure it is safe." -f $target)
    }
    if (Test-IsReparsePoint -Path $manifestPath) {
        throw ("Refusing to read a reparse-point manifest at '{0}'. Nothing was removed." -f $manifestPath)
    }

    try {
        $manifest = ([System.IO.File]::ReadAllText($manifestPath)) | ConvertFrom-Json
    }
    catch {
        throw ("The installation manifest at '{0}' is not valid JSON. Nothing was removed." -f $manifestPath)
    }

    $product = [string](Get-ObjectProperty -Object $manifest -Name 'product')
    $manifestVersion = [string](Get-ObjectProperty -Object $manifest -Name 'version')
    if ($product -cne 'JUMP' -or $manifestVersion -cne $version) {
        throw ("The manifest in '{0}' does not identify a JUMP {1} installation. Nothing was removed." -f $target, $version)
    }

    $rawEntriesValue = Get-ObjectProperty -Object $manifest -Name 'files'
    if ($null -eq $rawEntriesValue) {
        throw ("The installation manifest in '{0}' has no files list. Nothing was removed." -f $target)
    }
    $rawEntries = @($rawEntriesValue)
    if ($rawEntries.Count -eq 0) {
        throw ("The installation manifest in '{0}' lists no owned files. Nothing was removed." -f $target)
    }

    $entries = New-Object System.Collections.ArrayList
    $seenPaths = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::OrdinalIgnoreCase)
    foreach ($rawEntry in $rawEntries) {
        $relative = [string](Get-ObjectProperty -Object $rawEntry -Name 'path')
        $expectedHash = [string](Get-ObjectProperty -Object $rawEntry -Name 'sha256')
        if ([string]::IsNullOrWhiteSpace($relative)) {
            throw 'The install manifest contains an empty file path. Nothing was removed.'
        }
        $relative = $relative.Trim()
        if ($relative -notmatch '^[A-Za-z0-9._ -]+(?:[\\/][A-Za-z0-9._ -]+)*$') {
            throw ("The install manifest contains an unsafe file path: '{0}'. Nothing was removed." -f $relative)
        }
        foreach ($segment in @($relative -split '[\\/]')) {
            if ($segment.Length -eq 0 -or $segment -eq '.' -or $segment -eq '..') {
                throw ("The install manifest contains an unsafe path segment: '{0}'. Nothing was removed." -f $relative)
            }
        }
        if ($relative -ieq 'install-manifest.json') {
            throw 'The install manifest must not list itself as an owned payload file. Nothing was removed.'
        }
        if (-not $seenPaths.Add($relative)) {
            throw ("The install manifest lists the same path more than once: '{0}'. Nothing was removed." -f $relative)
        }
        if ($expectedHash -notmatch '^[0-9A-Fa-f]{64}$') {
            throw ("The install manifest has an invalid SHA-256 for '{0}'. Nothing was removed." -f $relative)
        }
        $relativeWindows = $relative.Replace('/', '\')
        $fullPath = Get-NormalizedPath (Join-Path $target $relativeWindows)
        if (-not (Test-IsStrictChild -Child $fullPath -Parent $target)) {
            throw ("The install manifest path escapes the version folder: '{0}'. Nothing was removed." -f $relative)
        }
        [void]$entries.Add([pscustomobject]@{
            Relative = $relative
            FullPath = $fullPath
            Sha256   = $expectedHash.ToLowerInvariant()
        })
    }
    if (-not $seenPaths.Contains('jump.exe')) {
        throw 'The install manifest does not list jump.exe. Nothing was removed.'
    }

    $installedExe = Join-Path $target 'jump.exe'
    $runningIds = New-Object System.Collections.ArrayList
    foreach ($process in @(Get-Process -Name 'jump' -ErrorAction SilentlyContinue)) {
        try {
            $processPath = $process.Path
            if (-not [string]::IsNullOrWhiteSpace($processPath)) {
                $normalizedProcessPath = Get-NormalizedPath $processPath
                if ([string]::Equals($normalizedProcessPath, $installedExe, [System.StringComparison]::OrdinalIgnoreCase)) {
                    [void]$runningIds.Add([string]$process.Id)
                }
            }
        }
        catch {
            # Processes owned by another user may not expose Path; the file lock check below still applies.
        }
    }
    if ($runningIds.Count -gt 0) {
        throw ("JUMP is running from this installation (PID {0}). Close all MCP clients or other processes using it, then run uninstall.cmd again. No files were removed." -f ($runningIds -join ', '))
    }

    if ([System.IO.File]::Exists($installedExe)) {
        $probeStream = $null
        try {
            $probeStream = [System.IO.File]::Open($installedExe, [System.IO.FileMode]::Open, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::None)
        }
        catch {
            throw ("The installed jump.exe is in use by another process. Close all programs using it, then run uninstall.cmd again. No files were removed. ({0})" -f $_.Exception.Message)
        }
        finally {
            if ($null -ne $probeStream) { $probeStream.Dispose() }
        }
    }

    $mismatchPaths = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::OrdinalIgnoreCase)
    $mismatchOrder = New-Object System.Collections.ArrayList
    foreach ($entry in $entries) {
        if ([System.IO.Directory]::Exists($entry.FullPath)) {
            [void]$mismatchPaths.Add($entry.Relative)
            [void]$mismatchOrder.Add($entry.Relative)
            continue
        }
        if (-not [System.IO.File]::Exists($entry.FullPath)) { continue }
        if (Test-IsReparsePoint -Path $entry.FullPath) {
            throw ("Refusing to remove a reparse point listed in the manifest: '{0}'. No files were removed." -f $entry.FullPath)
        }
        $actualHash = Get-Sha256Lower -Path $entry.FullPath
        if ($actualHash -ne $entry.Sha256) {
            [void]$mismatchPaths.Add($entry.Relative)
            [void]$mismatchOrder.Add($entry.Relative)
        }
    }

    $removedCount = 0
    foreach ($entry in $entries) {
        if ($mismatchPaths.Contains($entry.Relative)) { continue }
        if (-not [System.IO.File]::Exists($entry.FullPath)) { continue }
        if (Test-IsReparsePoint -Path $entry.FullPath) {
            throw ("Refusing to remove a reparse point listed in the manifest: '{0}'." -f $entry.FullPath)
        }
        [System.IO.File]::Delete($entry.FullPath)
        $removedCount++
    }

    if ($mismatchPaths.Count -gt 0) {
        Write-Host ("JUMP v{0} uninstall is incomplete." -f $version) -ForegroundColor Yellow
        Write-Host ("Removed {0} unmodified installed file(s). These manifest-owned files were modified or replaced and were left untouched:" -f $removedCount)
        foreach ($relative in $mismatchOrder) {
            Write-Host ("  - {0}" -f (Join-Path $target $relative.Replace('/', '\')))
        }
        Write-Host 'The install manifest was kept so uninstall.cmd can be run again after those files are restored or moved.'
        Write-Host 'No shared JUMP files, other versions, or user data were touched.'
        $exitCode = 1
    }
    else {
        [System.IO.File]::Delete($manifestPath)

        $remaining = @([System.IO.Directory]::GetFileSystemEntries($target))
        if ($remaining.Count -eq 0) {
            try {
                [System.IO.Directory]::Delete($target, $false)
            }
            catch {
                Write-Warning ("The owned files were removed, but the folder could not be removed: {0}" -f $_.Exception.Message)
            }
        }

        if ([System.IO.Directory]::Exists($target)) {
            Write-Host ("JUMP v{0} owned files were removed from: {1}" -f $version, $target) -ForegroundColor Green
            Write-Host 'Additional files not owned by the installer were preserved in that folder:'
            foreach ($item in @([System.IO.Directory]::GetFileSystemEntries($target))) {
                Write-Host ("  - {0}" -f $item)
            }
        }
        else {
            Write-Host ("JUMP v{0} was uninstalled from: {1}" -f $version, $target) -ForegroundColor Green
        }
        Write-Host 'No shared files (such as apps-cache.json), other JUMP versions, or user data were touched.'
    }
}
catch {
    $exitCode = 1
    Write-Host ''
    Write-Host 'JUMP uninstallation failed.' -ForegroundColor Red
    Write-Host $_.Exception.Message
    Write-Host 'Only files listed in the installation manifest are ever deleted.'
}

exit $exitCode
