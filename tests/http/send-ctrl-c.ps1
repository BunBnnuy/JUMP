param(
    [Parameter(Mandatory = $true)][int]$ProcessId,
    [uint32]$CtrlEvent = 0,
    [uint32]$ProcessGroup = 0,
    [int]$WaitMs = 4000,
    [switch]$NoIgnore
)
$ErrorActionPreference = 'Stop'
Add-Type @"
using System;
using System.Runtime.InteropServices;
using System.Threading;
public static class JumpCtrlSender {
    [DllImport("kernel32.dll", SetLastError = true)] static extern bool FreeConsole();
    [DllImport("kernel32.dll", SetLastError = true)] static extern bool AttachConsole(uint processId);
    [DllImport("kernel32.dll", SetLastError = true)] static extern bool SetConsoleCtrlHandler(IntPtr handler, bool add);
    [DllImport("kernel32.dll", SetLastError = true)] static extern bool GenerateConsoleCtrlEvent(uint ctrlEvent, uint processGroupId);
    [DllImport("kernel32.dll", SetLastError = true)] static extern IntPtr OpenProcess(uint access, bool inherit, uint processId);
    [DllImport("kernel32.dll", SetLastError = true)] static extern uint WaitForSingleObject(IntPtr handle, uint ms);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr handle);
    public static string Send(uint processId, uint ctrlEvent, uint group, int waitMs, bool ignore) {
        bool freed = FreeConsole();
        bool attached = AttachConsole(processId);
        int attachErr = Marshal.GetLastWin32Error();
        if (!attached) {
            return "AttachConsole failed: " + attachErr;
        }
        bool ignored = ignore ? SetConsoleCtrlHandler(IntPtr.Zero, true) : false;
        IntPtr h = OpenProcess(0x00100000, false, processId);
        bool ok = GenerateConsoleCtrlEvent(ctrlEvent, group);
        int err = Marshal.GetLastWin32Error();
        uint waitResult = 0xFFFFFFFF;
        if (ok && h != IntPtr.Zero) {
            waitResult = WaitForSingleObject(h, (uint)waitMs);
        }
        if (h != IntPtr.Zero) CloseHandle(h);
        return (ok ? "sent" : ("GenerateConsoleCtrlEvent failed: " + err))
            + " (free=" + freed + " attached=" + attached + " attachErr=" + attachErr
            + " ignored=" + ignored + " event=" + ctrlEvent + " group=" + group
            + " waitResult=" + waitResult + ")";
    }
}
"@
[Console]::Out.WriteLine([JumpCtrlSender]::Send([uint32]$ProcessId, $CtrlEvent, $ProcessGroup, $WaitMs, (-not $NoIgnore)))
