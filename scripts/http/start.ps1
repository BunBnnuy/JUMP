#requires -Version 5.1
<#
.SYNOPSIS
    Start the installed JUMP MCP HTTP server in the current user's interactive session.

.DESCRIPTION
    Without -TaskMode, this script re-enables the per-user JUMP-HTTP Scheduled Task
    and asks Task Scheduler to start it. Task Scheduler invokes this same script
    with -TaskMode at user logon and after failures.

    In -TaskMode the launcher:
      - reads the ACL-protected non-secret config.json and token file;
      - verifies jump.exe against the configured SHA-256;
      - injects the JUMP HTTP variables into its own process environment only
        (the child process inherits them; nothing is written to .env or the
        persistent user/machine environment);
      - starts jump.exe with the documented CLI contract;
      - redirects stdout/stderr to ACL-protected, size-bounded log files;
      - waits for the server and returns a non-zero code on failure so the
        Scheduled Task can restart it.

    The token is never printed, logged, placed on the command line, or stored in
    config.json.
#>
[CmdletBinding()]
param(
    [switch]$TaskMode
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$script:TaskName = 'JUMP-HTTP'
$script:TaskPath = '\'
$script:Utf8NoBom = New-Object System.Text.UTF8Encoding($false)
$script:LogFiles = @('launcher.log', 'server.stdout.log', 'server.stderr.log')
$script:EnvNames = @(
    'JUMP_TRANSPORT',
    'JUMP_HTTP_HOST',
    'JUMP_HTTP_PORT',
    'JUMP_HTTP_PATH',
    'JUMP_HTTP_MAX_SESSIONS',
    'JUMP_HTTP_SESSION_TIMEOUT',
    'JUMP_HTTP_TOKEN',
    'JUMP_PROFILE',
    'JUMP_ALLOWED_OPS'
)
$script:KnownOps = @(
    'help', 'log', 'screenshot', 'windows', 'state', 'monitors', 'apps', 'wait',
    'waitForWindow', 'mark', 'waitForChange', 'uia.tree', 'uia.query', 'uia.fill',
    'flows.list', 'flows.read', 'click', 'move', 'drag', 'scroll', 'press',
    'keyDown', 'keyUp', 'type', 'focus', 'uia.click', 'uia.invoke', 'uia.setValue',
    'launch', 'clipboard.read', 'clipboard.write', 'flows.save', 'flows.remove'
)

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

function Get-LocalAppDataPath {
    $raw = [Environment]::GetEnvironmentVariable('LOCALAPPDATA', 'Process')
    if ([string]::IsNullOrWhiteSpace($raw) -or -not [System.IO.Path]::IsPathRooted($raw)) {
        throw 'LOCALAPPDATA is missing or is not an absolute path.'
    }
    return Get-NormalizedPath $raw
}

function Get-ExpectedInstallRoot {
    $localAppData = Get-LocalAppDataPath
    $base = Join-Path $localAppData 'JUMP'
    $root = Join-Path $base 'http'
    if (-not (Test-IsStrictChild -Child $base -Parent $localAppData) -or
        -not (Test-IsStrictChild -Child $root -Parent $base)) {
        throw 'Refusing unsafe JUMP HTTP install path.'
    }
    return $root
}

function Set-PrivateDirectoryAcl {
    param([Parameter(Mandatory = $true)][string]$Path)
    $sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
    $security = New-Object System.Security.AccessControl.DirectorySecurity
    $security.SetAccessRuleProtection($true, $false)
    $inheritance = [System.Security.AccessControl.InheritanceFlags]::ContainerInherit -bor
        [System.Security.AccessControl.InheritanceFlags]::ObjectInherit
    $rule = New-Object System.Security.AccessControl.FileSystemAccessRule -ArgumentList @(
        $sid,
        [System.Security.AccessControl.FileSystemRights]::FullControl,
        $inheritance,
        [System.Security.AccessControl.PropagationFlags]::None,
        [System.Security.AccessControl.AccessControlType]::Allow
    )
    $security.AddAccessRule($rule)
    if ($PSVersionTable.ContainsKey('PSEdition') -and $PSVersionTable['PSEdition'] -eq 'Core') {
        Set-Acl -LiteralPath $Path -AclObject $security -ErrorAction Stop
    }
    else {
        [System.IO.Directory]::SetAccessControl($Path, $security)
    }
}

function Set-PrivateFileAcl {
    param([Parameter(Mandatory = $true)][string]$Path)
    $sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
    $security = New-Object System.Security.AccessControl.FileSecurity
    $security.SetAccessRuleProtection($true, $false)
    $rule = New-Object System.Security.AccessControl.FileSystemAccessRule -ArgumentList @(
        $sid,
        [System.Security.AccessControl.FileSystemRights]::FullControl,
        [System.Security.AccessControl.AccessControlType]::Allow
    )
    $security.AddAccessRule($rule)
    if ($PSVersionTable.ContainsKey('PSEdition') -and $PSVersionTable['PSEdition'] -eq 'Core') {
        Set-Acl -LiteralPath $Path -AclObject $security -ErrorAction Stop
    }
    else {
        [System.IO.File]::SetAccessControl($Path, $security)
    }
}

function Initialize-PrivateDirectory {
    param([Parameter(Mandatory = $true)][string]$Path)
    if ([System.IO.Directory]::Exists($Path)) {
        if (Test-IsReparsePoint -Path $Path) {
            throw ("Refusing reparse-point directory: '{0}'." -f $Path)
        }
    }
    elseif ([System.IO.File]::Exists($Path)) {
        throw ("Expected a directory but found a file: '{0}'." -f $Path)
    }
    else {
        [void][System.IO.Directory]::CreateDirectory($Path)
    }
    Set-PrivateDirectoryAcl -Path $Path
}

function Read-BoundedTextFile {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][int]$MaxBytes
    )
    if (-not [System.IO.File]::Exists($Path)) {
        throw ("Required file is missing: '{0}'." -f $Path)
    }
    if ([System.IO.Directory]::Exists($Path)) {
        throw ("Expected a file but found a directory: '{0}'." -f $Path)
    }
    if (Test-IsReparsePoint -Path $Path) {
        throw ("Refusing to read a reparse point: '{0}'." -f $Path)
    }
    $item = Get-Item -LiteralPath $Path -Force
    if ($item.Length -gt $MaxBytes) {
        throw ("File is larger than the allowed limit: '{0}'." -f $Path)
    }
    return [System.IO.File]::ReadAllText($Path, $script:Utf8NoBom)
}

