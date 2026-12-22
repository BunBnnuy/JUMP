#requires -Version 5.1
# Isolated Windows PowerShell 5.1 lifecycle test for scripts/http/*.ps1.
# Uses a temporary LOCALAPPDATA tree and mocked ScheduledTasks cmdlets (see
# mock-scheduler-runner.ps1). No real Scheduled Task, firewall rule, shared
# %LOCALAPPDATA%\JUMP data, or user installation is modified.
param(
    [string]$RepoRoot = '',
    [string]$JumpExe = ''
)
$ErrorActionPreference = 'Stop'
if ([string]::IsNullOrWhiteSpace($RepoRoot)) {
    $here = Split-Path -Parent $PSScriptRoot
    $RepoRoot = Split-Path -Parent $here
}
$RepoRoot = (Resolve-Path -LiteralPath $RepoRoot).Path
$httpScripts = Join-Path $RepoRoot 'scripts\http'
if ([string]::IsNullOrWhiteSpace($JumpExe)) {
    $JumpExe = Join-Path $RepoRoot 'target\debug\jump.exe'
}
$JumpExe = (Resolve-Path -LiteralPath $JumpExe).Path
$runner = Join-Path $PSScriptRoot 'mock-scheduler-runner.ps1'

$script:Passed = 0
$script:Failed = 0
$script:Failures = New-Object System.Collections.ArrayList

function Assert-True {
    param([bool]$Condition, [string]$Message)
    if (-not $Condition) { throw $Message }
}
function New-X64StubExecutable {
    param([string]$Path, [string]$TypeDefinition)
    $csc = Join-Path $env:SystemRoot 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
    Assert-True ([System.IO.File]::Exists($csc)) ("x64 C# compiler not found: {0}" -f $csc)
    $source = $Path + '.cs'
    [System.IO.File]::WriteAllText($source, $TypeDefinition, (New-Object System.Text.UTF8Encoding($false)))
    try {
        $psi = New-Object System.Diagnostics.ProcessStartInfo
        $psi.FileName = $csc
        $psi.Arguments = '/nologo /noconfig /platform:x64 /target:exe /optimize- /out:"' + $Path + '" "' + $source + '"'
        $psi.UseShellExecute = $false
        $psi.RedirectStandardOutput = $true
        $psi.RedirectStandardError = $true
        $psi.CreateNoWindow = $true
        $p = [System.Diagnostics.Process]::Start($psi)
        $outTask = $p.StandardOutput.ReadToEndAsync()
        $errTask = $p.StandardError.ReadToEndAsync()
        $p.WaitForExit()
        $compilerOutput = (([string]$outTask.Result) + "`n" + ([string]$errTask.Result)).Trim()
        Assert-True ($p.ExitCode -eq 0) ("csc x64 failed ({0}): {1}" -f $p.ExitCode, $compilerOutput)
    }
    finally {
        if ([System.IO.File]::Exists($source)) { Remove-Item -LiteralPath $source -Force -ErrorAction SilentlyContinue }
    }
    Assert-True ([System.IO.File]::Exists($Path)) 'x64 stub executable was not produced'
    $stream = $null
    $reader = $null
    try {
        $stream = [System.IO.File]::Open($Path, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::Read)
        $reader = New-Object System.IO.BinaryReader($stream)
        Assert-True ($reader.ReadUInt16() -eq 0x5A4D) 'stub missing MZ header'
        $stream.Position = 0x3C
        $peOffset = $reader.ReadInt32()
        Assert-True ($peOffset -ge 64 -and $peOffset -le ($stream.Length - 24)) 'stub has invalid PE header offset'
        $stream.Position = $peOffset
        Assert-True ($reader.ReadUInt32() -eq 0x00004550) 'stub missing PE signature'
        $machine = $reader.ReadUInt16()
        Assert-True ($machine -eq 0x8664) ('stub is not PE x64 (machine=0x{0:X4})' -f $machine)
    }
    finally {
        if ($null -ne $reader) { $reader.Dispose() }
        elseif ($null -ne $stream) { $stream.Dispose() }
    }
}
function Check {
    param([string]$Name, [scriptblock]$Body)
    try {
        $detail = & $Body
        $script:Passed++
        Write-Output ("[PASS] installer-mock: {0} - {1}" -f $Name, $detail)
    }
    catch {
        $script:Failed++
        $msg = $_.Exception.Message
        [void]$script:Failures.Add(("{0} -> {1}" -f $Name, $msg))
        Write-Output ("[FAIL] installer-mock: {0} - {1}" -f $Name, $msg)
    }
}

