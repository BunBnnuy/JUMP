#requires -Version 5.1
<#
.SYNOPSIS
    Noninteractive end-to-end tests for the JUMP MCP server over stdio.

.DESCRIPTION
    Builds no desktop UI, sends no input, and captures no screen. It verifies:
      - executable SHA256 and `--help`
      - real stdio MCP initialize + notifications/initialized
      - tools/list (execute + help + starting + done with expected annotations)
      - help tool output and active policy reporting
      - invalid tool arguments / oversized scripts / out-of-range timeouts
      - missing and restricted grants fail closed with no images or logs
      - pure JavaScript execution under observe needs no desktop state

    The tests use the trusted launcher environment only and never read .env,
    secrets, or the repository .jump directory. Each MCP server runs in a fresh
    temporary working directory with redirected stdin/stdout/stderr and no
    console window. All scripts are intentionally pure JS or denied before any
    desktop operation, so the lazy server never starts overlay/control windows,
    input hooks, app-cache prewarm, capture, or console output. Stderr may contain
    at most one sanitized client-reported label diagnostic (when emitted by the
    binary) or the expected fail-closed policy diagnostic; any other stderr line
    fails the test. All content assertions use literal ordinal substring checks.

.PARAMETER Exe
    Path to jump.exe. Defaults to target/validated/release/jump.exe in the
    repository root.

.PARAMETER TimeoutMs
    Per-request stdio timeout in milliseconds (default 10000).

