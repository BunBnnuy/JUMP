#requires -Version 5.1
<#
.SYNOPSIS
    Stop the installed JUMP MCP HTTP server and disable its logon task.

.DESCRIPTION
    Disables the JUMP-HTTP Scheduled Task (preventing automatic logon start and
    failure restarts), stops a running task, terminates only processes verified
    to belong to this installation, and removes stale PID files.

    It never reads or prints the HTTP token, never changes firewall rules, and
    never deletes config, logs, token, binary, or scripts. Run start.ps1 to
    re-enable the task and start the server again; run uninstall.ps1 to remove
    the installation.
#>
[CmdletBinding()]
param()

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
    return $root
}

function Get-ProcessPathSafe {
    param([Parameter(Mandatory = $true)][int]$ProcessId)
    $process = Get-Process -Id $ProcessId -ErrorAction SilentlyContinue
    if ($null -eq $process) { return $null }
    try {
        return (Get-NormalizedPath $process.Path)
    }
    catch {
        return $null
    }
}

function Get-CimCommandLine {
    param([Parameter(Mandatory = $true)][int]$ProcessId)
    try {
        $cim = Get-CimInstance -ClassName Win32_Process -Filter ("ProcessId = {0}" -f $ProcessId) -ErrorAction Stop
        if ($null -eq $cim) { return $null }
        return [string]$cim.CommandLine
    }
    catch {
        return $null
    }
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
        if ($null -eq (Get-Process -Id $ProcessId -ErrorAction SilentlyContinue)) {
            return $true
        }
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

function Remove-SafeFile {
    param([string]$Path)
    if ($null -eq $Path) { return }
    if ([System.IO.File]::Exists($Path) -and -not (Test-IsReparsePoint -Path $Path)) {
        [System.IO.File]::Delete($Path)
    }
}

$exitCode = 0
try {
    $root = Get-ExpectedInstallRoot
    if ([System.IO.File]::Exists($root) -or (Test-IsReparsePoint -Path $root)) {
        throw ("JUMP HTTP install path is not a safe directory: '{0}'." -f $root)
    }
    $rootExists = [System.IO.Directory]::Exists($root)
    $runDir = Join-Path $root 'run'
    if ($rootExists -and [System.IO.Directory]::Exists($runDir) -and (Test-IsReparsePoint -Path $runDir)) {
        throw ("Refusing reparse-point run directory: '{0}'." -f $runDir)
    }

    $stoppedProcesses = New-Object System.Collections.Generic.List[int]
    $taskDisabled = $false
    $task = Get-ScheduledTask -TaskName $script:TaskName -TaskPath $script:TaskPath -ErrorAction SilentlyContinue
    if ($null -ne $task) {
        $wasRunning = ([string]$task.State -eq 'Running')
        if ([string]$task.State -ne 'Disabled') {
            Disable-ScheduledTask -TaskName $script:TaskName -TaskPath $script:TaskPath -ErrorAction Stop | Out-Null
            $taskDisabled = $true
        }
        if ($wasRunning) {
            Stop-ScheduledTask -TaskName $script:TaskName -TaskPath $script:TaskPath -ErrorAction Stop
            Start-Sleep -Milliseconds 300
        }
    }

    if ($rootExists) {
        $expectedExe = Get-NormalizedPath (Join-Path $root 'jump.exe')
        $startPath = Get-NormalizedPath (Join-Path $root 'start.ps1')
        $serverPids = New-Object 'System.Collections.Generic.HashSet[int]'

        if ([System.IO.Directory]::Exists($runDir)) {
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

        # Stop a still-alive task launcher belonging to this installation.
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

        if ([System.IO.Directory]::Exists($runDir)) {
            Remove-SafeFile -Path (Join-Path $runDir 'server.pid')
            Remove-SafeFile -Path (Join-Path $runDir 'launcher.pid')
        }
    }

    if ($null -eq $task -and $stoppedProcesses.Count -eq 0) {
        Write-Host 'JUMP HTTP is not running and its Scheduled Task is not installed.'
    }
    else {
        Write-Host 'JUMP HTTP stopped.' -ForegroundColor Green
        if ($taskDisabled) {
            Write-Host ("Scheduled Task '{0}' was disabled so it will not restart or auto-start at logon." -f $script:TaskName)
        }
        elseif ($null -ne $task) {
            Write-Host ("Scheduled Task '{0}' was disabled. Now it will not restart or auto-start at logon." -f $script:TaskName)
        }
        if ($stoppedProcesses.Count -gt 0) {
            Write-Host ("Stopped process ID(s): {0}" -f ((@($stoppedProcesses) | Sort-Object -Unique) -join ', '))
        }
        Write-Host 'Run start.ps1 to re-enable the task and start JUMP HTTP again.'
    }
}
catch {
    $exitCode = 1
    Write-Host ''
    Write-Host 'JUMP HTTP stop failed.' -ForegroundColor Red
    Write-Host $_.Exception.Message
}

exit $exitCode
