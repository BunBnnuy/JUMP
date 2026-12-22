#requires -Version 5.1
<#
.SYNOPSIS
    Uninstall JUMP HTTP for the current user.

.DESCRIPTION
    Disables and stops the JUMP-HTTP Scheduled Task, stops verified processes
    belonging to this installation, unregisters the task, and removes only the
    installer-owned files under %LOCALAPPDATA%\JUMP\http.

    The uninstaller verifies install-manifest.json and SHA-256 hashes of the
    executable/scripts before deleting them. It removes the generated config,
    ACL-protected token and PID files, and by default the known log files
    (use -KeepLogs to preserve logs). Unknown or modified files are preserved
    and reported. Shared JUMP files (such as apps-cache.json), other version
    folders, and firewall rules are never touched.

    The token contents are never read or printed.
#>
[CmdletBinding()]
param(
    [switch]$KeepLogs
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$script:TaskName = 'JUMP-HTTP'
$script:TaskPath = '\'
$script:Utf8NoBom = New-Object System.Text.UTF8Encoding($false)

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
    return ($childFull.Length -gt $prefix.Length -and
        $childFull.StartsWith($prefix, [System.StringComparison]::OrdinalIgnoreCase))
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

function Get-JsonProperty {
    param($Object, [Parameter(Mandatory = $true)][string]$Name)
    if ($null -eq $Object) { return $null }
    $property = $Object.PSObject.Properties[$Name]
    if ($null -eq $property) { return $null }
    return $property.Value
}

function Get-ExpectedInstallRoot {
    $raw = [Environment]::GetEnvironmentVariable('LOCALAPPDATA', 'Process')
    if ([string]::IsNullOrWhiteSpace($raw) -or -not [System.IO.Path]::IsPathRooted($raw)) {
        throw 'LOCALAPPDATA is missing or is not an absolute path.'
    }
    $localAppData = Get-NormalizedPath $raw
    $base = Join-Path $localAppData 'JUMP'
    $root = Join-Path $base 'http'
    if (-not (Test-IsStrictChild -Child $base -Parent $localAppData) -or
        -not (Test-IsStrictChild -Child $root -Parent $base)) {
        throw 'Refusing unsafe JUMP HTTP install path.'
    }
    return [pscustomobject]@{ Base = $base; Root = $root; LocalAppData = $localAppData }
}

function Assert-SafeRelativePath {
    param([Parameter(Mandatory = $true)][string]$RelativePath)
    if ($RelativePath.Length -eq 0 -or $RelativePath.Length -gt 128) {
        throw 'installed manifest contains an empty or overlong path.'
    }
    $segments = @($RelativePath -split '[\\/]')
    foreach ($segment in $segments) {
        if ($segment.Length -eq 0 -or $segment -eq '.' -or $segment -eq '..' -or
            $segment -notmatch '^[A-Za-z0-9._ -]+$') {
            throw ("installed manifest contains an unsafe path: '{0}'." -f $RelativePath)
        }
    }
    return ($RelativePath -replace '/', '\')
}

function Assert-NoReparseInChain {
    param(
        [Parameter(Mandatory = $true)][string]$Root,
        [Parameter(Mandatory = $true)][string]$FullPath
    )
    if (-not (Test-IsStrictChild -Child $FullPath -Parent $Root)) {
        throw ("Path escapes the JUMP HTTP install folder: '{0}'." -f $FullPath)
    }
    $current = $FullPath
    while ($true) {
        if (Test-IsReparsePoint -Path $current) {
            throw ("Refusing reparse point in install path: '{0}'." -f $current)
        }
        $parent = Split-Path -Parent $current
        if ($null -eq $parent -or [string]::Equals((Get-NormalizedPath $parent), (Get-NormalizedPath $Root), [System.StringComparison]::OrdinalIgnoreCase)) {
            break
        }
        if (-not (Test-IsStrictChild -Child $parent -Parent $Root)) {
            break
        }
        $current = $parent
    }
}

function Get-ProcessPathSafe {
    param([Parameter(Mandatory = $true)][int]$ProcessId)
    $process = Get-Process -Id $ProcessId -ErrorAction SilentlyContinue
    if ($null -eq $process) { return $null }
    try { return (Get-NormalizedPath $process.Path) }
    catch { return $null }
}

function Get-CimCommandLine {
    param([Parameter(Mandatory = $true)][int]$ProcessId)
    try {
        $cim = Get-CimInstance -ClassName Win32_Process -Filter ("ProcessId = {0}" -f $ProcessId) -ErrorAction Stop
        if ($null -eq $cim) { return $null }
        return [string]$cim.CommandLine
    }
    catch { return $null }
}

function Test-IsServerCommandLine {
    param([string]$CommandLine)
    if ([string]::IsNullOrWhiteSpace($CommandLine)) { return $false }
    return ($CommandLine -match '(?i)(?:^|\s)mcp(?:\s|$)' -and
        $CommandLine -match '(?i)--transport\s+http(?:\s|$)')
}

function Stop-ServerProcess {
    param(
        [Parameter(Mandatory = $true)][int]$ProcessId,
        [Parameter(Mandatory = $true)][string]$ExpectedExe
    )
    $processPath = Get-ProcessPathSafe -ProcessId $ProcessId
    if ($null -eq $processPath) { return $false }
    if (-not [string]::Equals($processPath, $ExpectedExe, [System.StringComparison]::OrdinalIgnoreCase)) {
        return $false
    }
    $commandLine = Get-CimCommandLine -ProcessId $ProcessId
    if ([string]::IsNullOrWhiteSpace($commandLine)) {
        if ($null -eq (Get-Process -Id $ProcessId -ErrorAction SilentlyContinue)) {
            return $false
        }
        throw ("JUMP HTTP server process {0} command line could not be verified via CIM; refusing to stop it." -f $ProcessId)
    }
    if (-not (Test-IsServerCommandLine -CommandLine $commandLine)) {
        return $false
    }
    Stop-Process -Id $ProcessId -Force -ErrorAction Stop
    $deadline = [DateTime]::UtcNow.AddSeconds(5)
    while ([DateTime]::UtcNow -lt $deadline) {
        if ($null -eq (Get-Process -Id $ProcessId -ErrorAction SilentlyContinue)) { return $true }
        Start-Sleep -Milliseconds 100
    }
    throw ("JUMP HTTP server process {0} did not stop." -f $ProcessId)
}

function Get-PidFromFile {
    param([Parameter(Mandatory = $true)][string]$Path)
    if (-not [System.IO.File]::Exists($Path) -or (Test-IsReparsePoint -Path $Path)) { return $null }
    $item = Get-Item -LiteralPath $Path -Force
    if ($item.Length -gt 32) { return $null }
    $raw = ([System.IO.File]::ReadAllText($Path, $script:Utf8NoBom)).Trim()
    if ($raw -notmatch '^[0-9]{1,7}$') { return $null }
    return [int]$raw
}

function Invoke-RemoveSafeFile {
    param(
        [Parameter(Mandatory = $true)][string]$Root,
        [Parameter(Mandatory = $true)][string]$Path
    )
    if (-not [System.IO.File]::Exists($Path)) { return $false }
    Assert-NoReparseInChain -Root $Root -FullPath $Path
    [System.IO.File]::Delete($Path)
    return $true
}

function Remove-EmptyDirectory {
    param([string]$Path)
    if ([string]::IsNullOrWhiteSpace($Path)) { return }
    if ([System.IO.Directory]::Exists($Path) -and -not (Test-IsReparsePoint -Path $Path)) {
        try {
            if (@([System.IO.Directory]::GetFileSystemEntries($Path)).Count -eq 0) {
                [System.IO.Directory]::Delete($Path, $false)
            }
        }
        catch { }
    }
}

$exitCode = 0
$paths = $null
$manifestEntries = $null
$rootExists = $false
$task = $null
try {
    $paths = Get-ExpectedInstallRoot
    $root = $paths.Root
    $base = $paths.Base
    $baseItem = Get-Item -LiteralPath $base -Force -ErrorAction SilentlyContinue
    if ($null -ne $baseItem -and (Test-IsReparsePoint -Path $base)) {
        throw ("Refusing JUMP base directory that is a reparse point: '{0}'." -f $base)
    }
    if ([System.IO.File]::Exists($root) -or (Test-IsReparsePoint -Path $root)) {
        throw ("Refusing unsafe JUMP HTTP install path: '{0}'." -f $root)
    }
    $rootExists = [System.IO.Directory]::Exists($root)
    $manifestEntries = New-Object System.Collections.ArrayList

    if ($rootExists) {
        $manifestPath = Join-Path $root 'install-manifest.json'
        if (-not [System.IO.File]::Exists($manifestPath) -or (Test-IsReparsePoint -Path $manifestPath)) {
            throw 'install-manifest.json is missing or unsafe. Nothing was removed.'
        }
        $manifestItem = Get-Item -LiteralPath $manifestPath -Force
        if ($manifestItem.Length -gt 65536) {
            throw 'install-manifest.json is too large. Nothing was removed.'
        }
        try {
            $manifest = ([System.IO.File]::ReadAllText($manifestPath, $script:Utf8NoBom)) | ConvertFrom-Json -ErrorAction Stop
        }
        catch {
            throw 'install-manifest.json is not valid JSON. Nothing was removed.'
        }
        $product = [string](Get-JsonProperty -Object $manifest -Name 'product')
        $schemaValue = Get-JsonProperty -Object $manifest -Name 'schemaVersion'
        if ($product -cne 'JUMP-HTTP' -or $null -eq $schemaValue -or (($schemaValue -isnot [int]) -and ($schemaValue -isnot [long])) -or [int]$schemaValue -ne 1) {
            throw 'install-manifest.json does not identify a JUMP-HTTP schema 1 installation. Nothing was removed.'
        }
        $filesValue = Get-JsonProperty -Object $manifest -Name 'files'
        if ($null -eq $filesValue) {
            throw 'install-manifest.json has no files list. Nothing was removed.'
        }
        $rawEntries = @($filesValue)
        if ($rawEntries.Count -eq 0) {
            throw 'install-manifest.json lists no owned files. Nothing was removed.'
        }
        $seen = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::OrdinalIgnoreCase)
        $hasJumpExe = $false
        foreach ($entry in $rawEntries) {
            $relativeRaw = Get-JsonProperty -Object $entry -Name 'path'
            $expectedHash = Get-JsonProperty -Object $entry -Name 'sha256'
            if ($relativeRaw -isnot [string] -or $expectedHash -isnot [string]) {
                throw 'install-manifest.json has an invalid file entry. Nothing was removed.'
            }
            if ($expectedHash -notmatch '^[0-9a-f]{64}$') {
                throw 'install-manifest.json has an invalid SHA-256 value. Nothing was removed.'
            }
            $relative = Assert-SafeRelativePath -RelativePath $relativeRaw
            if ($relative -ieq 'install-manifest.json') {
                throw 'install-manifest.json must not list itself. Nothing was removed.'
            }
            if (-not $seen.Add($relative)) {
                throw ("install-manifest.json lists a path more than once: '{0}'." -f $relative)
            }
            if ($relative -ieq 'jump.exe') { $hasJumpExe = $true }
            $fullPath = Get-NormalizedPath (Join-Path $root $relative)
            Assert-NoReparseInChain -Root $root -FullPath $fullPath
            if ([System.IO.Directory]::Exists($fullPath)) {
                throw ("install-manifest.json lists a directory as a file: '{0}'. Nothing was removed." -f $fullPath)
            }
            [void]$manifestEntries.Add([pscustomobject]@{
                Relative = $relative
                FullPath = $fullPath
                Sha256   = $expectedHash.ToLowerInvariant()
            })
        }
        if (-not $hasJumpExe) {
            throw 'install-manifest.json does not list jump.exe. Nothing was removed.'
        }

        foreach ($subName in @('secrets', 'run', 'logs')) {
            $subPath = Join-Path $root $subName
            if ([System.IO.File]::Exists($subPath) -or (Test-IsReparsePoint -Path $subPath)) {
                throw ("Unsafe JUMP HTTP subdirectory: '{0}'. Nothing was removed." -f $subPath)
            }
        }
        $generatedPaths = @(
            (Join-Path $root 'config.json'),
            (Join-Path (Join-Path $root 'secrets') 'http-token'),
            (Join-Path (Join-Path $root 'run') 'server.pid'),
            (Join-Path (Join-Path $root 'run') 'launcher.pid')
        )
        foreach ($generated in $generatedPaths) {
            Assert-NoReparseInChain -Root $root -FullPath $generated
            if ([System.IO.Directory]::Exists($generated)) {
                throw ("Expected a file but found a directory: '{0}'. Nothing was removed." -f $generated)
            }
        }
        $logNames = @()
        foreach ($logBase in @('launcher.log', 'server.stdout.log', 'server.stderr.log')) {
            $logNames += $logBase
            $logNames += ($logBase + '.1')
            $logNames += ($logBase + '.2')
        }
        foreach ($logName in $logNames) {
            $logPath = Join-Path (Join-Path $root 'logs') $logName
            Assert-NoReparseInChain -Root $root -FullPath $logPath
            if ([System.IO.Directory]::Exists($logPath)) {
                throw ("Expected a log file but found a directory: '{0}'. Nothing was removed." -f $logPath)
            }
        }
    }

    # Disable/stop the task and terminate only verified processes before unregistering.
    $stoppedProcesses = New-Object System.Collections.Generic.List[int]
    $task = Get-ScheduledTask -TaskName $script:TaskName -TaskPath $script:TaskPath -ErrorAction SilentlyContinue
    if ($null -ne $task) {
        $wasRunning = ([string]$task.State -eq 'Running')
        if ([string]$task.State -ne 'Disabled') {
            Disable-ScheduledTask -TaskName $script:TaskName -TaskPath $script:TaskPath -ErrorAction Stop | Out-Null
        }
        if ($wasRunning) {
            try { Stop-ScheduledTask -TaskName $script:TaskName -TaskPath $script:TaskPath -ErrorAction Stop } catch { }
            Start-Sleep -Milliseconds 300
        }
    }

    $expectedExe = Get-NormalizedPath (Join-Path $root 'jump.exe')
    $startPath = Get-NormalizedPath (Join-Path $root 'start.ps1')
    $runDir = Join-Path $root 'run'
    $serverPids = New-Object 'System.Collections.Generic.HashSet[int]'
    if ($rootExists -and [System.IO.Directory]::Exists($runDir)) {
        $pidFromFile = Get-PidFromFile -Path (Join-Path $runDir 'server.pid')
        if ($null -ne $pidFromFile) { [void]$serverPids.Add([int]$pidFromFile) }
    }
    try {
        $cimServers = @(Get-CimInstance -ClassName Win32_Process -Filter "Name = 'jump.exe'" -ErrorAction Stop)
        foreach ($cim in $cimServers) {
            $procId = [int]$cim.ProcessId
            $exePathRaw = [string]$cim.ExecutablePath
            if ([string]::IsNullOrWhiteSpace($exePathRaw)) { continue }
            try { $exePath = Get-NormalizedPath $exePathRaw } catch { continue }
            if (-not [string]::Equals($exePath, $expectedExe, [System.StringComparison]::OrdinalIgnoreCase)) { continue }
            if (Test-IsServerCommandLine -CommandLine ([string]$cim.CommandLine)) {
                [void]$serverPids.Add($procId)
            }
        }
    }
    catch { }
    foreach ($serverPid in @($serverPids)) {
        if (Stop-ServerProcess -ProcessId $serverPid -ExpectedExe $expectedExe) {
            [void]$stoppedProcesses.Add($serverPid)
        }
    }
    try {
        $cimShells = @(Get-CimInstance -ClassName Win32_Process -Filter "Name = 'powershell.exe'" -ErrorAction Stop)
        foreach ($cim in $cimShells) {
            $procId = [int]$cim.ProcessId
            $commandLine = [string]$cim.CommandLine
            if ([string]::IsNullOrWhiteSpace($commandLine)) { continue }
            if ($commandLine.IndexOf($startPath, [System.StringComparison]::OrdinalIgnoreCase) -ge 0 -and
                $commandLine.IndexOf('-TaskMode', [System.StringComparison]::OrdinalIgnoreCase) -ge 0) {
                Stop-Process -Id $procId -Force -ErrorAction SilentlyContinue
                [void]$stoppedProcesses.Add($procId)
            }
        }
    }
    catch { }

    if ($null -ne $task) {
        Unregister-ScheduledTask -TaskName $script:TaskName -TaskPath $script:TaskPath -Confirm:$false -ErrorAction Stop
        $stillThere = Get-ScheduledTask -TaskName $script:TaskName -TaskPath $script:TaskPath -ErrorAction SilentlyContinue
        if ($null -ne $stillThere) {
            throw ("Could not unregister Scheduled Task '{0}'. Installed files were not removed." -f $script:TaskName)
        }
    }

    if (-not $rootExists) {
        if ($null -ne $task) {
            Write-Host ("JUMP HTTP install folder was already absent; Scheduled Task '{0}' was removed." -f $script:TaskName)
        }
        else {
            Write-Host 'JUMP HTTP is not installed; no Scheduled Task or install folder was present.'
        }
        exit 0
    }

    $removed = New-Object System.Collections.Generic.List[string]
    $modifiedPreserved = New-Object System.Collections.Generic.List[string]
    foreach ($entry in $manifestEntries) {
        if (-not [System.IO.File]::Exists($entry.FullPath)) { continue }
        Assert-NoReparseInChain -Root $root -FullPath $entry.FullPath
        $actual = Get-Sha256Lower -Path $entry.FullPath
        if ($actual -eq $entry.Sha256) {
            [System.IO.File]::Delete($entry.FullPath)
            [void]$removed.Add($entry.Relative)
        }
        else {
            [void]$modifiedPreserved.Add($entry.FullPath)
        }
    }

    $generated = @(
        (Join-Path $root 'config.json'),
        (Join-Path (Join-Path $root 'secrets') 'http-token'),
        (Join-Path (Join-Path $root 'run') 'server.pid'),
        (Join-Path (Join-Path $root 'run') 'launcher.pid')
    )
    foreach ($generatedFile in $generated) {
        if ([System.IO.File]::Exists($generatedFile)) {
            Assert-NoReparseInChain -Root $root -FullPath $generatedFile
            [System.IO.File]::Delete($generatedFile)
            [void]$removed.Add((Split-Path -Leaf $generatedFile))
        }
    }

    $keptLogs = $false
    if ($KeepLogs) {
        $logsPath = Join-Path $root 'logs'
        if ([System.IO.Directory]::Exists($logsPath) -and @([System.IO.Directory]::GetFileSystemEntries($logsPath)).Count -gt 0) {
            $keptLogs = $true
        }
    }
    else {
        foreach ($logBase in @('launcher.log', 'server.stdout.log', 'server.stderr.log')) {
            foreach ($suffix in @('', '.1', '.2')) {
                $logPath = Join-Path (Join-Path $root 'logs') ($logBase + $suffix)
                if ([System.IO.File]::Exists($logPath)) {
                    Assert-NoReparseInChain -Root $root -FullPath $logPath
                    [System.IO.File]::Delete($logPath)
                    [void]$removed.Add((Join-Path 'logs' ($logBase + $suffix)))
                }
            }
        }
    }

    $manifestPathFinal = Join-Path $root 'install-manifest.json'
    if ($modifiedPreserved.Count -eq 0 -and [System.IO.File]::Exists($manifestPathFinal)) {
        Assert-NoReparseInChain -Root $root -FullPath $manifestPathFinal
        [System.IO.File]::Delete($manifestPathFinal)
        [void]$removed.Add('install-manifest.json')
    }

    Remove-EmptyDirectory -Path (Join-Path $root 'secrets')
    Remove-EmptyDirectory -Path (Join-Path $root 'run')
    if (-not $KeepLogs) {
        Remove-EmptyDirectory -Path (Join-Path $root 'logs')
    }
    if (-not $KeepLogs -or -not $keptLogs) {
        Remove-EmptyDirectory -Path (Join-Path $root 'logs')
    }
    Remove-EmptyDirectory -Path $root

    $remaining = @()
    if ([System.IO.Directory]::Exists($root)) {
        $remaining = @([System.IO.Directory]::GetFileSystemEntries($root))
    }

    if ($modifiedPreserved.Count -gt 0) {
        $exitCode = 1
        Write-Host 'JUMP HTTP uninstall is incomplete.' -ForegroundColor Yellow
        Write-Host ("Scheduled Task '{0}' was removed and {1} owned/generated file(s) were deleted." -f $script:TaskName, $removed.Count)
        Write-Host 'Modified manifest-owned files were preserved:'
        foreach ($preserved in $modifiedPreserved) {
            Write-Host ("  - {0}" -f $preserved)
        }
        Write-Host 'The manifest was kept so those files remain identifiable; restore or remove them manually to finish cleanup.'
    }
    else {
        Write-Host 'JUMP HTTP uninstalled for the current user.' -ForegroundColor Green
        Write-Host ("Scheduled Task '{0}' removed. Token, config, PID files, and owned executable/scripts were deleted." -f $script:TaskName)
        if ($KeepLogs -and $keptLogs) {
            Write-Host ("Logs were preserved at: {0}" -f (Join-Path $root 'logs'))
        }
        else {
            Write-Host 'Known launcher/server log files were deleted.'
        }
        if ($remaining.Count -gt 0) {
            Write-Host 'Unowned files were preserved in the install folder:'
            foreach ($item in $remaining) {
                Write-Host ("  - {0}" -f $item)
            }
        }
        else {
            Write-Host 'Install folder removed. Shared JUMP folder, other versions, and firewall rules were not touched.'
        }
        if ($stoppedProcesses.Count -gt 0) {
            Write-Host ("Stopped process ID(s): {0}" -f ((@($stoppedProcesses) | Sort-Object -Unique) -join ', '))
        }
    }
}
catch {
    $exitCode = 1
    Write-Host ''
    Write-Host 'JUMP HTTP uninstallation failed.' -ForegroundColor Red
    Write-Host $_.Exception.Message
    Write-Host 'Only installer-owned paths under %LOCALAPPDATA%\JUMP\http are removed; shared files and firewall rules are never touched.'
}

exit $exitCode