.PARAMETER KeepTemp
    Keep the temporary working directory for diagnostics.

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\test-mcp.ps1
#>
[CmdletBinding()]
param(
    [string]$Exe = "",
    [int]$TimeoutMs = 10000,
    [switch]$KeepTemp
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$script:Passed = 0
$script:Sessions = New-Object System.Collections.ArrayList
$script:TempRoot = $null
$script:Utf8 = New-Object System.Text.UTF8Encoding($false)

function Fail {
    param([string]$Message)
    throw "FAIL: $Message"
}

function Pass {
    param([string]$Message)
    $script:Passed++
    Write-Host ("[PASS] " + $Message)
}

function Assert-True {
    param([bool]$Condition, [string]$Message)
    if (-not $Condition) { Fail $Message }
}

function Assert-TextContains {
    param([string]$Text, [string]$Needle, [string]$Label)
    if ($null -eq $Text -or $Text.IndexOf($Needle, [System.StringComparison]::Ordinal) -lt 0) {
        Fail ("{0}: expected to contain {1}, got: {2}" -f $Label, $Needle, $Text)
    }
}

function Assert-TextNotContains {
    param([string]$Text, [string]$Needle, [string]$Label)
    if ($null -ne $Text -and $Text.IndexOf($Needle, [System.StringComparison]::Ordinal) -ge 0) {
        Fail ("{0}: did not expect to contain literal {1}, got: {2}" -f $Label, $Needle, $Text)
    }
}

function Get-Prop {
    param($Object, [string]$Name)
    if ($null -eq $Object) { return $null }
    if ($Object -is [System.Collections.IDictionary]) {
        if ($Object.Contains($Name)) { return $Object[$Name] }
        return $null
    }
    $prop = $Object.PSObject.Properties[$Name]
    if ($null -eq $prop) { return $null }
    return $prop.Value
}

function Resolve-Exe {
    param([string]$Requested)
    $root = Split-Path -Parent $PSScriptRoot
    if ([string]::IsNullOrWhiteSpace($Requested)) {
        $candidate = Join-Path $root "target\validated\release\jump.exe"
    } else {
        $candidate = $Requested
    }
    if (-not (Test-Path -LiteralPath $candidate -PathType Leaf)) {
        Fail ("Executable not found: {0}. Build it with: cargo build --release --locked -p jump-mcp --target-dir target/validated" -f $candidate)
    }
    return (Resolve-Path -LiteralPath $candidate).Path
}

function New-ProcessStartInfo {
    param(
        [string]$FileName,
        [string]$Arguments,
        [string]$WorkingDirectory
    )
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $FileName
    $psi.Arguments = $Arguments
    $psi.WorkingDirectory = $WorkingDirectory
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.StandardOutputEncoding = $script:Utf8
    $psi.StandardErrorEncoding = $script:Utf8
    if ($null -ne $psi.PSObject.Properties["StandardInputEncoding"]) {
        $psi.StandardInputEncoding = $script:Utf8
    }
    return $psi
}

function Clear-JumpEnvironment {
    param($EnvironmentVariables)
    $names = @(
        "JUMP_PROFILE",
        "JUMP_ALLOWED_OPS",
        "JUMP_SOURCE_APP",
        "JUMP_OVERLAY",
        "JUMP_OVERLAY_GRACE_MS",
        "JUMP_OVERLAY_SHOW_IN_CAPTURE",
        "JUMP_OVERLAY_SHOW_ACTIONS",
        "JUMP_FLOWS_DIR",
        "JUMP_FLOW_APPROVED_DIGEST",
        "JUMP_FLOW_APPROVED_DIGESTS",
        "JUMP_CAPTURE"
    )
    foreach ($name in $names) {
        if ($EnvironmentVariables.ContainsKey($name)) {
            $EnvironmentVariables.Remove($name)
        }
    }
}

function Start-McpServer {
    param(
        [string]$ExePath,
        [hashtable]$Environment = @{}
    )
    $psi = New-ProcessStartInfo -FileName $ExePath -Arguments "mcp" -WorkingDirectory $script:TempRoot
    Clear-JumpEnvironment -EnvironmentVariables $psi.EnvironmentVariables
    foreach ($key in $Environment.Keys) {
        $psi.EnvironmentVariables[$key] = [string]$Environment[$key]
    }
    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    if (-not $proc.Start()) {
        Fail "Could not start MCP server process"
    }
    $proc.StandardInput.AutoFlush = $true
    $stderrTask = $proc.StandardError.ReadToEndAsync()
    $session = @{
        Process        = $proc
        NextId         = 1
        StderrTask     = $stderrTask
        Notifications  = New-Object System.Collections.ArrayList
        Stderr         = ""
        ExitCode       = $null
    }
    [void]$script:Sessions.Add($session)
    return $session
}

function Stop-McpServer {
    param($Session)
    if ($null -eq $Session) { return }
    $proc = $Session.Process
    if ($null -eq $proc) { return }
    try {
        if (-not $proc.HasExited) {
            try { $proc.StandardInput.Close() } catch {}
        }
    } catch {}
    try {
        if (-not $proc.WaitForExit(3000)) {
            try { $proc.Kill() } catch {}
            [void]$proc.WaitForExit(2000)
        }
    } catch {}
    try {
        if ($null -ne $Session.StderrTask) {
            [void]$Session.StderrTask.Wait(2000)
            if ($Session.StderrTask.Status -eq [System.Threading.Tasks.TaskStatus]::RanToCompletion) {
                $Session.Stderr = [string]$Session.StderrTask.Result
            }
        }
    } catch {}
    try {
        if ($proc.HasExited) { $Session.ExitCode = $proc.ExitCode }
    } catch {}
    try { $proc.Dispose() } catch {}
}

function Send-McpMessage {
    param($Session, [hashtable]$Message)
    $json = $Message | ConvertTo-Json -Compress -Depth 30
    try {
        $Session.Process.StandardInput.WriteLine($json)
    } catch {
        Fail ("Failed writing to MCP stdin: {0}" -f $_.Exception.Message)
    }
}

function Send-McpRawLine {
    param($Session, [string]$Line)
    try {
        $Session.Process.StandardInput.WriteLine($Line)
    } catch {
        Fail ("Failed writing raw line to MCP stdin: {0}" -f $_.Exception.Message)
    }
}

function Send-McpRequest {
    param($Session, [string]$Method, $Params)
    $id = $Session.NextId
    $Session.NextId = $id + 1
    $message = @{ jsonrpc = "2.0"; id = $id; method = $Method }
    if ($null -ne $Params) {
        $message["params"] = $Params
    }
    Send-McpMessage -Session $Session -Message $message
    return (Read-McpResponse -Session $Session -Id $id)
}

function Send-McpNotification {
    param($Session, [string]$Method, $Params)
    $message = @{ jsonrpc = "2.0"; method = $Method }
    if ($null -ne $Params) {
        $message["params"] = $Params
    }
    Send-McpMessage -Session $Session -Message $message
}

function Read-McpRawMessage {
    param($Session, [int]$TimeoutMs)
    $deadline = [DateTime]::UtcNow.AddMilliseconds($TimeoutMs)
    while ($true) {
        $remaining = [int][Math]::Max(1, ($deadline - [DateTime]::UtcNow).TotalMilliseconds)
        $task = $Session.Process.StandardOutput.ReadLineAsync()
        if (-not $task.Wait($remaining)) {
            try { $Session.Process.Kill() } catch {}
            $stderr = ""
            try { if ($Session.StderrTask.Wait(1000)) { $stderr = [string]$Session.StderrTask.Result } } catch {}
            Fail ("Timed out waiting for MCP stdout after {0} ms (stderr: {1})" -f $TimeoutMs, $stderr)
        }
        if ($task.IsFaulted) {
            Fail ("MCP stdout read failed: {0}" -f $task.Exception)
        }
        $line = $task.Result
        if ($null -eq $line) {
            Fail "MCP server closed stdout unexpectedly"
        }
        if ([string]::IsNullOrWhiteSpace($line)) { continue }
        try {
            return ($line | ConvertFrom-Json)
        } catch {
            Fail ("MCP server wrote non-JSON to stdout: {0}" -f $line)
        }
    }
}

function Read-McpResponse {
    param($Session, [int]$Id, [int]$TimeoutOverrideMs = 0)
    $timeout = $TimeoutMs
    if ($TimeoutOverrideMs -gt 0) { $timeout = $TimeoutOverrideMs }
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeout)
    while ($true) {
        $remaining = [int][Math]::Max(1, ($deadline - [DateTime]::UtcNow).TotalMilliseconds)
        $msg = Read-McpRawMessage -Session $Session -TimeoutMs $remaining
        $msgId = Get-Prop -Object $msg -Name "id"
        if ($null -ne $msgId -and [int]$msgId -eq $Id) {
            return $msg
        }
        [void]$Session.Notifications.Add($msg)
    }
}