function Write-PrivateTextFile {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Text
    )
    if ([System.IO.Directory]::Exists($Path)) {
        throw ("Expected a file path: '{0}'." -f $Path)
    }
    $parent = Split-Path -Parent $Path
    if (-not [System.IO.Directory]::Exists($parent) -or (Test-IsReparsePoint -Path $parent)) {
        throw ("Parent directory is missing or unsafe: '{0}'." -f $parent)
    }
    $temp = $Path + '.tmp-' + [Guid]::NewGuid().ToString('N')
    try {
        [System.IO.File]::WriteAllText($temp, $Text, $script:Utf8NoBom)
        Set-PrivateFileAcl -Path $temp
        if ([System.IO.File]::Exists($Path)) {
            if (Test-IsReparsePoint -Path $Path) {
                throw ("Refusing to replace a reparse point: '{0}'." -f $Path)
            }
            [System.IO.File]::Delete($Path)
        }
        [System.IO.File]::Move($temp, $Path)
    }
    finally {
        if ([System.IO.File]::Exists($temp)) {
            try { [System.IO.File]::Delete($temp) } catch { }
        }
    }
}

function Get-JsonProperty {
    param(
        $Object,
        [Parameter(Mandatory = $true)][string]$Name
    )
    if ($null -eq $Object) { return $null }
    $property = $Object.PSObject.Properties[$Name]
    if ($null -eq $property) { return $null }
    return $property.Value
}

function Get-RequiredString {
    param(
        $Object,
        [Parameter(Mandatory = $true)][string]$Name
    )
    $value = Get-JsonProperty -Object $Object -Name $Name
    if ($value -isnot [string] -or [string]::IsNullOrWhiteSpace($value)) {
        throw ("config.json field '{0}' must be a non-empty string." -f $Name)
    }
    return $value
}

