#requires -Version 5.1
# Runs a JUMP HTTP lifecycle script in Windows PowerShell 5.1 with local mocks
# for the ScheduledTasks cmdlets. Task state is persisted in a JSON file so the
# real install/start/stop/uninstall scripts run unmodified across invocations,
# while no real Scheduled Task is registered or queried by the scripts.
$ErrorActionPreference = 'Stop'
$statePath = $env:JUMP_MOCK_STATE
$scriptPath = $env:JUMP_MOCK_SCRIPT
$paramsJson = $env:JUMP_MOCK_ARGS

function Read-MockTask {
    if ([string]::IsNullOrWhiteSpace($statePath) -or -not [System.IO.File]::Exists($statePath)) { return $null }
    try {
        $raw = [System.IO.File]::ReadAllText($statePath)
        if ([string]::IsNullOrWhiteSpace($raw)) { return $null }
        return ($raw | ConvertFrom-Json)
    }
    catch { return $null }
}

function Save-MockTask {
    param($Task)
    if ($null -eq $Task) {
        if ([System.IO.File]::Exists($statePath)) { [System.IO.File]::Delete($statePath) }
        return
    }
    $json = ConvertTo-Json -InputObject $Task -Depth 8
    [System.IO.File]::WriteAllText($statePath, $json, (New-Object System.Text.UTF8Encoding($false)))
}

function Start-MockLauncher {
    $root = Join-Path (Join-Path $env:LOCALAPPDATA 'JUMP') 'http'
    $startPath = Join-Path $root 'start.ps1'
    if (-not [System.IO.File]::Exists($startPath)) { throw "mock task launcher missing: $startPath" }
    $ps = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $argLine = '-NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -File "' + $startPath + '" -TaskMode'
    Start-Process -FilePath $ps -ArgumentList $argLine -WorkingDirectory $root -WindowStyle Hidden | Out-Null
}

function New-ScheduledTaskAction {
    param([string]$Execute, [string]$Argument, [string]$WorkingDirectory)
    [pscustomobject]@{ Execute = $Execute; Argument = $Argument; WorkingDirectory = $WorkingDirectory }
}
function New-ScheduledTaskTrigger {
    param([switch]$AtLogOn, [string]$User)
    [pscustomobject]@{ AtLogOn = [bool]$AtLogOn; User = $User }
}
function New-ScheduledTaskPrincipal {
    param([string]$UserId, [string]$LogonType, [string]$RunLevel)
    [pscustomobject]@{ UserId = $UserId; LogonType = $LogonType; RunLevel = $RunLevel }
}
function New-ScheduledTaskSettingsSet {
    param(
        [switch]$AllowStartIfOnBatteries,
        [switch]$DontStopIfGoingOnBatteries,
        [switch]$StartWhenAvailable,
        [int]$RestartCount,
        [TimeSpan]$RestartInterval,
        [TimeSpan]$ExecutionTimeLimit,
        [string]$MultipleInstances
    )
    [pscustomobject]@{
        AllowStartIfOnBatteries = [bool]$AllowStartIfOnBatteries
        DontStopIfGoingOnBatteries = [bool]$DontStopIfGoingOnBatteries
        StartWhenAvailable = [bool]$StartWhenAvailable
        RestartCount = $RestartCount
        RestartIntervalMinutes = $RestartInterval.TotalMinutes
        ExecutionTimeLimitSeconds = $ExecutionTimeLimit.TotalSeconds
        MultipleInstances = $MultipleInstances
    }
}
function Register-ScheduledTask {
    [CmdletBinding()]
    param(
        [string]$TaskName, [string]$TaskPath, $Action, $Trigger, $Principal, $Settings, [string]$Description
    )
    if ($null -ne (Read-MockTask)) { throw 'mock task already registered' }
    $task = [pscustomobject]@{
        TaskName = $TaskName; TaskPath = $TaskPath; State = 'Ready'
        Action = $Action; Trigger = $Trigger; Principal = $Principal; Settings = $Settings; Description = $Description
    }
    Save-MockTask $task
}
function Get-ScheduledTask {
    [CmdletBinding()]
    param([string]$TaskName, [string]$TaskPath)
    $task = Read-MockTask
    if ($null -eq $task) { return $null }
    if ($TaskName -and $task.TaskName -ne $TaskName) { return $null }
    if ($TaskPath -and $task.TaskPath -ne $TaskPath) { return $null }
    return $task
}
function Start-ScheduledTask {
    [CmdletBinding()]
    param([string]$TaskName, [string]$TaskPath)
    $task = Read-MockTask
    if ($null -eq $task) { throw 'mock task missing' }
    if ($task.State -eq 'Disabled') { throw 'mock task disabled' }
    $task.State = 'Running'
    Save-MockTask $task
    Start-MockLauncher
}
function Disable-ScheduledTask {
    [CmdletBinding()]
    param([string]$TaskName, [string]$TaskPath)
    $task = Read-MockTask
    if ($null -eq $task) { throw 'mock task missing' }
    $task.State = 'Disabled'
    Save-MockTask $task
}
function Enable-ScheduledTask {
    [CmdletBinding()]
    param([string]$TaskName, [string]$TaskPath)
    $task = Read-MockTask
    if ($null -eq $task) { throw 'mock task missing' }
    $task.State = 'Ready'
    Save-MockTask $task
}
function Stop-ScheduledTask {
    [CmdletBinding()]
    param([string]$TaskName, [string]$TaskPath)
    $task = Read-MockTask
    if ($null -eq $task) { throw 'mock task missing' }
    if ($task.State -ne 'Disabled') { $task.State = 'Ready' }
    Save-MockTask $task
}
function Unregister-ScheduledTask {
    [CmdletBinding()]
    param([string]$TaskName, [string]$TaskPath, [switch]$Confirm)
    $task = Read-MockTask
    if ($null -eq $task) { throw 'mock task missing' }
    Save-MockTask $null
}

$named = @{}
if (-not [string]::IsNullOrWhiteSpace($paramsJson)) {
    $parsed = $paramsJson | ConvertFrom-Json
    if ($null -ne $parsed) {
        foreach ($prop in $parsed.PSObject.Properties) { $named[$prop.Name] = $prop.Value }
    }
}
$global:LASTEXITCODE = 0
& $scriptPath @named
$code = $LASTEXITCODE
if ($null -eq $code) { $code = 0 }
exit ([int]$code)