function Invoke-ToolCall {
    param($Session, [string]$Name, [hashtable]$Arguments)
    return (Send-McpRequest -Session $Session -Method "tools/call" -Params @{ name = $Name; arguments = $Arguments })
}

function Get-ToolText {
    param($Response)
    $parts = New-Object System.Collections.ArrayList
    $result = Get-Prop -Object $Response -Name "result"
    $content = Get-Prop -Object $result -Name "content"
    if ($null -ne $content) {
        foreach ($block in @($content)) {
            $type = Get-Prop -Object $block -Name "type"
            if ($type -eq "text") {
                [void]$parts.Add([string](Get-Prop -Object $block -Name "text"))
            }
        }
    }
    return ($parts -join "`n")
}

function Assert-ZeroStructuredCount {
    param($Structured, [string]$Name, [string]$Label)
    $exists = $false
    $value = $null
    if ($null -ne $Structured) {
        if ($Structured -is [System.Collections.IDictionary]) {
            $exists = $Structured.Contains($Name)
            if ($exists) { $value = $Structured[$Name] }
        } else {
            $prop = $Structured.PSObject.Properties[$Name]
            if ($null -ne $prop) {
                $exists = $true
                $value = $prop.Value
            }
        }
    }
    Assert-True $exists ("{0}: missing structuredContent.{1}" -f $Label, $Name)
    $count = 0
    if ($value -is [System.Array]) {
        $count = $value.Count
    } else {
        $parsed = 0
        $parsedOk = [int]::TryParse([string]$value, [ref]$parsed)
        Assert-True $parsedOk ("{0}: structuredContent.{1} was not an integer: {2}" -f $Label, $Name, $value)
        $count = $parsed
    }
    Assert-True ($count -eq 0) ("{0}: structuredContent.{1} was {2}" -f $Label, $Name, $value)
}

function Assert-NoImageContent {
    param($Response, [string]$Label)
    $result = Get-Prop -Object $Response -Name "result"
    $content = Get-Prop -Object $result -Name "content"
    if ($null -ne $content) {
        foreach ($block in @($content)) {
            $type = Get-Prop -Object $block -Name "type"
            Assert-True ($type -ne "image") ("{0}: response contained an image content block" -f $Label)
        }
    }
    $structured = Get-Prop -Object $result -Name "structuredContent"
    if ($null -ne (Get-Prop -Object $structured -Name "images")) {
        Assert-ZeroStructuredCount -Structured $structured -Name "images" -Label $Label
    }
}

function Assert-ToolError {
    param($Response, [string]$Label)
    $errorObj = Get-Prop -Object $Response -Name "error"
    $result = Get-Prop -Object $Response -Name "result"
    $isError = Get-Prop -Object $result -Name "isError"
    $failed = ($null -ne $errorObj) -or ($isError -eq $true)
    Assert-True $failed ("{0}: expected an error response, got: {1}" -f $Label, ($Response | ConvertTo-Json -Compress -Depth 12))
    Assert-NoImageContent -Response $Response -Label $Label
}