function Get-RequiredInt {
    param(
        $Object,
        [Parameter(Mandatory = $true)][string]$Name,
        [Parameter(Mandatory = $true)][int]$Minimum,
        [Parameter(Mandatory = $true)][int]$Maximum
    )
    $value = Get-JsonProperty -Object $Object -Name $Name
    if ($null -eq $value -or (($value -isnot [int]) -and ($value -isnot [long]))) {
        throw ("config.json field '{0}' must be an integer." -f $Name)
    }
    $number = [int]$value
    if ($number -lt $Minimum -or $number -gt $Maximum) {
        throw ("config.json field '{0}' is outside the allowed range." -f $Name)
    }
    return $number
}

function Read-HttpConfig {
    param([Parameter(Mandatory = $true)][string]$Path)
    $raw = Read-BoundedTextFile -Path $Path -MaxBytes 65536
    try {
        $config = $raw | ConvertFrom-Json -ErrorAction Stop
    }
    catch {
        throw 'config.json is not valid JSON.'
    }
    if ($null -eq $config) {
        throw 'config.json must contain a JSON object.'
    }
    $product = Get-RequiredString -Object $config -Name 'product'
    if ($product -cne 'JUMP-HTTP') {
        throw 'config.json is not a JUMP-HTTP configuration.'
    }
    $schemaVersion = Get-RequiredInt -Object $config -Name 'schemaVersion' -Minimum 1 -Maximum 1

    $hostValue = (Get-RequiredString -Object $config -Name 'host').Trim()
    $ipAddress = $null
    if (-not [System.Net.IPAddress]::TryParse($hostValue, [ref]$ipAddress)) {
        throw 'config.json field host must be an IP literal.'
    }
    if ($ipAddress.Equals([System.Net.IPAddress]::Any) -or
        $ipAddress.Equals([System.Net.IPAddress]::IPv6Any)) {
        throw 'config.json must not bind an unspecified (wildcard) address.'
    }
    $port = Get-RequiredInt -Object $config -Name 'port' -Minimum 1024 -Maximum 65535

    $mcpPath = Get-RequiredString -Object $config -Name 'path'
    if ($mcpPath.Length -gt 128 -or
        $mcpPath -notmatch '^/[A-Za-z0-9._~-]+(?:/[A-Za-z0-9._~-]+)*$' -or
        $mcpPath.Contains('..') -or
        $mcpPath -eq '/health' -or $mcpPath -eq '/ready') {
        throw 'config.json field path is not a safe absolute MCP path.'
    }
    $maxSessions = Get-RequiredInt -Object $config -Name 'maxSessions' -Minimum 1 -Maximum 64
    $sessionTimeout = Get-RequiredInt -Object $config -Name 'sessionTimeoutSeconds' -Minimum 1 -Maximum 86400

    $profileRaw = Get-RequiredString -Object $config -Name 'profile'
    $profile = $profileRaw.Trim().ToLowerInvariant()
    if ($profile -notin @('observe', 'supervised', 'autonomous')) {
        throw 'config.json field profile must be observe, supervised, or autonomous.'
    }

    $allowedOps = ''
    $allowedRaw = Get-JsonProperty -Object $config -Name 'allowedOps'
    if ($null -ne $allowedRaw) {
        if ($allowedRaw -isnot [string]) {
            throw 'config.json field allowedOps must be a string when present.'
        }
        $tokens = @($allowedRaw -split '[\s,]+' | Where-Object { $_.Length -gt 0 })
        $seen = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::Ordinal)
        foreach ($token in $tokens) {
            if (-not ($script:KnownOps -ccontains $token)) {
                throw 'config.json field allowedOps contains an unknown operation.'
            }
            [void]$seen.Add($token)
        }
        $allowedOps = (@($seen | Sort-Object) -join ',')
    }

    $binaryHash = Get-RequiredString -Object $config -Name 'binarySha256'
    if ($binaryHash -notmatch '^[0-9a-f]{64}$') {
        throw 'config.json field binarySha256 must be 64 lowercase hex characters.'
    }

    return [pscustomobject]@{
        SchemaVersion   = $schemaVersion
        Host            = $hostValue
        Port            = $port
        Path            = $mcpPath
        MaxSessions     = $maxSessions
        SessionTimeout  = $sessionTimeout
        Profile         = $profile
        AllowedOps      = $allowedOps
        BinarySha256    = $binaryHash
    }
}

