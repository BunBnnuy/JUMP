#requires -Version 5.1
<#
.SYNOPSIS
    Per-user installer for the JUMP MCP HTTP launcher on Windows.

.DESCRIPTION
    Installs JUMP HTTP under %LOCALAPPDATA%\JUMP\http for the current user and
    registers the JUMP-HTTP Scheduled Task. The task starts at logon in the
    current user's interactive session (Interactive token, Limited run level),
    with restart-on-failure enabled.

    The installer:
      - copies jump.exe, start.ps1, stop.ps1 and uninstall.ps1 into a new folder;
      - creates config.json with non-secret HTTP settings;
      - creates a random token in secrets\http-token and restricts the ACL to
        the current Windows user (the token is never printed or logged);
      - protects config and logs with the same per-user ACL;
      - starts the task and verifies the server process stays running.

    It does not require administrator rights, does not modify the firewall,
    does not read .env, does not write persistent environment variables, and
    refuses to overwrite an existing installation.
#>
[CmdletBinding()]
param(
    [string]$BindAddress = '127.0.0.1',
    [int]$Port = 8765,
    [string]$Path = '/mcp',
    [int]$MaxSessions = 4,
    [int]$SessionTimeoutSeconds = 900,
    [ValidateSet('observe', 'supervised', 'autonomous')][string]$Profile = 'observe',
    [string]$AllowedOps = '',
    [string]$Executable = '',
    [switch]$AllowNonLoopback
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$script:TaskName = 'JUMP-HTTP'
$script:TaskPath = '\'
$script:Utf8NoBom = New-Object System.Text.UTF8Encoding($false)
$script:KnownOps = @(
    'help', 'log', 'screenshot', 'windows', 'state', 'monitors', 'apps', 'wait',
    'waitForWindow', 'mark', 'waitForChange', 'uia.tree', 'uia.query', 'uia.fill',
    'flows.list', 'flows.read', 'click', 'move', 'drag', 'scroll', 'press',
    'keyDown', 'keyUp', 'type', 'focus', 'uia.click', 'uia.invoke', 'uia.setValue',
    'launch', 'clipboard.read', 'clipboard.write', 'flows.save', 'flows.remove'
)
$script:CreatedBase = $false
$script:CreatedRoot = $false
$script:TaskRegistered = $false
$script:TaskStarted = $false
$script:InstallRoot = $null
$script:BaseDir = $null
$script:Token = $null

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

function Write-PrivateTextFile {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Text
    )
    $parent = Split-Path -Parent $Path
    if (-not [System.IO.Directory]::Exists($parent) -or (Test-IsReparsePoint -Path $parent)) {
        throw ("Parent directory is missing or unsafe: '{0}'." -f $parent)
    }
    if ([System.IO.Directory]::Exists($Path)) {
        throw ("Expected a file path: '{0}'." -f $Path)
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

function New-RandomToken {
    $bytes = New-Object byte[] 32
    $rng = [System.Security.Cryptography.RandomNumberGenerator]::Create()
    try {
        $rng.GetBytes($bytes)
    }
    finally {
        $rng.Dispose()
    }
    return ([Convert]::ToBase64String($bytes).TrimEnd([char]'=').Replace('+', '-').Replace('/', '_'))
}

function Get-VerifiedServerPid {
    param([Parameter(Mandatory = $true)][string]$Root)
    $runDir = Join-Path $Root 'run'
    if (-not [System.IO.Directory]::Exists($runDir)) { return $null }
    if (Test-IsReparsePoint -Path $runDir) {
        throw ("Refusing reparse-point run directory: '{0}'." -f $runDir)
    }
    $pidPath = Join-Path $runDir 'server.pid'
    if (-not [System.IO.File]::Exists($pidPath) -or (Test-IsReparsePoint -Path $pidPath)) { return $null }
    $item = Get-Item -LiteralPath $pidPath -Force
    if ($item.Length -gt 32) { return $null }
    $raw = ([System.IO.File]::ReadAllText($pidPath, $script:Utf8NoBom)).Trim()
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
    catch { return $null }
    return $null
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

function Get-OwnedInstallProcessIds {
    param([Parameter(Mandatory = $true)][string]$Root)
    $ids = New-Object 'System.Collections.Generic.HashSet[int]'
    $expectedExe = Get-NormalizedPath (Join-Path $Root 'jump.exe')
    $startPath = Get-NormalizedPath (Join-Path $Root 'start.ps1')
    $cimServers = @(Get-CimInstance -ClassName Win32_Process -Filter "Name = 'jump.exe'" -ErrorAction Stop)
    foreach ($cim in $cimServers) {
        $exeRaw = [string]$cim.ExecutablePath
        if ([string]::IsNullOrWhiteSpace($exeRaw)) { continue }
        try { $exePath = Get-NormalizedPath $exeRaw } catch { continue }
        if (-not [string]::Equals($exePath, $expectedExe, [System.StringComparison]::OrdinalIgnoreCase)) { continue }
        if (Test-IsServerCommandLine -CommandLine ([string]$cim.CommandLine)) {
            [void]$ids.Add([int]$cim.ProcessId)
        }
    }
    $cimShells = @(Get-CimInstance -ClassName Win32_Process -Filter "Name = 'powershell.exe'" -ErrorAction Stop)
    foreach ($cim in $cimShells) {
        $commandLine = [string]$cim.CommandLine
        if ([string]::IsNullOrWhiteSpace($commandLine)) { continue }
        if ($commandLine.IndexOf($startPath, [System.StringComparison]::OrdinalIgnoreCase) -ge 0 -and
            $commandLine.IndexOf('-TaskMode', [System.StringComparison]::OrdinalIgnoreCase) -ge 0) {
            [void]$ids.Add([int]$cim.ProcessId)
        }
    }
    return @($ids)
}

function Stop-InstallProcesses {
    param([Parameter(Mandatory = $true)][string]$Root)
    $ids = @(Get-OwnedInstallProcessIds -Root $Root)
    foreach ($procId in $ids) {
        try { Stop-Process -Id $procId -Force -ErrorAction Stop } catch { }
    }
    $deadline = [DateTime]::UtcNow.AddSeconds(5)
    while ([DateTime]::UtcNow -lt $deadline) {
        $remaining = @(Get-OwnedInstallProcessIds -Root $Root)
        if ($remaining.Count -eq 0) { return $true }
        foreach ($procId in $remaining) {
            try { Stop-Process -Id $procId -Force -ErrorAction Stop } catch { }
        }
        Start-Sleep -Milliseconds 100
    }
    return (@(Get-OwnedInstallProcessIds -Root $Root).Count -eq 0)
}

function Test-HealthEndpointBounded {
    param(
        [Parameter(Mandatory = $true)][string]$Url,
        [Parameter(Mandatory = $true)][int]$TimeoutMilliseconds
    )
    $request = $null
    $response = $null
    $stream = $null
    $reader = $null
    try {
        $request = [System.Net.HttpWebRequest][System.Net.WebRequest]::Create($Url)
        $request.Method = 'GET'
        $request.Timeout = $TimeoutMilliseconds
        $request.ReadWriteTimeout = $TimeoutMilliseconds
        $request.Proxy = $null
        $request.KeepAlive = $false
        $request.AllowAutoRedirect = $false
        $response = [System.Net.HttpWebResponse]$request.GetResponse()
        if ([int]$response.StatusCode -ne 200) { return $false }
        $stream = $response.GetResponseStream()
        if ($null -eq $stream) { return $false }
        $reader = New-Object System.IO.StreamReader($stream, [System.Text.Encoding]::UTF8)
        $buffer = New-Object char[] 256
        $builder = New-Object System.Text.StringBuilder
        $deadline = [DateTime]::UtcNow.AddMilliseconds($TimeoutMilliseconds)
        while ($true) {
            if ([DateTime]::UtcNow -ge $deadline) { return $false }
            $read = $reader.Read($buffer, 0, $buffer.Length)
            if ($read -le 0) { break }
            [void]$builder.Append($buffer, 0, $read)
            if ($builder.Length -gt 512) { return $false }
        }
        return ($builder.ToString().Trim() -eq '{"status":"ok"}')
    }
    catch {
        return $false
    }
    finally {
        if ($null -ne $reader) { $reader.Dispose() }
        elseif ($null -ne $stream) { $stream.Dispose() }
        if ($null -ne $response) { $response.Close() }
    }
}

function Remove-NewInstallTree {
    param([Parameter(Mandatory = $true)][string]$Root)
    if (-not [System.IO.Directory]::Exists($Root)) { return }
    if (Test-IsReparsePoint -Path $Root) { return }
    $files = @(
        'jump.exe', 'start.ps1', 'stop.ps1', 'uninstall.ps1',
        'config.json', 'install-manifest.json',
        'secrets\http-token',
        'run\server.pid', 'run\launcher.pid'
    )
    foreach ($logName in @('launcher.log', 'server.stdout.log', 'server.stderr.log')) {
        $files += ('logs\' + $logName)
        $files += ('logs\' + $logName + '.1')
        $files += ('logs\' + $logName + '.2')
    }
    foreach ($relative in $files) {
        $full = Join-Path $Root $relative
        if ([System.IO.File]::Exists($full) -and -not (Test-IsReparsePoint -Path $full)) {
            try { [System.IO.File]::Delete($full) } catch { }
        }
    }
    foreach ($sub in @('secrets', 'run', 'logs')) {
        $subPath = Join-Path $Root $sub
        if ([System.IO.Directory]::Exists($subPath) -and -not (Test-IsReparsePoint -Path $subPath)) {
            try {
                if (@([System.IO.Directory]::GetFileSystemEntries($subPath)).Count -eq 0) {
                    [System.IO.Directory]::Delete($subPath, $false)
                }
            }
            catch { }
        }
    }
    try {
        if (@([System.IO.Directory]::GetFileSystemEntries($Root)).Count -eq 0) {
            [System.IO.Directory]::Delete($Root, $false)
        }
    }
    catch { }
}

function Get-LocalAppDataPath {
    $raw = [Environment]::GetEnvironmentVariable('LOCALAPPDATA', 'Process')
    if ([string]::IsNullOrWhiteSpace($raw) -or -not [System.IO.Path]::IsPathRooted($raw)) {
        throw 'LOCALAPPDATA is missing or is not an absolute path.'
    }
    return Get-NormalizedPath $raw
}

$exitCode = 0
try {
    if ($env:OS -ne 'Windows_NT') {
        throw 'JUMP HTTP can only be installed on Windows.'
    }
    if (-not [Environment]::Is64BitOperatingSystem) {
        throw 'JUMP HTTP requires 64-bit Windows.'
    }
    $architecture = $env:PROCESSOR_ARCHITEW6432
    if ([string]::IsNullOrWhiteSpace($architecture)) {
        $architecture = $env:PROCESSOR_ARCHITECTURE
    }
    if ($architecture -ne 'AMD64') {
        throw ("JUMP HTTP requires Windows x64 (AMD64); detected '{0}'." -f $architecture)
    }
    foreach ($requiredCommand in @('Get-ScheduledTask', 'Register-ScheduledTask', 'Start-ScheduledTask', 'Unregister-ScheduledTask')) {
        if ($null -eq (Get-Command -Name $requiredCommand -ErrorAction SilentlyContinue)) {
            throw ("Required Windows PowerShell ScheduledTasks command is unavailable: {0}." -f $requiredCommand)
        }
    }

    $bindIp = $null
    $bindAddressTrimmed = $BindAddress.Trim()
    if (-not [System.Net.IPAddress]::TryParse($bindAddressTrimmed, [ref]$bindIp)) {
        throw 'BindAddress must be an IP literal (for example 127.0.0.1 or a private VPN address).'
    }
    if ($bindIp.Equals([System.Net.IPAddress]::Any) -or $bindIp.Equals([System.Net.IPAddress]::IPv6Any)) {
        throw 'Refusing to bind a wildcard address. Bind 127.0.0.1 and use a VPN or tunnel, or bind a specific private/VPN IP with -AllowNonLoopback.'
    }
    if (-not [System.Net.IPAddress]::IsLoopback($bindIp) -and -not $AllowNonLoopback) {
        throw 'Non-loopback BindAddress requires -AllowNonLoopback. Use a VPN or tunnel and restrict Windows Firewall manually; this installer never opens firewall ports.'
    }
    if ($Port -lt 1024 -or $Port -gt 65535) {
        throw 'Port must be between 1024 and 65535.'
    }
    if ($Path.Length -gt 128 -or
        $Path -notmatch '^/[A-Za-z0-9._~-]+(?:/[A-Za-z0-9._~-]+)*$' -or
        $Path.Contains('..') -or
        $Path -eq '/health' -or
        $Path -eq '/ready') {
        throw 'Path must be a safe absolute path such as /mcp and must not use reserved /health or /ready.'
    }
    if ($MaxSessions -lt 1 -or $MaxSessions -gt 64) {
        throw 'MaxSessions must be between 1 and 64.'
    }
    if ($SessionTimeoutSeconds -lt 1 -or $SessionTimeoutSeconds -gt 86400) {
        throw 'SessionTimeoutSeconds must be between 1 and 86400.'
    }
    $profileNormalized = $Profile.Trim().ToLowerInvariant()
    if ($profileNormalized -notin @('observe', 'supervised', 'autonomous')) {
        throw 'Profile must be observe, supervised, or autonomous.'
    }
    $allowedTokens = @($AllowedOps -split '[\s,]+' | Where-Object { $_.Length -gt 0 })
    $allowedSeen = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::Ordinal)
    foreach ($tokenOp in $allowedTokens) {
        if (-not ($script:KnownOps -ccontains $tokenOp)) {
            throw ("AllowedOps contains an unknown operation: '{0}'." -f $tokenOp)
        }
        [void]$allowedSeen.Add($tokenOp)
    }
    $allowedNormalized = (@($allowedSeen | Sort-Object) -join ',')

    $scriptDir = Get-NormalizedPath $PSScriptRoot
    $startSource = Join-Path $scriptDir 'start.ps1'
    $stopSource = Join-Path $scriptDir 'stop.ps1'
    $uninstallSource = Join-Path $scriptDir 'uninstall.ps1'
    foreach ($scriptSource in @($startSource, $stopSource, $uninstallSource)) {
        if (-not [System.IO.File]::Exists($scriptSource) -or (Test-IsReparsePoint -Path $scriptSource)) {
            throw ("Required installer companion script is missing or unsafe: '{0}'." -f $scriptSource)
        }
    }

    if ([string]::IsNullOrWhiteSpace($Executable)) {
        $repoRoot = Split-Path -Parent (Split-Path -Parent $scriptDir)
        $Executable = Join-Path (Join-Path $repoRoot 'target\release') 'jump.exe'
    }
    try {
        $sourceExe = (Resolve-Path -LiteralPath $Executable -ErrorAction Stop).Path
    }
    catch {
        throw ("jump.exe was not found at '{0}'. Pass -Executable with the path to a Windows x64 jump.exe that implements the HTTP CLI contract." -f $Executable)
    }
    $sourceExe = Get-NormalizedPath $sourceExe
    if (-not [System.IO.File]::Exists($sourceExe) -or (Test-IsReparsePoint -Path $sourceExe)) {
        throw ("Source executable is missing, not a regular file, or a reparse point: '{0}'." -f $sourceExe)
    }
    try {
        Assert-X64PortableExecutable -Path $sourceExe
    }
    catch {
        throw ("Source jump.exe is not a valid Windows x64 executable: {0}" -f $_.Exception.Message)
    }

    $localAppData = Get-LocalAppDataPath
    $base = Join-Path $localAppData 'JUMP'
    $root = Join-Path $base 'http'
    if (-not (Test-IsStrictChild -Child $base -Parent $localAppData) -or
        -not (Test-IsStrictChild -Child $root -Parent $base)) {
        throw 'Refusing unsafe JUMP HTTP install path.'
    }
    $baseItem = Get-Item -LiteralPath $base -Force -ErrorAction SilentlyContinue
    if ($null -ne $baseItem) {
        if (-not $baseItem.PSIsContainer) {
            throw ("Cannot install because the JUMP base path is a file: '{0}'." -f $base)
        }
        if (Test-IsReparsePoint -Path $base) {
            throw ("Refusing to install through a reparse point: '{0}'." -f $base)
        }
    }
    $rootItem = Get-Item -LiteralPath $root -Force -ErrorAction SilentlyContinue
    if ($null -ne $rootItem) {
        throw ("JUMP HTTP is already installed, or a folder already exists at '{0}'. Run uninstall.ps1 first. Nothing was overwritten." -f $root)
    }
    $existingTask = Get-ScheduledTask -TaskName $script:TaskName -TaskPath $script:TaskPath -ErrorAction SilentlyContinue
    if ($null -ne $existingTask) {
        throw ("Scheduled Task '{0}' already exists. Refusing to overwrite it; stop and unregister it before reinstalling." -f $script:TaskName)
    }

    $script:BaseDir = $base
    $script:InstallRoot = $root
    if (-not [System.IO.Directory]::Exists($base)) {
        [void][System.IO.Directory]::CreateDirectory($base)
        $script:CreatedBase = $true
    }
    [void][System.IO.Directory]::CreateDirectory($root)
    $script:CreatedRoot = $true
    Set-PrivateDirectoryAcl -Path $root
    $secretsDir = Join-Path $root 'secrets'
    $logsDir = Join-Path $root 'logs'
    $runDir = Join-Path $root 'run'
    foreach ($dir in @($secretsDir, $logsDir, $runDir)) {
        [void][System.IO.Directory]::CreateDirectory($dir)
        Set-PrivateDirectoryAcl -Path $dir
    }

    $sourceExeHash = Get-Sha256Lower -Path $sourceExe
    $startHash = Get-Sha256Lower -Path $startSource
    $stopHash = Get-Sha256Lower -Path $stopSource
    $uninstallHash = Get-Sha256Lower -Path $uninstallSource
    $copyMap = @(
        @{ Source = $sourceExe; Name = 'jump.exe'; Expected = $sourceExeHash },
        @{ Source = $startSource; Name = 'start.ps1'; Expected = $startHash },
        @{ Source = $stopSource; Name = 'stop.ps1'; Expected = $stopHash },
        @{ Source = $uninstallSource; Name = 'uninstall.ps1'; Expected = $uninstallHash }
    )
    $manifestFiles = New-Object System.Collections.ArrayList
    foreach ($entry in $copyMap) {
        $destination = Join-Path $root $entry.Name
        [System.IO.File]::Copy($entry.Source, $destination, $false)
        Set-PrivateFileAcl -Path $destination
        $copiedHash = Get-Sha256Lower -Path $destination
        if ($copiedHash -ne $entry.Expected) {
            throw ("Copied file failed checksum verification: '{0}'." -f $entry.Name)
        }
        [void]$manifestFiles.Add([ordered]@{ path = $entry.Name; sha256 = $copiedHash })
    }
    Assert-X64PortableExecutable -Path (Join-Path $root 'jump.exe')

    $tokenPath = Join-Path $secretsDir 'http-token'
    $script:Token = New-RandomToken
    Write-PrivateTextFile -Path $tokenPath -Text $script:Token
    $script:Token = $null

    $config = [ordered]@{
        product               = 'JUMP-HTTP'
        schemaVersion         = 1
        host                  = $bindAddressTrimmed
        port                  = $Port
        path                  = $Path
        maxSessions           = $MaxSessions
        sessionTimeoutSeconds = $SessionTimeoutSeconds
        profile               = $profileNormalized
        allowedOps            = $allowedNormalized
        binarySha256          = $sourceExeHash
    }
    $configPath = Join-Path $root 'config.json'
    Write-PrivateTextFile -Path $configPath -Text ((ConvertTo-Json -InputObject $config -Depth 5) + [Environment]::NewLine)

    $manifest = [ordered]@{
        product      = 'JUMP-HTTP'
        schemaVersion = 1
        installedUtc = [DateTime]::UtcNow.ToString('o')
        taskName     = $script:TaskName
        files        = @($manifestFiles | ForEach-Object { $_ })
    }
    $manifestPath = Join-Path $root 'install-manifest.json'
    Write-PrivateTextFile -Path $manifestPath -Text ((ConvertTo-Json -InputObject $manifest -Depth 6) + [Environment]::NewLine)

    $identity = [System.Security.Principal.WindowsIdentity]::GetCurrent()
    $userId = $identity.Name
    $powershellExe = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
    if (-not [System.IO.File]::Exists($powershellExe)) {
        throw ("Windows PowerShell executable is missing: '{0}'." -f $powershellExe)
    }
    $startPath = Join-Path $root 'start.ps1'
    $taskArguments = '-NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -File "' + $startPath + '" -TaskMode'
    $action = New-ScheduledTaskAction -Execute $powershellExe -Argument $taskArguments -WorkingDirectory $root
    $trigger = New-ScheduledTaskTrigger -AtLogOn -User $userId
    $principal = New-ScheduledTaskPrincipal -UserId $userId -LogonType Interactive -RunLevel Limited
    $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries `
        -StartWhenAvailable -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) `
        -ExecutionTimeLimit ([TimeSpan]::Zero) -MultipleInstances IgnoreNew
    Register-ScheduledTask -TaskName $script:TaskName -TaskPath $script:TaskPath -Action $action `
        -Trigger $trigger -Principal $principal -Settings $settings `
        -Description 'JUMP MCP HTTP server in the current user interactive session (per-user launcher)' | Out-Null
    $script:TaskRegistered = $true
    Start-ScheduledTask -TaskName $script:TaskName -TaskPath $script:TaskPath
    $script:TaskStarted = $true

    $urlHost = $bindAddressTrimmed
    if ($urlHost.Contains(':')) { $urlHost = '[' + $urlHost + ']' }
    $endpoint = 'http://{0}:{1}{2}' -f $urlHost, $Port, $Path
    $health = 'http://{0}:{1}/health' -f $urlHost, $Port
    $ready = 'http://{0}:{1}/ready' -f $urlHost, $Port

    $deadline = [DateTime]::UtcNow.AddSeconds(25)
    $serverPid = $null
    while ([DateTime]::UtcNow -lt $deadline) {
        $candidatePid = Get-VerifiedServerPid -Root $root
        if ($null -ne $candidatePid) {
            $remainingMs = [int][Math]::Floor(($deadline - [DateTime]::UtcNow).TotalMilliseconds)
            if ($remainingMs -ge 250) {
                $probeTimeout = [Math]::Min(1500, $remainingMs)
                if (Test-HealthEndpointBounded -Url $health -TimeoutMilliseconds $probeTimeout) {
                    $recheckPid = Get-VerifiedServerPid -Root $root
                    if ($null -ne $recheckPid -and $recheckPid -eq $candidatePid) {
                        $serverPid = $recheckPid
                        break
                    }
                }
            }
        }
        Start-Sleep -Milliseconds 300
    }
    if ($null -eq $serverPid) {
        throw ('The Scheduled Task was registered, but jump.exe did not stay running and answer GET /health with {"status":"ok"}. Verify that the selected jump.exe implements the JUMP HTTP CLI contract (jump mcp --transport http ...). Check Windows Event Viewer or run start.ps1 manually after reviewing the error.')
    }

    Write-Host 'JUMP HTTP installed successfully for the current user.' -ForegroundColor Green
    Write-Host ("Install folder: {0}" -f $root)
    Write-Host ("Scheduled task: {0} (AtLogOn, Interactive token, Limited, restart on failure every 1 minute)" -f $script:TaskName)
    Write-Host ("Server PID:     {0}" -f $serverPid)
    Write-Host ("Endpoint:       {0}" -f $endpoint)
    Write-Host ("Health/ready:   {0}  |  {1}" -f $health, $ready)
    Write-Host ("Config:         {0}" -f $configPath)
    Write-Host ("Logs:           {0}" -f $logsDir)
    Write-Host ("Token file:     {0}" -f $tokenPath)
    Write-Host 'The token was generated with a cryptographic RNG and restricted by ACL to this Windows user.'
    Write-Host 'It is NOT printed here and is not stored in config.json, logs, task arguments, or .env.'
    Write-Host 'Read the token file yourself only when configuring a trusted client; never print or paste it into logs.'
    Write-Host 'MCP (/mcp) and /ready requests require the matching Authorization: Bearer header; /health is the unauthenticated liveness probe.'
    Write-Host ("Profile:        {0}" -f $profileNormalized)
    if (-not [System.Net.IPAddress]::IsLoopback($bindIp)) {
        Write-Host 'WARNING: non-loopback binding requested. This installer did NOT open Windows Firewall.' -ForegroundColor Yellow
        Write-Host 'Use a VPN or tunnel, restrict the firewall rule to the VPN interface/remote address, and keep Bearer auth enabled.'
    }
    else {
        Write-Host 'Listener is bound to loopback only. Use a VPN or authenticated tunnel for remote access; no firewall rule was changed.'
    }
    Write-Host ("Start:          powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"{0}`"" -f (Join-Path $root 'start.ps1'))
    Write-Host ("Stop:           powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"{0}`"" -f (Join-Path $root 'stop.ps1'))
    Write-Host ("Uninstall:      powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"{0}`"" -f (Join-Path $root 'uninstall.ps1'))
}
catch {
    $failure = $_.Exception.Message
    $exitCode = 1
    $rollbackComplete = $true
    try {
        if ($script:TaskRegistered) {
            $taskGone = $false
            try {
                $task = Get-ScheduledTask -TaskName $script:TaskName -TaskPath $script:TaskPath -ErrorAction SilentlyContinue
                if ($null -eq $task) {
                    $taskGone = $true
                }
                else {
                    $wasRunning = ([string]$task.State -eq 'Running')
                    try { Disable-ScheduledTask -TaskName $script:TaskName -TaskPath $script:TaskPath -ErrorAction SilentlyContinue | Out-Null } catch { }
                    if ($wasRunning) {
                        try { Stop-ScheduledTask -TaskName $script:TaskName -TaskPath $script:TaskPath -ErrorAction SilentlyContinue } catch { }
                    }
                    try {
                        Unregister-ScheduledTask -TaskName $script:TaskName -TaskPath $script:TaskPath -Confirm:$false -ErrorAction Stop
                    }
                    catch { }
                    $remainingTask = Get-ScheduledTask -TaskName $script:TaskName -TaskPath $script:TaskPath -ErrorAction SilentlyContinue
                    $taskGone = ($null -eq $remainingTask)
                }
            }
            catch { $taskGone = $false }
            if (-not $taskGone) { $rollbackComplete = $false }
        }
        if ($script:CreatedRoot -and $null -ne $script:InstallRoot) {
            $processStopFailed = $false
            try {
                if (-not (Stop-InstallProcesses -Root $script:InstallRoot)) {
                    $processStopFailed = $true
                }
            }
            catch { $processStopFailed = $true }
            Start-Sleep -Milliseconds 200
            if ([System.IO.Directory]::Exists($script:InstallRoot) -or [System.IO.File]::Exists($script:InstallRoot)) {
                try { Remove-NewInstallTree -Root $script:InstallRoot } catch { }
            }
            try {
                $remainingProcesses = @(Get-OwnedInstallProcessIds -Root $script:InstallRoot)
                if ($remainingProcesses.Count -gt 0) { $processStopFailed = $true }
            }
            catch { $processStopFailed = $true }
            if ($processStopFailed) { $rollbackComplete = $false }
            if ([System.IO.Directory]::Exists($script:InstallRoot) -or [System.IO.File]::Exists($script:InstallRoot)) {
                $rollbackComplete = $false
            }
        }
        if ($rollbackComplete -and $script:CreatedBase -and $null -ne $script:BaseDir -and
            ([System.IO.Directory]::Exists($script:BaseDir) -or [System.IO.File]::Exists($script:BaseDir))) {
            try {
                if ([System.IO.Directory]::Exists($script:BaseDir) -and
                    -not (Test-IsReparsePoint -Path $script:BaseDir) -and
                    @([System.IO.Directory]::GetFileSystemEntries($script:BaseDir)).Count -eq 0) {
                    [System.IO.Directory]::Delete($script:BaseDir, $false)
                }
            }
            catch { }
            if ([System.IO.Directory]::Exists($script:BaseDir) -or [System.IO.File]::Exists($script:BaseDir)) {
                $rollbackComplete = $false
            }
        }
    }
    catch {
        $rollbackComplete = $false
    }

    Write-Host ''
    Write-Host 'JUMP HTTP installation failed.' -ForegroundColor Red
    Write-Host $failure
    if ($rollbackComplete) {
        Write-Host 'The installer rolled back the Scheduled Task and files it created; no existing installation was overwritten.'
    }
    else {
        Write-Host 'Rollback was incomplete. No existing installation was overwritten; inspect the JUMP-HTTP task and %LOCALAPPDATA%\JUMP\http before retrying.' -ForegroundColor Yellow
    }
}
finally {
    $script:Token = $null
}

exit $exitCode