function Assert-PolicyDenied {
    param($Response, [string]$Label, [string]$Profile)
    $result = Get-Prop -Object $Response -Name "result"
    Assert-True ($null -ne $result) ("{0}: missing tool result" -f $Label)
    Assert-True ((Get-Prop -Object $result -Name "isError") -eq $true) ("{0}: expected isError=true" -f $Label)
    $structured = Get-Prop -Object $result -Name "structuredContent"
    Assert-True ($null -ne $structured) ("{0}: missing structuredContent" -f $Label)
    Assert-True ((Get-Prop -Object $structured -Name "ok") -eq $false) ("{0}: expected ok=false" -f $Label)
    Assert-True ((Get-Prop -Object $structured -Name "state") -eq "failed") ("{0}: expected state=failed" -f $Label)
    $err = Get-Prop -Object $structured -Name "error"
    Assert-True ($null -ne $err) ("{0}: missing structured error" -f $Label)
    Assert-True ((Get-Prop -Object $err -Name "code") -ceq "permission_denied") ("{0}: expected permission_denied, got {1}" -f $Label, (Get-Prop -Object $err -Name "code"))
    Assert-ZeroStructuredCount -Structured $structured -Name "images" -Label $Label
    Assert-ZeroStructuredCount -Structured $structured -Name "logs" -Label ("{0} (logs)" -f $Label)
    Assert-NoImageContent -Response $Response -Label $Label
    $text = Get-ToolText -Response $Response
    Assert-TextContains -Text $text -Needle "not permitted by JUMP policy" -Label $Label
    Assert-TextContains -Text $text -Needle ("profile: " + $Profile) -Label $Label
    Assert-TextNotContains -Text $text -Needle "unexpected" -Label ("{0}: denied script continued executing" -f $Label)
    Assert-TextNotContains -Text $text -Needle "[console]" -Label ("{0}: denied script returned console output" -f $Label)
}

function Assert-PureSuccess {
    param($Response, [string]$Expected, [string]$Label)
    $result = Get-Prop -Object $Response -Name "result"
    Assert-True ($null -ne $result) ("{0}: missing tool result" -f $Label)
    Assert-True ((Get-Prop -Object $result -Name "isError") -ne $true) ("{0}: unexpected isError" -f $Label)
    $text = Get-ToolText -Response $Response
    Assert-True ([string]::Equals($text, $Expected, [System.StringComparison]::Ordinal)) ("{0}: expected result {1}, got {2}" -f $Label, $Expected, $text)
    $structured = Get-Prop -Object $result -Name "structuredContent"
    Assert-True ((Get-Prop -Object $structured -Name "ok") -eq $true) ("{0}: expected ok=true" -f $Label)
    Assert-True ((Get-Prop -Object $structured -Name "state") -ceq "completed") ("{0}: expected state=completed" -f $Label)
    Assert-ZeroStructuredCount -Structured $structured -Name "images" -Label $Label
    Assert-ZeroStructuredCount -Structured $structured -Name "logs" -Label ("{0} (logs)" -f $Label)
    Assert-NoImageContent -Response $Response -Label $Label
}

function Initialize-McpSession {
    param($Session, [string]$ClientName = "jump-dist-test")
    $Session["ClientName"] = $ClientName
    $init = Send-McpRequest -Session $Session -Method "initialize" -Params @{
        protocolVersion = "2025-06-18"
        capabilities    = @{}
        clientInfo      = @{ name = $ClientName; version = "0.1.0" }
    }
    $result = Get-Prop -Object $init -Name "result"
    Assert-True ($null -ne $result) ("initialize failed: {0}" -f ($init | ConvertTo-Json -Compress -Depth 12))
    Assert-True ((Get-Prop -Object (Get-Prop -Object $result -Name "serverInfo") -Name "name") -eq "jump") "initialize: serverInfo.name must be jump"
    $protocol = [string](Get-Prop -Object $result -Name "protocolVersion")
    Assert-True (-not [string]::IsNullOrWhiteSpace($protocol)) "initialize: missing protocolVersion"
    $instructions = [string](Get-Prop -Object $result -Name "instructions")
    Assert-TextContains -Text $instructions -Needle "Active trusted policy:" -Label "initialize.instructions"
    Send-McpNotification -Session $Session -Method "notifications/initialized" -Params @{}
    return $init
}

