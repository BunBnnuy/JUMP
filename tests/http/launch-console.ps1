param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [Parameter(Mandatory = $true)][string]$Stdout,
    [Parameter(Mandatory = $true)][string]$Stderr,
    [Parameter(Mandatory = $true)][string]$ExitFile,
    [Parameter(Mandatory = $true)][string]$ArgumentString
)
$ErrorActionPreference = 'Stop'
$code = @"
using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

public static class JumpConsoleLauncher {
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct STARTUPINFO {
        public int cb;
        public string lpReserved;
        public string lpDesktop;
        public string lpTitle;
        public int dwX, dwY, dwXSize, dwYSize, dwXCountChars, dwYCountChars, dwFillAttribute, dwFlags;
        public short wShowWindow, cbReserved2;
        public IntPtr lpReserved2, hStdInput, hStdOutput, hStdError;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct PROCESS_INFORMATION { public IntPtr hProcess, hThread; public int dwProcessId, dwThreadId; }
    [StructLayout(LayoutKind.Sequential)]
    struct SECURITY_ATTRIBUTES { public int nLength; public IntPtr lpSecurityDescriptor; public bool bInheritHandle; }

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern bool CreateProcess(string app, StringBuilder cmd, IntPtr pa, IntPtr ta, bool inherit, uint flags,
        IntPtr env, string cwd, ref STARTUPINFO si, out PROCESS_INFORMATION pi);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern IntPtr CreateFile(string name, uint access, uint share, ref SECURITY_ATTRIBUTES sa, uint disp, uint flags, IntPtr tmpl);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr h);
    [DllImport("kernel32.dll")] static extern uint WaitForSingleObject(IntPtr h, uint ms);
    [DllImport("kernel32.dll")] static extern bool GetExitCodeProcess(IntPtr h, out uint code);

    static IntPtr OpenInheritable(string path, uint access) {
        var sa = new SECURITY_ATTRIBUTES { nLength = Marshal.SizeOf(typeof(SECURITY_ATTRIBUTES)), bInheritHandle = true };
        IntPtr h = CreateFile(path, access, 3, ref sa, 2, 0x80, IntPtr.Zero); // share R/W, CREATE_ALWAYS, NORMAL
        if (h == new IntPtr(-1)) throw new Exception("CreateFile failed: " + Marshal.GetLastWin32Error());
        return h;
    }

    public static int Run(string exe, string args, string stdoutPath, string stderrPath, string workDir) {
        IntPtr hOut = OpenInheritable(stdoutPath, 0x40000000);
        IntPtr hErr = OpenInheritable(stderrPath, 0x40000000);
        IntPtr hIn = OpenInheritable("NUL", 0x80000000);
        var si = new STARTUPINFO();
        si.cb = Marshal.SizeOf(typeof(STARTUPINFO));
        si.dwFlags = 0x100; // STARTF_USESTDHANDLES
        si.hStdInput = hIn; si.hStdOutput = hOut; si.hStdError = hErr;
        var sb = new StringBuilder("\"" + exe + "\" " + args);
        PROCESS_INFORMATION pi;
        const uint CREATE_NEW_CONSOLE = 0x00000010;
        bool ok = CreateProcess(exe, sb, IntPtr.Zero, IntPtr.Zero, true, CREATE_NEW_CONSOLE, IntPtr.Zero, workDir, ref si, out pi);
        CloseHandle(hIn); CloseHandle(hOut); CloseHandle(hErr);
        if (!ok) throw new Exception("CreateProcess failed: " + Marshal.GetLastWin32Error());
        Console.Out.WriteLine(pi.dwProcessId);
        Console.Out.Flush();
        WaitForSingleObject(pi.hProcess, 0xFFFFFFFF);
        uint exitCode;
        GetExitCodeProcess(pi.hProcess, out exitCode);
        CloseHandle(pi.hThread); CloseHandle(pi.hProcess);
        return unchecked((int)exitCode);
    }
}
"@
Add-Type -TypeDefinition $code
$codeExit = [JumpConsoleLauncher]::Run($Exe, $ArgumentString, $Stdout, $Stderr, (Split-Path -Parent $Exe))
[System.IO.File]::WriteAllText($ExitFile, [string]$codeExit)
