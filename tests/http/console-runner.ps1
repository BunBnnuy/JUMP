param(
    [Parameter(Mandatory = $true)][string]$JumpExe,
    [Parameter(Mandatory = $true)][string]$TriggerFile,
    [Parameter(Mandatory = $true)][string]$ResultFile,
    [Parameter(Mandatory = $true)][string]$ArgumentString,
    [int]$WaitMs = 15000
)
$ErrorActionPreference = 'Stop'
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class JumpConsoleSignal {
    [DllImport("kernel32.dll", SetLastError = true)] public static extern bool SetConsoleCtrlHandler(IntPtr handler, bool add);
    [DllImport("kernel32.dll", SetLastError = true)] public static extern bool GenerateConsoleCtrlEvent(uint ctrlEvent, uint processGroupId);
}
"@
$psi = New-Object System.Diagnostics.ProcessStartInfo
$psi.FileName = $JumpExe
$psi.Arguments = $ArgumentString
$psi.UseShellExecute = $false
# Clear any inherited "ignore CTRL+C" attribute so the child starts with
# normal CTRL_C processing, then make only this runner ignore it.
[void][JumpConsoleSignal]::SetConsoleCtrlHandler([IntPtr]::Zero, $false)
$p = [System.Diagnostics.Process]::Start($psi)
[void][JumpConsoleSignal]::SetConsoleCtrlHandler([IntPtr]::Zero, $true)
[Console]::Out.WriteLine('PID ' + $p.Id)
[Console]::Out.Flush()
$deadline = [DateTime]::UtcNow.AddSeconds(15)
while (-not [System.IO.File]::Exists($TriggerFile) -and [DateTime]::UtcNow -lt $deadline -and -not $p.HasExited) {
    Start-Sleep -Milliseconds 50
}
$status = 'not-triggered'
if (-not $p.HasExited) {
    [void][JumpConsoleSignal]::SetConsoleCtrlHandler([IntPtr]::Zero, $true)
    $ok = [JumpConsoleSignal]::GenerateConsoleCtrlEvent(0, 0)
    $status = if ($ok) { 'signal-sent' } else { 'signal-failed:' + [System.Runtime.InteropServices.Marshal]::GetLastWin32Error() }
}
$exited = $p.WaitForExit($WaitMs)
if (-not $exited) {
    try { $p.Kill() } catch {}
    [System.IO.File]::WriteAllText($ResultFile, $status + ' timeout')
} else {
    [System.IO.File]::WriteAllText($ResultFile, $status + ' exit=' + $p.ExitCode)
}