function Assert-ToolsList {
    param($Session)
    $resp = Send-McpRequest -Session $Session -Method "tools/list" -Params @{}
    $result = Get-Prop -Object $resp -Name "result"
    Assert-True ($null -ne $result) ("tools/list failed: {0}" -f ($resp | ConvertTo-Json -Compress -Depth 12))
    $tools = @(Get-Prop -Object $result -Name "tools")
    Assert-True ($tools.Count -eq 4) ("tools/list: expected exactly 4 tools, got {0}" -f $tools.Count)
    $byName = @{}
    foreach ($tool in $tools) {
        $byName[[string](Get-Prop -Object $tool -Name "name")] = $tool
    }
    Assert-True ($byName.ContainsKey("execute")) "tools/list: missing execute"
    Assert-True ($byName.ContainsKey("help")) "tools/list: missing help"
    Assert-True ($byName.ContainsKey("starting")) "tools/list: missing starting"
    Assert-True ($byName.ContainsKey("done")) "tools/list: missing done"
    $execute = $byName["execute"]
    $help = $byName["help"]
    $starting = $byName["starting"]
    $done = $byName["done"]
    $execAnnotations = Get-Prop -Object $execute -Name "annotations"
    Assert-True ((Get-Prop -Object $execAnnotations -Name "readOnlyHint") -eq $false) "execute annotation readOnlyHint should be false"
    Assert-True ((Get-Prop -Object $execAnnotations -Name "destructiveHint") -eq $true) "execute annotation destructiveHint should be true"
    $helpAnnotations = Get-Prop -Object $help -Name "annotations"
    Assert-True ((Get-Prop -Object $helpAnnotations -Name "readOnlyHint") -eq $true) "help annotation readOnlyHint should be true"
    Assert-True ((Get-Prop -Object $helpAnnotations -Name "destructiveHint") -eq $false) "help annotation destructiveHint should be false"
    $startingAnnotations = Get-Prop -Object $starting -Name "annotations"
    Assert-True ((Get-Prop -Object $startingAnnotations -Name "readOnlyHint") -eq $false) "starting annotation readOnlyHint should be false"
    Assert-True ((Get-Prop -Object $startingAnnotations -Name "destructiveHint") -eq $false) "starting annotation destructiveHint should be false"
    Assert-True ((Get-Prop -Object $startingAnnotations -Name "idempotentHint") -eq $true) "starting annotation idempotentHint should be true"
    $doneAnnotations = Get-Prop -Object $done -Name "annotations"
    Assert-True ((Get-Prop -Object $doneAnnotations -Name "readOnlyHint") -eq $false) "done annotation readOnlyHint should be false"
    Assert-True ((Get-Prop -Object $doneAnnotations -Name "destructiveHint") -eq $false) "done annotation destructiveHint should be false"
    Assert-True ((Get-Prop -Object $doneAnnotations -Name "idempotentHint") -eq $true) "done annotation idempotentHint should be true"
    Assert-True ($null -ne (Get-Prop -Object (Get-Prop -Object $execute -Name "inputSchema") -Name "properties")) "execute inputSchema properties missing"
    Pass "tools/list returns execute + help + starting + done with expected annotations"
}

function Get-HelpText {
    param($Session)
    $resp = Invoke-ToolCall -Session $Session -Name "help" -Arguments @{}
    $result = Get-Prop -Object $resp -Name "result"
    Assert-True ($null -ne $result) ("help call failed: {0}" -f ($resp | ConvertTo-Json -Compress -Depth 12))
    Assert-True ((Get-Prop -Object $result -Name "isError") -ne $true) "help call returned isError"
    Assert-NoImageContent -Response $resp -Label "help"
    return (Get-ToolText -Response $resp)
}

function Test-HelpOutput {
    param([string]$ExePath)
    $psi = New-ProcessStartInfo -FileName $ExePath -Arguments "--help" -WorkingDirectory $script:TempRoot
    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    if (-not $proc.Start()) { Fail "--help process failed to start" }
    $stdoutTask = $proc.StandardOutput.ReadToEndAsync()
    $stderrTask = $proc.StandardError.ReadToEndAsync()
    if (-not $proc.WaitForExit(10000)) {
        try { $proc.Kill() } catch {}
        Fail "--help timed out"
    }
    $stdout = ""
    $stderr = ""
    if ($stdoutTask.Wait(2000)) { $stdout = [string]$stdoutTask.Result }
    if ($stderrTask.Wait(2000)) { $stderr = [string]$stderrTask.Result }
    $code = $proc.ExitCode
    $proc.Dispose()
    Assert-True ($code -eq 0) ("--help exit code was {0}" -f $code)
    foreach ($needle in @("JUMP", "Usage:", "mcp", "agent", "bench", "repl", "doctor", "models", "apps")) {
        Assert-TextContains -Text $stdout -Needle $needle -Label "--help stdout"
    }
    Assert-True ([string]::IsNullOrWhiteSpace($stderr)) ("--help wrote to stderr: {0}" -f $stderr)
    Pass "--help exits 0 and lists JUMP commands"
}

function Test-ReportedLabelLine {
    param([string]$Line, [string]$ExpectedClient)
    $prefix = '[jump] MCP client reported label (unverified): "Reported: '
    if (-not $Line.StartsWith($prefix, [System.StringComparison]::Ordinal)) { return $false }
    if (-not $Line.EndsWith('"', [System.StringComparison]::Ordinal)) { return $false }
    $label = $Line.Substring($prefix.Length, $Line.Length - $prefix.Length - 1)
    # "Reported: " (10 chars) plus at most 18 chars matches the 28-char overlay cap.
    if ($label.Length -lt 1 -or $label.Length -gt 18) { return $false }
    foreach ($ch in $label.ToCharArray()) {
        $code = [int]$ch
        if ($code -lt 32 -or $code -gt 126) { return $false }
    }
    if (-not [string]::IsNullOrEmpty($ExpectedClient)) {
        $compactLabel = $label.Replace(" ", "")
        $compactClient = $ExpectedClient.Replace(" ", "")
        $compareLen = [Math]::Min(9, [Math]::Min($compactLabel.Length, $compactClient.Length))
        if ($compareLen -gt 0) {
            $labelHead = $compactLabel.Substring(0, $compareLen)
            $clientHead = $compactClient.Substring(0, $compareLen)
            if (-not [string]::Equals($labelHead, $clientHead, [System.StringComparison]::Ordinal)) { return $false }
        }
    }
    return $true
}