function Rotate-PrivateLogFile {
    param([Parameter(Mandatory = $true)][string]$Path)
    $paths = @($Path, ($Path + '.1'), ($Path + '.2'))
    foreach ($candidate in $paths) {
        if ([System.IO.Directory]::Exists($candidate)) {
            throw ("Log path is a directory: '{0}'." -f $candidate)
        }
        if (Test-IsReparsePoint -Path $candidate) {
            throw ("Refusing a reparse-point log path: '{0}'." -f $candidate)
        }
    }
    $oldTwo = $Path + '.2'
    $oldOne = $Path + '.1'
    if ([System.IO.File]::Exists($oldTwo)) {
        [System.IO.File]::Delete($oldTwo)
    }
    if ([System.IO.File]::Exists($oldOne)) {
        [System.IO.File]::Move($oldOne, $oldTwo)
    }
    if ([System.IO.File]::Exists($Path)) {
        [System.IO.File]::Move($Path, $oldOne)
    }
    [System.IO.File]::WriteAllText($Path, '', $script:Utf8NoBom)
    Set-PrivateFileAcl -Path $Path
    # Keep rotated copies private too.
    foreach ($candidate in @($oldOne, $oldTwo)) {
        if ([System.IO.File]::Exists($candidate)) {
            Set-PrivateFileAcl -Path $candidate
        }
    }
}

function Append-LauncherLog {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Message
    )
    if ([System.IO.Directory]::Exists($Path) -or (Test-IsReparsePoint -Path $Path)) {
        throw ("Unsafe launcher log path: '{0}'." -f $Path)
    }
    if (-not [System.IO.File]::Exists($Path)) {
        [System.IO.File]::WriteAllText($Path, '', $script:Utf8NoBom)
        Set-PrivateFileAcl -Path $Path
    }
    $singleLine = ($Message -replace '[\r\n]+', ' ')
    $line = '[{0}] {1}{2}' -f [DateTime]::UtcNow.ToString('o'), $singleLine, [Environment]::NewLine
    [System.IO.File]::AppendAllText($Path, $line, $script:Utf8NoBom)
}

function Get-VerifiedServerPid {
    param([Parameter(Mandatory = $true)][string]$Root)
    $runDir = Join-Path $Root 'run'
    if (-not [System.IO.Directory]::Exists($runDir)) { return $null }
    if (Test-IsReparsePoint -Path $runDir) {
        throw ("Refusing reparse-point run directory: '{0}'." -f $runDir)
    }
    $pidPath = Join-Path $runDir 'server.pid'
    if (-not [System.IO.File]::Exists($pidPath)) { return $null }
    $raw = (Read-BoundedTextFile -Path $pidPath -MaxBytes 32).Trim()
    if ($raw -notmatch '^[0-9]{1,7}$') { return $null }
    $serverPid = [int]$raw
    $process = Get-Process -Id $serverPid -ErrorAction SilentlyContinue
    if ($null -eq $process) { return $null }
    try {
        $processPath = Get-NormalizedPath $process.Path
        $expectedExe = Get-NormalizedPath (Join-Path $Root 'jump.exe')
        if ([string]::Equals($processPath, $expectedExe, [System.StringComparison]::OrdinalIgnoreCase)) {
            return $serverPid
        }
    }
    catch {
        return $null
    }
    return $null
}

function Format-HttpEndpoint {
    param([Parameter(Mandatory = $true)]$Config)
    $hostPart = $Config.Host
    if ($hostPart.Contains(':')) { $hostPart = '[' + $hostPart + ']' }
    return ('http://{0}:{1}{2}' -f $hostPart, $Config.Port, $Config.Path)
}