$realLocalAppData = $env:LOCALAPPDATA
$savedEnv = @{}
foreach ($name in @(
    'JUMP_TRANSPORT', 'JUMP_HTTP_HOST', 'JUMP_HTTP_PORT', 'JUMP_HTTP_PATH',
    'JUMP_HTTP_MAX_SESSIONS', 'JUMP_HTTP_SESSION_TIMEOUT', 'JUMP_HTTP_TOKEN',
    'JUMP_PROFILE', 'JUMP_ALLOWED_OPS', 'JUMP_MOCK_STATE', 'JUMP_MOCK_SCRIPT', 'JUMP_MOCK_ARGS'
)) {
    $savedEnv[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
}
$tempRoot = Join-Path ([System.IO.Path]::GetTempPath()) ('jump-installer-mock-' + [Guid]::NewGuid().ToString('N'))
$fakeLocal = Join-Path $tempRoot 'LocalAppData'
$json = New-Object System.Text.UTF8Encoding($false)

function Invoke-JumpLifecycle {
    param([string]$ScriptName, [hashtable]$Params = @{})
    $env:JUMP_MOCK_STATE = $script:StatePath
    $env:JUMP_MOCK_SCRIPT = Join-Path $httpScripts $ScriptName
    $env:JUMP_MOCK_ARGS = ConvertTo-Json -InputObject $Params -Compress
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $psi.Arguments = '-NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' + $runner + '"'
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $p = [System.Diagnostics.Process]::Start($psi)
    $outTask = $p.StandardOutput.ReadToEndAsync()
    $errTask = $p.StandardError.ReadToEndAsync()
    $p.WaitForExit()
    return [pscustomobject]@{
        ExitCode = $p.ExitCode
        Output = [string]$outTask.Result
        Error = [string]$errTask.Result
    }
}

function Get-FreeLoopbackPort {
    $listener = New-Object System.Net.Sockets.TcpListener([System.Net.IPAddress]::Loopback, 0)
    $listener.Start()
    try {
        return ([System.Net.IPEndPoint]$listener.LocalEndpoint).Port
    }
    finally { $listener.Stop() }
}

function Test-LoopbackPortOpen {
    param([int]$Port)
    $client = New-Object System.Net.Sockets.TcpClient
    try {
        $iar = $client.BeginConnect('127.0.0.1', $Port, $null, $null)
        if (-not $iar.AsyncWaitHandle.WaitOne(300)) { return $false }
        $client.EndConnect($iar)
        return $true
    }
    catch { return $false }
    finally { $client.Close() }
}

function Wait-PortState {
    param([int]$Port, [bool]$Open, [int]$TimeoutSeconds = 8)
    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    while ([DateTime]::UtcNow -lt $deadline) {
        if ((Test-LoopbackPortOpen -Port $Port) -eq $Open) { return $true }
        Start-Sleep -Milliseconds 100
    }
    return $false
}

function Invoke-LoopbackHttp {
    param(
        [int]$Port, [string]$Method, [string]$Path,
        [hashtable]$Headers = @{}, [string]$Body = $null,
        [string]$Accept = $null, [string]$ContentType = $null
    )
    $url = 'http://127.0.0.1:{0}{1}' -f $Port, $Path
    $req = [System.Net.HttpWebRequest]::Create($url)
    $req.Method = $Method
    $req.Timeout = 12000
    if (-not [string]::IsNullOrEmpty($Accept)) { $req.Accept = $Accept }
    if (-not [string]::IsNullOrEmpty($ContentType)) { $req.ContentType = $ContentType }
    foreach ($key in $Headers.Keys) { $req.Headers.Add($key, [string]$Headers[$key]) }
    if (-not [string]::IsNullOrEmpty($Body)) {
        $bytes = [System.Text.Encoding]::UTF8.GetBytes($Body)
        $req.Method = $Method
        $req.ContentLength = $bytes.Length
        $stream = $req.GetRequestStream()
        try { $stream.Write($bytes, 0, $bytes.Length) } finally { $stream.Dispose() }
    }
    $resp = $null
    try {
        $resp = $req.GetResponse()
    }
    catch [System.Net.WebException] {
        $resp = $_.Exception.Response
        if ($null -eq $resp) { throw }
    }
    try {
        $status = [int]$resp.StatusCode
        $sessionId = $resp.Headers['Mcp-Session-Id']
        $www = $resp.Headers['WWW-Authenticate']
        $retry = $resp.Headers['Retry-After']
        $contentTypeHeader = $resp.ContentType
        $reader = New-Object System.IO.StreamReader($resp.GetResponseStream(), [System.Text.Encoding]::UTF8)
        try { $text = $reader.ReadToEnd() } finally { $reader.Dispose() }
    }
    finally { $resp.Close() }
    return [pscustomobject]@{
        Status = $status; Body = $text; SessionId = $sessionId; ContentType = $contentTypeHeader
        WwwAuthenticate = $www; RetryAfter = $retry
    }
}

function Read-TextFileSafe {
    param([string]$Path)
    if (-not [System.IO.File]::Exists($Path)) { return '' }
    $stream = $null
    $reader = $null
    try {
        $stream = New-Object System.IO.FileStream($Path, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, ([System.IO.FileShare]::ReadWrite -bor [System.IO.FileShare]::Delete))
        $reader = New-Object System.IO.StreamReader($stream, [System.Text.Encoding]::UTF8)
        return $reader.ReadToEnd()
    }
    finally {
        if ($null -ne $reader) { $reader.Dispose() }
        elseif ($null -ne $stream) { $stream.Dispose() }
    }
}

function Assert-PrivateAcl {
    param([string]$Path)
    $item = Get-Item -LiteralPath $Path -Force
    $acl = Get-Acl -LiteralPath $Path
    $sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    $rules = @($acl.Access | Where-Object { $_.AccessControlType -eq 'Allow' })
    Assert-True ([bool]$acl.AreAccessRulesProtected) ("ACL inheritance not disabled for {0}" -f $item.Name)
    Assert-True ($rules.Count -eq 1) ("expected 1 allow ACE for {0}, got {1}" -f $item.Name, $rules.Count)
    $ruleSid = $rules[0].IdentityReference
    if ($ruleSid -isnot [System.Security.Principal.SecurityIdentifier]) {
        $ruleSid = $ruleSid.Translate([System.Security.Principal.SecurityIdentifier])
    }
    Assert-True ($ruleSid.Value -eq $sid) ("ACL principal mismatch for {0}" -f $item.Name)
    return $item.Name
}

function Stop-OwnedInstallProcesses {
    param([string]$Root)
    if (-not [System.IO.Directory]::Exists($Root)) { return }
    $expectedExe = [System.IO.Path]::GetFullPath((Join-Path $Root 'jump.exe'))
    try {
        foreach ($proc in @(Get-CimInstance Win32_Process -Filter "Name = 'jump.exe'" -ErrorAction SilentlyContinue)) {
            if ([string]::Equals([string]$proc.ExecutablePath, $expectedExe, [System.StringComparison]::OrdinalIgnoreCase)) {
                Stop-Process -Id ([int]$proc.ProcessId) -Force -ErrorAction SilentlyContinue
            }
        }
    } catch { }
    try {
        $startPath = [System.IO.Path]::GetFullPath((Join-Path $Root 'start.ps1'))
        foreach ($proc in @(Get-CimInstance Win32_Process -Filter "Name = 'powershell.exe'" -ErrorAction SilentlyContinue)) {
            $cmd = [string]$proc.CommandLine
            if ($cmd.IndexOf($startPath, [System.StringComparison]::OrdinalIgnoreCase) -ge 0 -and
                $cmd.IndexOf('-TaskMode', [System.StringComparison]::OrdinalIgnoreCase) -ge 0) {
                Stop-Process -Id ([int]$proc.ProcessId) -Force -ErrorAction SilentlyContinue
            }
        }
    } catch { }
    Start-Sleep -Milliseconds 300
}

$realTaskBefore = Get-ScheduledTask -TaskName 'JUMP-HTTP' -TaskPath '\' -ErrorAction SilentlyContinue
$realHttpBefore = Test-Path -LiteralPath (Join-Path $realLocalAppData 'JUMP\http')

try {
    [void][System.IO.Directory]::CreateDirectory($fakeLocal)
    $sharedJump = Join-Path $fakeLocal 'JUMP'
    [void][System.IO.Directory]::CreateDirectory($sharedJump)
    $sentinelCache = Join-Path $sharedJump 'apps-cache.json'
    $sentinelOther = Join-Path $sharedJump 'other-version.txt'
    [System.IO.File]::WriteAllText($sentinelCache, '{"sentinel":"keep-cache"}', $json)
    [System.IO.File]::WriteAllText($sentinelOther, 'keep-other-version', $json)
    $env:LOCALAPPDATA = $fakeLocal
    foreach ($name in @(
        'JUMP_TRANSPORT', 'JUMP_HTTP_HOST', 'JUMP_HTTP_PORT', 'JUMP_HTTP_PATH',
        'JUMP_HTTP_MAX_SESSIONS', 'JUMP_HTTP_SESSION_TIMEOUT', 'JUMP_HTTP_TOKEN',
        'JUMP_PROFILE', 'JUMP_ALLOWED_OPS'
    )) { [Environment]::SetEnvironmentVariable($name, $null, 'Process') }

    $script:StatePath = Join-Path $tempRoot 'mock-task.json'
    $installRoot = Join-Path $sharedJump 'http'

    Check 'PowerShell 5.1 parser: 4 scripts have 0 syntax errors' {
        foreach ($file in @('install.ps1', 'start.ps1', 'stop.ps1', 'uninstall.ps1')) {
            $tokens = $null
            $errors = $null
            [void][System.Management.Automation.Language.Parser]::ParseFile((Join-Path $httpScripts $file), [ref]$tokens, [ref]$errors)
            Assert-True ($errors.Count -eq 0) ("{0} has {1} parse errors" -f $file, $errors.Count)
        }
        $selfErrors = 0
        foreach ($f in @('installer-mock.ps1', 'mock-scheduler-runner.ps1')) {
            $tokens = $null; $errors = $null
            [void][System.Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot $f), [ref]$tokens, [ref]$errors)
            $selfErrors += $errors.Count
        }
        Assert-True ($selfErrors -eq 0) ("test scripts parse errors: {0}" -f $selfErrors)
        return 'install/start/stop/uninstall + mock runner parse clean'
    }

    Check 'static audit: scripts do not invoke firewall, netsh, or persistent environment commands' {
        $all = ''
        foreach ($file in @('install.ps1', 'start.ps1', 'stop.ps1', 'uninstall.ps1')) {
            $all += (Read-TextFileSafe (Join-Path $httpScripts $file)) + "`n"
        }
        foreach ($pattern in @('NetFirewall', 'Set-NetFirewallRule', 'New-NetFirewallRule', 'netsh ', 'SetEnvironmentVariable\([^\)]*''User''', 'SetEnvironmentVariable\([^\)]*''Machine''', 'setx ')) {
            Assert-True (-not ($all -match $pattern)) ("unexpected pattern in scripts: {0}" -f $pattern)
        }
        return 'no firewall/netsh/user/machine env writes'
    }

    Check 'invalid bind addresses and paths rejected before files/task creation' {
        $port = Get-FreeLoopbackPort
        $r1 = Invoke-JumpLifecycle 'install.ps1' @{ Executable = $JumpExe; Port = $port; BindAddress = '0.0.0.0' }
        Assert-True ($r1.ExitCode -ne 0) 'wildcard bind accepted'
        Assert-True (($r1.Output + $r1.Error) -match 'wildcard address') 'wildcard message missing'
        $r2 = Invoke-JumpLifecycle 'install.ps1' @{ Executable = $JumpExe; Port = $port; BindAddress = '192.0.2.10' }
        Assert-True ($r2.ExitCode -ne 0) 'non-loopback without opt-in accepted'
        Assert-True (($r2.Output + $r2.Error) -match 'AllowNonLoopback') 'opt-in message missing'
        $r3 = Invoke-JumpLifecycle 'install.ps1' @{ Executable = $JumpExe; Port = $port; Path = '/ready' }
        Assert-True ($r3.ExitCode -ne 0) 'reserved path accepted'
        Assert-True (-not (Test-Path -LiteralPath $installRoot)) 'install folder was created on rejected config'
        Assert-True (-not (Test-Path -LiteralPath $script:StatePath)) 'mock task was registered on rejected config'
        return 'wildcard, non-loopback w/o flag, reserved path -> exit nonzero; no files/task'
    }

    Check 'rollback when executable exits immediately (invalid HTTP CLI contract)' {
        $badExe = Join-Path $tempRoot 'bad-jump.exe'
        New-X64StubExecutable -Path $badExe -TypeDefinition 'public class JumpBadStub { public static int Main(string[] args) { System.Threading.Thread.Sleep(30); return 3; } }'
        $port = Get-FreeLoopbackPort
        try {
            $r = Invoke-JumpLifecycle 'install.ps1' @{ Executable = $badExe; Port = $port }
            Assert-True ($r.ExitCode -ne 0) ("install with stub executable exited {0}" -f $r.ExitCode)
            $combined = $r.Output + "`n" + $r.Error
            Assert-True ($combined -match 'rolled back') ("rollback message missing: {0}" -f $combined.Substring(0, [Math]::Min(200, $combined.Length)))
            Assert-True ($combined -notmatch 'Rollback was incomplete') 'verified rollback unexpectedly reported incomplete'
            Assert-True (-not (Test-Path -LiteralPath $installRoot)) 'install folder remained after rollback'
            Assert-True (-not (Test-Path -LiteralPath $script:StatePath)) 'mock task remained after rollback'
            Assert-True (-not (Get-CimInstance Win32_Process -Filter "Name = 'powershell.exe'" | Where-Object { $_.CommandLine -and $_.CommandLine.IndexOf((Join-Path $installRoot 'start.ps1'), [System.StringComparison]::OrdinalIgnoreCase) -ge 0 })) 'launcher still running after rollback'
            return ("exit {0}; rollback removed task/files; stub process not left running" -f $r.ExitCode)
        }
        finally {
            Stop-OwnedInstallProcesses -Root $installRoot
            if (Test-Path -LiteralPath $installRoot) { Remove-Item -LiteralPath $installRoot -Recurse -Force -ErrorAction SilentlyContinue }
            if (Test-Path -LiteralPath $script:StatePath) { Remove-Item -LiteralPath $script:StatePath -Force -ErrorAction SilentlyContinue }
        }
    }

    Check 'rollback when process stays alive but /health never answers (real bounded HTTP probe)' {
        $liveExe = Join-Path $tempRoot 'live-no-http-jump.exe'
        New-X64StubExecutable -Path $liveExe -TypeDefinition 'public class JumpLiveNoHttpStub { public static int Main(string[] args) { System.Threading.Thread.Sleep(60000); return 0; } }'
        $port = Get-FreeLoopbackPort
        try {
            $probe = [System.Diagnostics.Stopwatch]::StartNew()
            $r = Invoke-JumpLifecycle 'install.ps1' @{ Executable = $liveExe; Port = $port }
            $probe.Stop()
            Assert-True ($r.ExitCode -ne 0) ("install with non-HTTP live stub exited {0}" -f $r.ExitCode)
            $combined = $r.Output + "`n" + $r.Error
            Assert-True ($combined -notmatch 'not a valid Windows x64') ("x64 stub was rejected before health probing: {0}" -f $combined.Substring(0, [Math]::Min(240, $combined.Length)))
            Assert-True ($combined -match 'did not stay running and answer GET /health') ("health probe failure not reported: {0}" -f $combined.Substring(0, [Math]::Min(240, $combined.Length)))
            Assert-True ($probe.Elapsed.TotalSeconds -ge 20) ("health probe returned before bounded timeout ({0:N1}s)" -f $probe.Elapsed.TotalSeconds)
            Assert-True ($probe.Elapsed.TotalSeconds -le 45) ("health probe was not bounded ({0:N1}s)" -f $probe.Elapsed.TotalSeconds)
            Assert-True ($combined -match 'rolled back') 'verified rollback message missing after health probe failure'
            Assert-True ($combined -notmatch 'Rollback was incomplete') 'rollback with live non-HTTP stub reported incomplete'
            Assert-True (-not (Test-Path -LiteralPath $installRoot)) 'install folder remained after health-probe rollback'
            Assert-True (-not (Test-Path -LiteralPath $script:StatePath)) 'mock task remained after health-probe rollback'
            $ownedExe = Join-Path $installRoot 'jump.exe'
            Assert-True (-not (Get-CimInstance Win32_Process -Filter "Name = 'jump.exe'" -ErrorAction SilentlyContinue | Where-Object { $_.ExecutablePath -and [string]::Equals([string]$_.ExecutablePath, $ownedExe, [System.StringComparison]::OrdinalIgnoreCase) })) 'non-HTTP server process remained after health-probe rollback'
            Assert-True (-not (Get-CimInstance Win32_Process -Filter "Name = 'powershell.exe'" -ErrorAction SilentlyContinue | Where-Object { $_.CommandLine -and $_.CommandLine.IndexOf((Join-Path $installRoot 'start.ps1'), [System.StringComparison]::OrdinalIgnoreCase) -ge 0 })) 'launcher remained after health-probe rollback'
            return ("exit {0} after {1:N1}s; bounded /health failure triggered verified rollback and stopped live x64 stub" -f $r.ExitCode, $probe.Elapsed.TotalSeconds)
        }
        finally {
            Stop-OwnedInstallProcesses -Root $installRoot
            if (Test-Path -LiteralPath $installRoot) { Remove-Item -LiteralPath $installRoot -Recurse -Force -ErrorAction SilentlyContinue }
            if (Test-Path -LiteralPath $script:StatePath) { Remove-Item -LiteralPath $script:StatePath -Force -ErrorAction SilentlyContinue }
        }
    }

    $port = Get-FreeLoopbackPort
    $script:InstallResult = $null
    $script:Token = $null
    $script:ServerPid1 = $null
    $script:ServerPid2 = $null

    Check 'install.ps1 creates protected per-user tree, random token, config and mock task (Interactive/Limited, restart policy)' {
        $script:InstallResult = Invoke-JumpLifecycle 'install.ps1' @{
            Executable = $JumpExe; Port = $port; Path = '/mcp-test'; MaxSessions = 2; SessionTimeoutSeconds = 15; Profile = 'observe'
        }
        Assert-True ($script:InstallResult.ExitCode -eq 0) ("install exit {0}: {1} {2}" -f $script:InstallResult.ExitCode, $script:InstallResult.Output.Substring(0, [Math]::Min(500, $script:InstallResult.Output.Length)), $script:InstallResult.Error)
        Assert-True ($script:InstallResult.Output -match 'installed successfully') 'missing success message'
        foreach ($rel in @('jump.exe', 'start.ps1', 'stop.ps1', 'uninstall.ps1', 'config.json', 'install-manifest.json',
            'secrets\http-token', 'logs\launcher.log', 'logs\server.stdout.log', 'logs\server.stderr.log', 'run\server.pid', 'run\launcher.pid')) {
            Assert-True (Test-Path -LiteralPath (Join-Path $installRoot $rel) -PathType Leaf) ("missing installed file {0}" -f $rel)
        }
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $installRoot '.env'))) '.env unexpectedly present'
        $script:Token = (Read-TextFileSafe (Join-Path $installRoot 'secrets\http-token')).Trim()
        Assert-True ($script:Token -match '^[A-Za-z0-9_-]{32,256}$') 'token format unexpected'
        Assert-True ($script:Token.Length -ge 43) 'token shorter than 32 bytes base64url'
        Assert-True (-not $script:InstallResult.Output.Contains($script:Token)) 'token printed by installer'
        Assert-True (-not $script:InstallResult.Error.Contains($script:Token)) 'token in installer stderr'
        $configRaw = Read-TextFileSafe (Join-Path $installRoot 'config.json')
        Assert-True (-not $configRaw.Contains($script:Token)) 'token in config.json'
        $config = $configRaw | ConvertFrom-Json
        Assert-True ($config.host -eq '127.0.0.1' -and $config.port -eq $port -and $config.path -eq '/mcp-test') 'config endpoint mismatch'
        Assert-True ($config.maxSessions -eq 2 -and $config.sessionTimeoutSeconds -eq 15 -and $config.profile -eq 'observe') 'config limits/profile mismatch'
        Assert-True ($config.binarySha256 -eq (Get-FileHash -LiteralPath $JumpExe -Algorithm SHA256).Hash.ToLowerInvariant()) 'config binary hash mismatch'
        $manifestRaw = Read-TextFileSafe (Join-Path $installRoot 'install-manifest.json')
        Assert-True (-not $manifestRaw.Contains($script:Token)) 'token in manifest'
        $task = Read-TextFileSafe $script:StatePath | ConvertFrom-Json
        Assert-True ($task.TaskName -eq 'JUMP-HTTP' -and $task.TaskPath -eq '\' -and $task.State -eq 'Running') 'mock task identity/state'
        $user = [System.Security.Principal.WindowsIdentity]::GetCurrent().Name
        Assert-True ($task.Trigger.AtLogOn -eq $true -and $task.Trigger.User -eq $user) 'task trigger not AtLogOn current user'
        Assert-True ($task.Principal.LogonType -eq 'Interactive' -and $task.Principal.RunLevel -eq 'Limited' -and $task.Principal.UserId -eq $user) 'task principal mismatch'
        Assert-True ($task.Settings.RestartCount -eq 999 -and $task.Settings.RestartIntervalMinutes -eq 1 -and $task.Settings.ExecutionTimeLimitSeconds -eq 0 -and $task.Settings.MultipleInstances -eq 'IgnoreNew') 'task restart/limit settings mismatch'
        Assert-True ($task.Settings.AllowStartIfOnBatteries -eq $true -and $task.Settings.DontStopIfGoingOnBatteries -eq $true -and $task.Settings.StartWhenAvailable -eq $true) 'task battery/start flags mismatch'
        Assert-True ($task.Action.Argument -match [regex]::Escape((Join-Path $installRoot 'start.ps1')) -and $task.Action.Argument -match '-TaskMode') 'task action does not run installed start.ps1 -TaskMode'
        Assert-True ($task.Action.WorkingDirectory -eq $installRoot) 'task working directory mismatch'
        Assert-True (-not ($task | ConvertTo-Json -Depth 8).Contains($script:Token)) 'token in task registration'
        $stateRaw = Read-TextFileSafe $script:StatePath
        $tokenIndex = $stateRaw.IndexOf($script:Token, [System.StringComparison]::Ordinal)
        Assert-True ($tokenIndex -lt 0) ("raw task state contains token at index {0} of {1}" -f $tokenIndex, $stateRaw.Length)
        $hidden = Read-TextFileSafe (Join-Path $installRoot 'logs\launcher.log')
        $stderrLog = Read-TextFileSafe (Join-Path $installRoot 'logs\server.stderr.log')
        Assert-True ($hidden -match 'launcher starting' -and $hidden -match 'endpoint=http://127\.0\.0\.1:' -and $hidden -match 'maxSessions=2' -and $hidden -match 'sessionTimeout=15' -and $hidden -match 'profile=observe') 'launcher.log content missing lifecycle fields'
        Assert-True ($stderrLog -match ('http://127\.0\.0\.1:{0}/mcp-test' -f $port) -and $stderrLog -match 'auth: bearer') 'server.stderr.log missing listener line'
        Assert-True (-not $hidden.Contains($script:Token) -and -not $stderrLog.Contains($script:Token) -and -not (Read-TextFileSafe (Join-Path $installRoot 'logs\server.stdout.log')).Contains($script:Token)) 'token leaked into logs'
        $script:ServerPid1 = [int]((Read-TextFileSafe (Join-Path $installRoot 'run\server.pid')).Trim())
        $proc = Get-CimInstance Win32_Process -Filter ("ProcessId = {0}" -f $script:ServerPid1)
        Assert-True ($null -ne $proc -and [string]::Equals([string]$proc.ExecutablePath, (Join-Path $installRoot 'jump.exe'), [System.StringComparison]::OrdinalIgnoreCase)) 'installed server process not running from install root'
        Assert-True (-not ([string]$proc.CommandLine).Contains($script:Token)) 'token in server command line'
        foreach ($name in @('JUMP_TRANSPORT', 'JUMP_HTTP_HOST', 'JUMP_HTTP_PORT', 'JUMP_HTTP_PATH', 'JUMP_HTTP_MAX_SESSIONS', 'JUMP_HTTP_SESSION_TIMEOUT', 'JUMP_HTTP_TOKEN', 'JUMP_PROFILE', 'JUMP_ALLOWED_OPS')) {
            Assert-True ($null -eq [Environment]::GetEnvironmentVariable($name, 'User')) ("{0} written to User environment" -f $name)
            Assert-True ($null -eq [Environment]::GetEnvironmentVariable($name, 'Machine')) ("{0} written to Machine environment" -f $name)
        }
        return ("PID {0}; token length {1}; config/path/limits/profile/task verified; logs token-free" -f $script:ServerPid1, $script:Token.Length)
    }

    Check 'ACLs on install root, subdirs, secrets, config, logs, PID files and copied binaries are current-user-only and protected' {
        $checked = 0
        foreach ($rel in @('', 'secrets', 'logs', 'run', 'config.json', 'install-manifest.json',
            'secrets\http-token', 'logs\launcher.log', 'logs\server.stdout.log', 'logs\server.stderr.log',
            'run\server.pid', 'run\launcher.pid', 'jump.exe', 'start.ps1', 'stop.ps1', 'uninstall.ps1')) {
            $path = if ($rel -eq '') { $installRoot } else { Join-Path $installRoot $rel }
            [void](Assert-PrivateAcl -Path $path)
            $checked++
        }
        return ("{0} paths protected, single current-user ACE" -f $checked)
    }

    Check 'installed HTTP server serves /health, /mcp-test auth, /ready, initialize/tools/execute using token file' {
        Assert-True (Wait-PortState -Port $port -Open $true -TimeoutSeconds 8) 'installed server port not open'
        $health = Invoke-LoopbackHttp -Port $port -Method GET -Path '/health'
        Assert-True ($health.Status -eq 200 -and $health.Body -eq '{"status":"ok"}') 'health response unexpected'
        $readyNoAuth = Invoke-LoopbackHttp -Port $port -Method GET -Path '/ready'
        Assert-True ($readyNoAuth.Status -eq 401 -and $readyNoAuth.WwwAuthenticate -eq 'Bearer') 'ready without auth not 401 Bearer'
        $readyWrong = Invoke-LoopbackHttp -Port $port -Method GET -Path '/ready' -Headers @{ Authorization = 'Bearer wrong-token' }
        Assert-True ($readyWrong.Status -eq 401) 'ready with wrong token not 401'
        $readyOk = Invoke-LoopbackHttp -Port $port -Method GET -Path '/ready' -Headers @{ Authorization = "Bearer $script:Token" }
        Assert-True ($readyOk.Status -eq 200 -and $readyOk.Body -eq '{"status":"ready"}') 'ready with token not 200 ready'
        $oldPath = Invoke-LoopbackHttp -Port $port -Method GET -Path '/mcp' -Headers @{ Authorization = "Bearer $script:Token" }
        Assert-True ($oldPath.Status -eq 404) ('default /mcp should be 404, got {0}' -f $oldPath.Status)
        $initBody = '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"installer-mock-e2e","version":"1.0"}}}'
        $init = Invoke-LoopbackHttp -Port $port -Method POST -Path '/mcp-test' -Accept 'application/json, text/event-stream' -ContentType 'application/json' -Body $initBody -Headers @{ Authorization = "Bearer $script:Token" }
        Assert-True ($init.Status -eq 200 -and $init.SessionId) ('initialize status {0}' -f $init.Status)
        Assert-True ($init.Body.Contains('"name":"jump"') -and $init.Body.Contains('serverInfo')) 'initialize body missing server info'
        $sid = [string]$init.SessionId
        $note = Invoke-LoopbackHttp -Port $port -Method POST -Path '/mcp-test' -Accept 'application/json, text/event-stream' -ContentType 'application/json' -Headers @{ Authorization = "Bearer $script:Token"; 'Mcp-Session-Id' = $sid } -Body '{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}'
        Assert-True ($note.Status -eq 202) ('initialized notification status {0}' -f $note.Status)
        $helpCall = '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"help","arguments":{}}}'
        $help = Invoke-LoopbackHttp -Port $port -Method POST -Path '/mcp-test' -Accept 'application/json, text/event-stream' -ContentType 'application/json' -Headers @{ Authorization = "Bearer $script:Token"; 'Mcp-Session-Id' = $sid } -Body $helpCall
        Assert-True ($help.Status -eq 200 -and $help.Body.Contains('Effective `JUMP_PROFILE`: `observe`') -and $help.Body.Contains('Effective `JUMP_ALLOWED_OPS`: (not set)')) 'help tool policy mismatch'
        $execCall = '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"execute","arguments":{"code":"return 20 + 22;"}}}'
        $exec = Invoke-LoopbackHttp -Port $port -Method POST -Path '/mcp-test' -Accept 'application/json, text/event-stream' -ContentType 'application/json' -Headers @{ Authorization = "Bearer $script:Token"; 'Mcp-Session-Id' = $sid } -Body $execCall
        Assert-True ($exec.Status -eq 200 -and $exec.Body.Contains('42') -and -not $exec.Body.Contains($script:Token)) 'execute 42 failed or token appeared'
        $del = Invoke-LoopbackHttp -Port $port -Method DELETE -Path '/mcp-test' -Headers @{ Authorization = "Bearer $script:Token"; 'Mcp-Session-Id' = $sid }
        Assert-True ($del.Status -eq 202) ('DELETE session status {0}' -f $del.Status)
        $after = Invoke-LoopbackHttp -Port $port -Method POST -Path '/mcp-test' -Accept 'application/json, text/event-stream' -ContentType 'application/json' -Headers @{ Authorization = "Bearer $script:Token"; 'Mcp-Session-Id' = $sid } -Body '{"jsonrpc":"2.0","id":4,"method":"tools/list","params":{}}'
        Assert-True ($after.Status -eq 404) ('request after DELETE status {0}' -f $after.Status)
        return 'health 200; ready 401/200; old path 404; initialize/list/help/execute 42/DELETE 202/after 404'
    }

    Check 'start.ps1 is idempotent while running (same verified PID)' {
        $before = [int]((Read-TextFileSafe (Join-Path $installRoot 'run\server.pid')).Trim())
        $r = Invoke-JumpLifecycle 'start.ps1' @{}
        Assert-True ($r.ExitCode -eq 0) ("start exit {0}: {1}" -f $r.ExitCode, ($r.Output + $r.Error))
        Assert-True ($r.Output -match ('already running \(PID {0}\)' -f $before)) ("unexpected output: {0}" -f $r.Output)
        Assert-True (-not ($r.Output + $r.Error).Contains($script:Token)) 'token printed by start'
        $after = [int]((Read-TextFileSafe (Join-Path $installRoot 'run\server.pid')).Trim())
        Assert-True ($after -eq $before) 'PID changed on idempotent start'
        return "already running PID $before"
    }

    Check 'stop.ps1 disables task, stops only verified server, removes PID files, keeps token/config/logs' {
        $decoyInfo = New-Object System.Diagnostics.ProcessStartInfo
        $decoyInfo.FileName = Join-Path $installRoot 'jump.exe'
        $decoyInfo.Arguments = 'mcp'
        $decoyInfo.WorkingDirectory = $installRoot
        $decoyInfo.UseShellExecute = $false
        $decoyInfo.RedirectStandardInput = $true
        $decoyInfo.RedirectStandardOutput = $true
        $decoyInfo.RedirectStandardError = $true
        $decoyInfo.CreateNoWindow = $true
        $decoy = $null
        try {
            $decoy = [System.Diagnostics.Process]::Start($decoyInfo)
            Assert-True ($null -ne $decoy -and -not $decoy.HasExited) 'stdio decoy process did not start'
            $decoyPid = $decoy.Id
            $r = Invoke-JumpLifecycle 'stop.ps1' @{}
            Assert-True ($r.ExitCode -eq 0) ("stop exit {0}: {1}" -f $r.ExitCode, ($r.Output + $r.Error))
            Assert-True ($r.Output -match 'JUMP HTTP stopped') 'missing stopped message'
            Assert-True (-not ($r.Output + $r.Error).Contains($script:Token)) 'token printed by stop'
            Assert-True (-not (Get-Process -Id $script:ServerPid1 -ErrorAction SilentlyContinue)) 'server process still alive after stop'
            Assert-True ($null -ne (Get-Process -Id $decoyPid -ErrorAction SilentlyContinue)) 'stop terminated non-HTTP jump.exe process from install path'
            Assert-True (Wait-PortState -Port $port -Open $false -TimeoutSeconds 5) 'port still open after stop'
            $task = Read-TextFileSafe $script:StatePath | ConvertFrom-Json
            Assert-True ($task.State -eq 'Disabled') ('mock task state after stop: {0}' -f $task.State)
            Assert-True (-not (Test-Path -LiteralPath (Join-Path $installRoot 'run\server.pid'))) 'server.pid not removed'
            Assert-True (-not (Test-Path -LiteralPath (Join-Path $installRoot 'run\launcher.pid'))) 'launcher.pid not removed'
            foreach ($rel in @('config.json', 'install-manifest.json', 'secrets\http-token', 'jump.exe', 'start.ps1', 'logs\launcher.log', 'logs\server.stderr.log')) {
                Assert-True (Test-Path -LiteralPath (Join-Path $installRoot $rel)) ("stop removed {0}" -f $rel)
            }
            Assert-True (((Read-TextFileSafe (Join-Path $installRoot 'secrets\http-token')).Trim()) -eq $script:Token) 'token changed on stop'
            $launcherLog = Read-TextFileSafe (Join-Path $installRoot 'logs\launcher.log')
            Assert-True (-not $launcherLog.Contains($script:Token)) 'token in launcher.log after stop'
            return 'disabled task, verified server stopped, non-HTTP decoy preserved, port closed, token/config/logs preserved'
        }
        finally {
            if ($null -ne $decoy) {
                try {
                    if (-not $decoy.HasExited) { $decoy.Kill() }
                }
                catch { }
                try { $decoy.Dispose() } catch { }
            }
        }
    }

    Check 'start.ps1 re-enables task, rotates logs, starts new PID and same token works' {
        $r = Invoke-JumpLifecycle 'start.ps1' @{}
        Assert-True ($r.ExitCode -eq 0) ("restart exit {0}: {1}" -f $r.ExitCode, ($r.Output + $r.Error))
        Assert-True ($r.Output -match 'JUMP HTTP started \(PID \d+\)') ("restart output: {0}" -f $r.Output)
        Assert-True (-not ($r.Output + $r.Error).Contains($script:Token)) 'token printed by restart'
        Assert-True (Wait-PortState -Port $port -Open $true -TimeoutSeconds 6) 'port not open after restart'
        $script:ServerPid2 = [int]((Read-TextFileSafe (Join-Path $installRoot 'run\server.pid')).Trim())
        Assert-True ($script:ServerPid2 -ne $script:ServerPid1) 'restart reused old PID'
        $task = Read-TextFileSafe $script:StatePath | ConvertFrom-Json
        Assert-True ($task.State -eq 'Running') ('task state after restart: {0}' -f $task.State)
        Assert-True (Test-Path -LiteralPath (Join-Path $installRoot 'logs\launcher.log.1')) 'launcher.log not rotated to .1'
        Assert-True (Test-Path -LiteralPath (Join-Path $installRoot 'logs\server.stderr.log.1')) 'server.stderr.log not rotated to .1'
        $ready = Invoke-LoopbackHttp -Port $port -Method GET -Path '/ready' -Headers @{ Authorization = "Bearer $script:Token" }
        Assert-True ($ready.Status -eq 200) 'ready after restart failed'
        $initBody = '{"jsonrpc":"2.0","id":9,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"restart-check","version":"1.0"}}}'
        $init = Invoke-LoopbackHttp -Port $port -Method POST -Path '/mcp-test' -Accept 'application/json, text/event-stream' -ContentType 'application/json' -Body $initBody -Headers @{ Authorization = "Bearer $script:Token" }
        Assert-True ($init.Status -eq 200 -and $init.SessionId) 'initialize after restart failed'
        [void](Invoke-LoopbackHttp -Port $port -Method DELETE -Path '/mcp-test' -Headers @{ Authorization = "Bearer $script:Token"; 'Mcp-Session-Id' = [string]$init.SessionId })
        foreach ($logName in @('launcher.log', 'launcher.log.1', 'server.stderr.log', 'server.stderr.log.1')) {
            $content = Read-TextFileSafe (Join-Path $installRoot ('logs\' + $logName))
            Assert-True (-not $content.Contains($script:Token)) ("token in {0}" -f $logName)
        }
        return ("new PID {0}; task Running; logs rotated; same token accepted" -f $script:ServerPid2)
    }

    Check 'uninstall.ps1 stops running server, unregisters task, removes owned files, preserves shared data, invalidates token/port' {
        $r = Invoke-JumpLifecycle 'uninstall.ps1' @{}
        Assert-True ($r.ExitCode -eq 0) ("uninstall exit {0}: {1}" -f $r.ExitCode, ($r.Output + $r.Error))
        Assert-True ($r.Output -match 'uninstalled') 'missing uninstalled message'
        Assert-True (-not ($r.Output + $r.Error).Contains($script:Token)) 'token printed by uninstall'
        Assert-True (-not (Get-Process -Id $script:ServerPid2 -ErrorAction SilentlyContinue)) 'server process alive after uninstall'
        Assert-True (Wait-PortState -Port $port -Open $false -TimeoutSeconds 5) 'port open after uninstall'
        Assert-True (-not (Test-Path -LiteralPath $installRoot)) 'install folder or owned files remained after uninstall'
        Assert-True (-not (Test-Path -LiteralPath $script:StatePath)) 'mock task remained after uninstall'
        Assert-True ((Read-TextFileSafe $sentinelCache) -eq '{"sentinel":"keep-cache"}') 'shared apps-cache.json modified'
        Assert-True ((Read-TextFileSafe $sentinelOther) -eq 'keep-other-version') 'other version file modified'
        return 'stopped, task unregistered, install tree removed, shared sentinels preserved'
    }

    Check 'after uninstall port is closed and old token cannot connect' {
        Assert-True (-not (Test-LoopbackPortOpen -Port $port)) 'port unexpectedly open after uninstall'
        $failed = $false
        try { [void](Invoke-LoopbackHttp -Port $port -Method GET -Path '/ready' -Headers @{ Authorization = "Bearer $script:Token" }) }
        catch { $failed = $true }
        Assert-True $failed 'HTTP request unexpectedly succeeded after uninstall'
        return 'connection refused with old token'
    }

    Check 'uninstall.ps1 -KeepLogs preserves logs while removing token/config/binary' {
        $port2 = Get-FreeLoopbackPort
        $r = Invoke-JumpLifecycle 'install.ps1' @{ Executable = $JumpExe; Port = $port2; Path = '/mcp' }
        Assert-True ($r.ExitCode -eq 0) ("reinstall exit {0}: {1}" -f $r.ExitCode, ($r.Output + $r.Error))
        $u = Invoke-JumpLifecycle 'uninstall.ps1' @{ KeepLogs = $true }
        Assert-True ($u.ExitCode -eq 0) ("uninstall -KeepLogs exit {0}: {1}" -f $u.ExitCode, ($u.Output + $u.Error))
        Assert-True (Test-Path -LiteralPath (Join-Path $installRoot 'logs\launcher.log') -PathType Leaf) 'KeepLogs did not preserve launcher.log'
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $installRoot 'secrets\http-token'))) 'token file not removed with KeepLogs'
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $installRoot 'jump.exe'))) 'jump.exe not removed with KeepLogs'
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $installRoot 'config.json'))) 'config.json not removed with KeepLogs'
        Assert-True (Wait-PortState -Port $port2 -Open $false -TimeoutSeconds 5) 'port still open after KeepLogs uninstall'
        return 'logs preserved; token/config/exe removed; server stopped'
    }
}
finally {
    try { Stop-OwnedInstallProcesses -Root $installRoot } catch { }
    if ($null -ne $realLocalAppData) { $env:LOCALAPPDATA = $realLocalAppData }
    foreach ($name in $savedEnv.Keys) { [Environment]::SetEnvironmentVariable($name, $savedEnv[$name], 'Process') }
    Start-Sleep -Milliseconds 200
    try { if (Test-Path -LiteralPath $tempRoot) { Remove-Item -LiteralPath $tempRoot -Recurse -Force -ErrorAction SilentlyContinue } } catch { }
}

Check 'no real JUMP-HTTP Scheduled Task or real LOCALAPPDATA\JUMP\http changed' {
    $realTaskAfter = Get-ScheduledTask -TaskName 'JUMP-HTTP' -TaskPath '\' -ErrorAction SilentlyContinue
    Assert-True ($null -eq $realTaskBefore -and $null -eq $realTaskAfter) 'real JUMP-HTTP task exists or changed'
    Assert-True (-not (Test-Path -LiteralPath (Join-Path $realLocalAppData 'JUMP\http'))) 'real LOCALAPPDATA\JUMP\http exists'
    Assert-True (-not $realHttpBefore) 'pre-existing real install detected; test invariant changed'
    return 'real task absent before/after; real install path absent'
}

Write-Output ("SUMMARY installer-mock total={0} passed={1} failed={2}" -f ($script:Passed + $script:Failed), $script:Passed, $script:Failed)
foreach ($f in $script:Failures) { Write-Output ("FAILURE installer-mock: {0}" -f $f) }
if ($script:Failed -gt 0) { exit 1 }
exit 0