function Assert-ServerStderrClean {
    param($Session, [string]$Label, [string]$ExpectedStderr = "")
    $stderr = ""
    if ($null -ne $Session.StderrTask -and $Session.StderrTask.Status -eq [System.Threading.Tasks.TaskStatus]::RanToCompletion) {
        $stderr = [string]$Session.StderrTask.Result
    } else {
        $stderr = $Session.Stderr
    }
    $trimmed = $stderr.Trim()
    $clientName = ""
    if ($Session.ContainsKey("ClientName")) { $clientName = [string]$Session["ClientName"] }
    $matchedExpected = $false
    $labelLines = 0
    if (-not [string]::IsNullOrEmpty($trimmed)) {
        foreach ($line in @($trimmed -split "`r?`n")) {
            if ([string]::IsNullOrWhiteSpace($line)) { continue }
            if (-not [string]::IsNullOrEmpty($ExpectedStderr) -and $line.IndexOf($ExpectedStderr, [System.StringComparison]::Ordinal) -ge 0) {
                $matchedExpected = $true
                continue
            }
            if (Test-ReportedLabelLine -Line $line -ExpectedClient $clientName) {
                $labelLines++
                if ($labelLines -le 1) { continue }
            }
            Fail ("{0}: unexpected server stderr line: {1}" -f $Label, $line)
        }
    }
    if (-not [string]::IsNullOrEmpty($ExpectedStderr)) {
        Assert-True $matchedExpected ("{0}: server stderr: expected {1}, got: {2}" -f $Label, $ExpectedStderr, $trimmed)
    }
    Assert-True ($trimmed -notmatch "(?i)\b(?:panicked|panic|backtrace)\b") ("{0}: server stderr reported panic: {1}" -f $Label, $trimmed)
}

function Close-AndCheckSession {
    param($Session, [string]$Label, [string]$ExpectedStderr = "")
    Stop-McpServer -Session $Session
    Assert-True ($null -ne $Session.ExitCode) ("{0}: server did not exit after stdin close" -f $Label)
    Assert-ServerStderrClean -Session $Session -Label $Label -ExpectedStderr $ExpectedStderr
}