if (-not $TaskMode) {
    $root = Get-ExpectedInstallRoot
    if (-not [System.IO.Directory]::Exists($root) -or (Test-IsReparsePoint -Path $root)) {
        Write-Host 'JUMP HTTP is not installed. Run scripts\http\install.ps1 first.' -ForegroundColor Red
        exit 1
    }
    $configPath = Join-Path $root 'config.json'
    if (-not [System.IO.File]::Exists($configPath) -or (Test-IsReparsePoint -Path $configPath)) {
        Write-Host ("JUMP HTTP config.json is missing or unsafe: '{0}'." -f $configPath) -ForegroundColor Red
        exit 1
    }
    $task = Get-ScheduledTask -TaskName $script:TaskName -TaskPath $script:TaskPath -ErrorAction SilentlyContinue
    if ($null -eq $task) {
        Write-Host 'JUMP HTTP is not installed (Scheduled Task JUMP-HTTP is missing). Run install.ps1 first.' -ForegroundColor Red
        exit 1
    }
    try {
        $config = Read-HttpConfig -Path $configPath
        if ([string]$task.State -eq 'Disabled') {
            Enable-ScheduledTask -TaskName $script:TaskName -TaskPath $script:TaskPath | Out-Null
            $task = Get-ScheduledTask -TaskName $script:TaskName -TaskPath $script:TaskPath
        }
        $runningPid = Get-VerifiedServerPid -Root $root
        if ($null -ne $runningPid) {
            Write-Host ("JUMP HTTP is already running (PID {0}): {1}" -f $runningPid, (Format-HttpEndpoint -Config $config))
            exit 0
        }
        if ([string]$task.State -ne 'Running') {
            Start-ScheduledTask -TaskName $script:TaskName -TaskPath $script:TaskPath
        }
        $deadline = [DateTime]::UtcNow.AddSeconds(20)
        $startedPid = $null
        while ([DateTime]::UtcNow -lt $deadline) {
            $candidatePid = Get-VerifiedServerPid -Root $root
            if ($null -ne $candidatePid) {
                Start-Sleep -Milliseconds 600
                $recheckPid = Get-VerifiedServerPid -Root $root
                if ($null -ne $recheckPid -and $recheckPid -eq $candidatePid) {
                    $startedPid = $recheckPid
                    break
                }
            }
            Start-Sleep -Milliseconds 300
        }
        if ($null -eq $startedPid) {
            Write-Host ("JUMP HTTP did not stay running. Check the Scheduled Task and logs under '{0}'." -f (Join-Path $root 'logs')) -ForegroundColor Red
            exit 1
        }
        Write-Host ("JUMP HTTP started (PID {0}): {1}" -f $startedPid, (Format-HttpEndpoint -Config $config))
        Write-Host 'Use the ACL-protected token file with the Authorization: Bearer header; the token is not printed.'
        exit 0
    }
    catch {
        Write-Host ("JUMP HTTP start failed: {0}" -f $_.Exception.Message) -ForegroundColor Red
        exit 1
    }
}

# Task Scheduler / service-supervisor mode.
$root = $null
$runDir = $null
$logPath = $null
$mutex = $null
$holdsMutex = $false
$serverProcess = $null
$token = $null
$previousEnvCaptured = $false
$savedEnv = @{}
$exitCode = 0

try {
    $root = Get-ExpectedInstallRoot
    $localAppData = Get-LocalAppDataPath
    $base = Join-Path $localAppData 'JUMP'
    if (-not [System.IO.Directory]::Exists($root)) {
        throw ("JUMP HTTP install directory is missing: '{0}'." -f $root)
    }
    if ([System.IO.File]::Exists($root) -or (Test-IsReparsePoint -Path $root)) {
        throw ("JUMP HTTP install directory is unsafe: '{0}'." -f $root)
    }
    if ([System.IO.Directory]::Exists($base) -and (Test-IsReparsePoint -Path $base)) {
        throw ("Refusing JUMP base directory that is a reparse point: '{0}'." -f $base)
    }
    if (-not [string]::Equals((Get-NormalizedPath $PSScriptRoot), $root, [System.StringComparison]::OrdinalIgnoreCase)) {
        throw 'Installed start.ps1 must be launched from its installed directory.'
    }
    Set-PrivateDirectoryAcl -Path $root
    $secretsDir = Join-Path $root 'secrets'
    $logsDir = Join-Path $root 'logs'
    $runDir = Join-Path $root 'run'
    Initialize-PrivateDirectory -Path $secretsDir
    Initialize-PrivateDirectory -Path $logsDir
    Initialize-PrivateDirectory -Path $runDir

    $rootHash = [System.Security.Cryptography.SHA256]::Create()
    try {
        $hashBytes = $rootHash.ComputeHash($script:Utf8NoBom.GetBytes($root.ToLowerInvariant()))
    }
    finally {
        $rootHash.Dispose()
    }
    $hashHex = -join ($hashBytes | ForEach-Object { $_.ToString('x2') })
    $mutexName = 'Local\JUMP-HTTP-Server-' + $hashHex.Substring(0, 16)
    $createdNew = $false
    $mutex = New-Object System.Threading.Mutex($false, $mutexName, [ref]$createdNew)
    try {
        $holdsMutex = $mutex.WaitOne(0)
    }
    catch [System.Threading.AbandonedMutexException] {
        $holdsMutex = $true
    }
    $logPath = Join-Path $logsDir 'launcher.log'
    if (-not $holdsMutex) {
        try {
            Append-LauncherLog -Path $logPath -Message 'another launcher already owns this installation; exiting without starting a duplicate server.'
        }
        catch { }
        exit 0
    }

    foreach ($logName in $script:LogFiles) {
        Rotate-PrivateLogFile -Path (Join-Path $logsDir $logName)
    }
    Append-LauncherLog -Path $logPath -Message 'launcher starting'

    $configPath = Join-Path $root 'config.json'
    if (-not [System.IO.File]::Exists($configPath) -or (Test-IsReparsePoint -Path $configPath)) {
        throw 'config.json is missing or unsafe.'
    }
    Set-PrivateFileAcl -Path $configPath
    $config = Read-HttpConfig -Path $configPath

    $binary = Join-Path $root 'jump.exe'
    if (-not [System.IO.File]::Exists($binary) -or (Test-IsReparsePoint -Path $binary)) {
        throw 'Installed jump.exe is missing or unsafe.'
    }
    Set-PrivateFileAcl -Path $binary
    if ((Get-Sha256Lower -Path $binary) -ne $config.BinarySha256) {
        throw 'Installed jump.exe does not match config.json binarySha256; refusing to start.'
    }

    $tokenPath = Join-Path $secretsDir 'http-token'
    if (-not [System.IO.File]::Exists($tokenPath) -or (Test-IsReparsePoint -Path $tokenPath)) {
        throw 'HTTP token file is missing or unsafe.'
    }
    Set-PrivateFileAcl -Path $tokenPath
    $tokenRaw = Read-BoundedTextFile -Path $tokenPath -MaxBytes 1024
    if ($tokenRaw -notmatch '^[A-Za-z0-9_-]{32,256}$') {
        throw 'HTTP token file is malformed; reinstall or repair the protected token file.'
    }
    $token = $tokenRaw

    foreach ($name in $script:EnvNames) {
        $savedEnv[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
    }
    $previousEnvCaptured = $true
    [Environment]::SetEnvironmentVariable('JUMP_TRANSPORT', 'http', 'Process')
    [Environment]::SetEnvironmentVariable('JUMP_HTTP_HOST', $config.Host, 'Process')
    [Environment]::SetEnvironmentVariable('JUMP_HTTP_PORT', [string]$config.Port, 'Process')
    [Environment]::SetEnvironmentVariable('JUMP_HTTP_PATH', $config.Path, 'Process')
    [Environment]::SetEnvironmentVariable('JUMP_HTTP_MAX_SESSIONS', [string]$config.MaxSessions, 'Process')
    [Environment]::SetEnvironmentVariable('JUMP_HTTP_SESSION_TIMEOUT', [string]$config.SessionTimeout, 'Process')
    [Environment]::SetEnvironmentVariable('JUMP_HTTP_TOKEN', $token, 'Process')
    [Environment]::SetEnvironmentVariable('JUMP_PROFILE', $config.Profile, 'Process')
    if ([string]::IsNullOrEmpty($config.AllowedOps)) {
        [Environment]::SetEnvironmentVariable('JUMP_ALLOWED_OPS', $null, 'Process')
    }
    else {
        [Environment]::SetEnvironmentVariable('JUMP_ALLOWED_OPS', $config.AllowedOps, 'Process')
    }

    $arguments = @(
        'mcp',
        '--transport', 'http',
        '--host', $config.Host,
        '--port', [string]$config.Port,
        '--path', $config.Path,
        '--max-sessions', [string]$config.MaxSessions,
        '--session-timeout', [string]$config.SessionTimeout
    )
    $stdoutPath = Join-Path $logsDir 'server.stdout.log'
    $stderrPath = Join-Path $logsDir 'server.stderr.log'
    $serverProcess = Start-Process -FilePath $binary -ArgumentList $arguments -WorkingDirectory $root `
        -RedirectStandardOutput $stdoutPath -RedirectStandardError $stderrPath -WindowStyle Hidden -PassThru
    if ($null -eq $serverProcess) {
        throw 'Start-Process did not return a server process.'
    }
    Write-PrivateTextFile -Path (Join-Path $runDir 'server.pid') -Text ([string]$serverProcess.Id)
    Write-PrivateTextFile -Path (Join-Path $runDir 'launcher.pid') -Text ([string]$PID)
    Append-LauncherLog -Path $logPath -Message ("server started pid={0} endpoint={1} maxSessions={2} sessionTimeout={3} profile={4}" -f `
        $serverProcess.Id, (Format-HttpEndpoint -Config $config), $config.MaxSessions, $config.SessionTimeout, $config.Profile)

    $serverProcess.WaitForExit()
    $childExit = $serverProcess.ExitCode
    Append-LauncherLog -Path $logPath -Message ("server exited code={0}" -f $childExit)
    # Any exit while the task is enabled is treated as a failure so Task Scheduler
    # applies its restart-on-failure policy. stop.ps1 disables the task first.
    if ($childExit -eq 0) { $exitCode = 1 } else { $exitCode = [int]$childExit }
}
catch {
    $message = $_.Exception.Message
    if ($null -ne $logPath -and [System.IO.Directory]::Exists((Split-Path -Parent $logPath))) {
        try { Append-LauncherLog -Path $logPath -Message ("start failure: {0}" -f $message) } catch { }
    }
    Write-Host ("JUMP HTTP start failed: {0}" -f $message) -ForegroundColor Red
    $exitCode = 2
}
finally {
    if ($previousEnvCaptured) {
        foreach ($name in $script:EnvNames) {
            [Environment]::SetEnvironmentVariable($name, $savedEnv[$name], 'Process')
        }
    }
    $token = $null
    if ($null -ne $serverProcess -and $null -ne $runDir) {
        try {
            $serverPidPath = Join-Path $runDir 'server.pid'
            if ([System.IO.File]::Exists($serverPidPath) -and -not (Test-IsReparsePoint -Path $serverPidPath)) {
                if ([System.IO.File]::ReadAllText($serverPidPath, $script:Utf8NoBom) -eq [string]$serverProcess.Id) {
                    [System.IO.File]::Delete($serverPidPath)
                }
            }
            $launcherPidPath = Join-Path $runDir 'launcher.pid'
            if ([System.IO.File]::Exists($launcherPidPath) -and -not (Test-IsReparsePoint -Path $launcherPidPath)) {
                if ([System.IO.File]::ReadAllText($launcherPidPath, $script:Utf8NoBom) -eq [string]$PID) {
                    [System.IO.File]::Delete($launcherPidPath)
                }
            }
        }
        catch { }
    }
    if ($null -ne $logPath -and [System.IO.File]::Exists($logPath) -and -not (Test-IsReparsePoint -Path $logPath)) {
        try { Append-LauncherLog -Path $logPath -Message ("launcher exit code={0}" -f $exitCode) } catch { }
    }
    if ($holdsMutex -and $null -ne $mutex) {
        try { $mutex.ReleaseMutex() } catch { }
    }
    if ($null -ne $mutex) {
        $mutex.Dispose()
    }
}

exit $exitCode