try {
    $ExePath = Resolve-Exe -Requested $Exe
    $hash = (Get-FileHash -LiteralPath $ExePath -Algorithm SHA256).Hash
    $item = Get-Item -LiteralPath $ExePath
    Write-Host ("Executable: {0}" -f $ExePath)
    Write-Host ("SHA256: {0}" -f $hash)
    Write-Host ("Bytes: {0}  ModifiedUtc: {1:o}" -f $item.Length, $item.LastWriteTimeUtc)
    Assert-True ($hash -match '^[0-9A-F]{64}$') "SHA256 hash format is invalid"
    Pass "executable SHA256 computed"

    $script:TempRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("jump-mcp-test-" + [Guid]::NewGuid().ToString("N"))
    [void](New-Item -ItemType Directory -Path $script:TempRoot -Force)

    Test-HelpOutput -ExePath $ExePath

    # ------------------------------------------------------------------
    # 1) Default (missing JUMP_PROFILE -> observe, no allowlist)
    # ------------------------------------------------------------------
    $s1 = Start-McpServer -ExePath $ExePath
    [void](Initialize-McpSession -Session $s1)
    Pass "initialize handshake negotiated protocol and reported active policy"
    Assert-ToolsList -Session $s1

    $helpText = Get-HelpText -Session $s1
    Assert-TextContains -Text $helpText -Needle "MCP server policy and request limits" -Label "help text"
    Assert-TextContains -Text $helpText -Needle "Effective ``JUMP_PROFILE``: ``observe``" -Label "help text"
    Assert-TextContains -Text $helpText -Needle "Effective ``JUMP_ALLOWED_OPS``: (not set)" -Label "help text"
    Assert-TextContains -Text $helpText -Needle "Configuration: valid" -Label "help text"
    Assert-TextContains -Text $helpText -Needle "Explicit start/finish lifecycle" -Label "help lifecycle docs"
    Assert-TextContains -Text $helpText -Needle "JUMP_OVERLAY_SHOW_ACTIONS" -Label "help overlay actions opt-in"
    Pass "help returns API reference and active observe policy"

    # Invalid input must fail without invoking a script or returning images.
    $invalidField = Invoke-ToolCall -Session $s1 -Name "execute" -Arguments @{ code = "return 1;"; profile = "autonomous" }
    Assert-ToolError -Response $invalidField -Label "execute unknown field"
    Pass "execute rejects unknown request fields"

    $missingCode = Invoke-ToolCall -Session $s1 -Name "execute" -Arguments @{}
    Assert-ToolError -Response $missingCode -Label "execute missing code"
    Pass "execute rejects missing code"

    $badTimeout = Invoke-ToolCall -Session $s1 -Name "execute" -Arguments @{ code = "return 1;"; timeoutMs = 1 }
    Assert-ToolError -Response $badTimeout -Label "execute bad timeout"
    $badTimeoutText = Get-ToolText -Response $badTimeout
    if (-not [string]::IsNullOrEmpty($badTimeoutText)) {
        Assert-TextContains -Text $badTimeoutText -Needle "timeoutMs" -Label "execute bad timeout text"
    }
    Pass "execute rejects out-of-range timeoutMs"

    $oversized = "a" * (64 * 1024 + 1)
    $oversizedResp = Invoke-ToolCall -Session $s1 -Name "execute" -Arguments @{ code = $oversized; timeoutMs = 1000 }
    Assert-ToolError -Response $oversizedResp -Label "execute oversized script"
    $oversizedText = Get-ToolText -Response $oversizedResp
    if (-not [string]::IsNullOrEmpty($oversizedText)) {
        Assert-TextContains -Text $oversizedText -Needle "script too large" -Label "execute oversized text"
    }
    Pass "execute rejects oversized scripts early"

    # Pure JS succeeds without acquiring desktop control, hooks, overlay, or capture.
    $pure = Invoke-ToolCall -Session $s1 -Name "execute" -Arguments @{ code = "return 2 + 2;"; timeoutMs = 5000 }
    Assert-PureSuccess -Response $pure -Expected "4" -Label "execute pure JS"
    Pass "execute pure JavaScript succeeds with no images or console logs"

    # Lifecycle argument validation and desktop-free `done` are safe before any starting call.
    $badStart = Invoke-ToolCall -Session $s1 -Name "starting" -Arguments @{ profile = "autonomous" }
    Assert-ToolError -Response $badStart -Label "starting unknown field"
    $badDone = Invoke-ToolCall -Session $s1 -Name "done" -Arguments @{ force = $true }
    Assert-ToolError -Response $badDone -Label "done unknown field"
    $doneIdle = Invoke-ToolCall -Session $s1 -Name "done" -Arguments @{}
    $doneIdleResult = Get-Prop -Object $doneIdle -Name "result"
    Assert-True ($null -ne $doneIdleResult -and (Get-Prop -Object $doneIdleResult -Name "isError") -ne $true) "done without starting failed"
    Assert-TextContains -Text (Get-ToolText -Response $doneIdle) -Needle "done" -Label "done without starting"
    $doneIdleStructured = Get-Prop -Object $doneIdleResult -Name "structuredContent"
    Assert-True ((Get-Prop -Object $doneIdleStructured -Name "ok") -eq $true) "done structuredContent.ok"
    Assert-True ((Get-Prop -Object $doneIdleStructured -Name "active") -eq $false) "done structuredContent.active"
    Pass "starting/done reject unknown fields; done is safe/idempotent without starting"

    # Missing grant (default observe): interaction and capture are denied before desktop init.
    $deniedObserve = Invoke-ToolCall -Session $s1 -Name "execute" -Arguments @{
        code      = "await jump.click(1, 1, {screen:true}); await jump.screenshot(); return 'unexpected';"
        timeoutMs = 5000
    }
    Assert-PolicyDenied -Response $deniedObserve -Label "observe click/screenshot denial" -Profile "observe"
    Pass "default observe denies click/screenshot with no images, logs, or desktop effects"

    Close-AndCheckSession -Session $s1 -Label "observe session"
    Pass "observe session exited cleanly with no unexpected stderr"

    # ------------------------------------------------------------------
    # 2) Restricted observe allowlist (help only; cannot grant actions)
    # ------------------------------------------------------------------
    $s2 = Start-McpServer -ExePath $ExePath -Environment @{
        JUMP_PROFILE     = "observe"
        JUMP_ALLOWED_OPS = "help"
    }
    [void](Initialize-McpSession -Session $s2 -ClientName "jump-dist-restricted")
    $helptext2 = Get-HelpText -Session $s2
    Assert-TextContains -Text $helptext2 -Needle "Effective ``JUMP_PROFILE``: ``observe``" -Label "restricted help"
    Assert-TextContains -Text $helptext2 -Needle "Effective ``JUMP_ALLOWED_OPS``: help" -Label "restricted help"
    Assert-TextContains -Text $helptext2 -Needle "Configuration: valid" -Label "restricted help"
    $deniedScreenshot = Invoke-ToolCall -Session $s2 -Name "execute" -Arguments @{
        code      = "await jump.screenshot(); return 'unexpected';"
        timeoutMs = 5000
    }
    Assert-PolicyDenied -Response $deniedScreenshot -Label "restricted screenshot denial" -Profile "observe"
    Pass "restricted observe allowlist denies screenshot with no images, logs, or capture"

    $pure2 = Invoke-ToolCall -Session $s2 -Name "execute" -Arguments @{ code = "return 6 * 7;"; timeoutMs = 5000 }
    Assert-PureSuccess -Response $pure2 -Expected "42" -Label "restricted execute pure JS"
    Pass "restricted session pure JavaScript still needs no desktop state"

    Close-AndCheckSession -Session $s2 -Label "restricted observe session"
    Pass "restricted observe session exited cleanly with no unexpected stderr"

    # ------------------------------------------------------------------
    # 3) Supervised with missing high-impact grant
    # ------------------------------------------------------------------
    $s3 = Start-McpServer -ExePath $ExePath -Environment @{ JUMP_PROFILE = "supervised" }
    [void](Initialize-McpSession -Session $s3 -ClientName "jump-dist-supervised")
    $helptext3 = Get-HelpText -Session $s3
    Assert-TextContains -Text $helptext3 -Needle "Effective ``JUMP_PROFILE``: ``supervised``" -Label "supervised help"
    Assert-TextContains -Text $helptext3 -Needle "Effective ``JUMP_ALLOWED_OPS``: (not set)" -Label "supervised help"
    $deniedLaunch = Invoke-ToolCall -Session $s3 -Name "execute" -Arguments @{
        code      = "await jump.launch('notepad'); return 'unexpected';"
        timeoutMs = 5000
    }
    Assert-PolicyDenied -Response $deniedLaunch -Label "supervised launch denial" -Profile "supervised"
    Pass "supervised without JUMP_ALLOWED_OPS denies launch with no desktop effects"

    Close-AndCheckSession -Session $s3 -Label "supervised session"
    Pass "supervised session exited cleanly with no unexpected stderr"

    # ------------------------------------------------------------------
    # 4) Invalid policy configuration fails closed
    # ------------------------------------------------------------------
    $s4 = Start-McpServer -ExePath $ExePath -Environment @{
        JUMP_PROFILE     = "invalid-profile"
        JUMP_ALLOWED_OPS = "click,not_an_op"
    }
    [void](Initialize-McpSession -Session $s4 -ClientName "jump-dist-invalid-policy")
    $helptext4 = Get-HelpText -Session $s4
    Assert-TextContains -Text $helptext4 -Needle "Configuration: INVALID" -Label "invalid config help"
    Assert-TextContains -Text $helptext4 -Needle "all operations fail closed" -Label "invalid config help"
    $closed = Invoke-ToolCall -Session $s4 -Name "execute" -Arguments @{ code = "return 1;"; timeoutMs = 5000 }
    Assert-ToolError -Response $closed -Label "invalid config execute"
    $closedText = Get-ToolText -Response $closed
    Assert-TextContains -Text $closedText -Needle "JUMP policy configuration error" -Label "invalid config execute text"
    $invalidStart = Invoke-ToolCall -Session $s4 -Name "starting" -Arguments @{}
    Assert-ToolError -Response $invalidStart -Label "invalid config starting"
    Assert-TextContains -Text (Get-ToolText -Response $invalidStart) -Needle "JUMP policy configuration error" -Label "invalid config starting text"
    Pass "invalid policy configuration fails closed for execute and starting with no desktop effects"

    Close-AndCheckSession -Session $s4 -Label "invalid policy session" -ExpectedStderr "MCP policy configuration error"
    Pass "invalid policy session exited cleanly and logged only expected diagnostics"

    Write-Host ("PASS: {0} checks passed. SHA256={1}" -f $script:Passed, $hash)
    exit 0
}
catch {
    Write-Error $_.Exception.Message
    exit 1
}
finally {
    foreach ($session in @($script:Sessions)) {
        if ($null -ne $session) {
            try { Stop-McpServer -Session $session } catch {}
        }
    }
    if ($null -ne $script:TempRoot -and (Test-Path -LiteralPath $script:TempRoot)) {
        if ($KeepTemp) {
            Write-Host ("Kept temp directory: {0}" -f $script:TempRoot)
        } else {
            try { Remove-Item -LiteralPath $script:TempRoot -Recurse -Force } catch {}
        }
    }
}
