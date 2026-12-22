#requires -Version 5.1
<#
.SYNOPSIS
    Safely verifies the JUMP v0.0.2 release template in isolated temporary folders.

.DESCRIPTION
    Runs package.ps1 with a harmless Windows x64 dummy payload (PING.EXE renamed
    to jump.exe) and exercises the real install.cmd / uninstall.cmd entry points.
    Every child process receives a temporary LOCALAPPDATA path containing spaces;
    the real LocalAppData directory is never used. No network, administrator
    rights, desktop control, or real JUMP installation is involved.

    Covered scenarios:
      - ZIP layout, sidecar SHA-256, paths with spaces
      - fresh per-user install and manifest verification
      - refusal to overwrite an existing install or unrelated folder
      - refusal to uninstall while jump.exe is running (without killing it)
      - uninstall removes only verified owned files and preserves shared data,
        other version folders, and unlisted files
      - package rejects a non-PE payload; installer rejects a tampered payload
      - optional smoke test with a real jump.exe passed via -JumpBinary

.PARAMETER JumpBinary
    Optional path to a real Windows x64 jump.exe. When supplied, it is packaged,
    installed into a separate temporary LocalAppData path, checked with the
    noninteractive --version/--help commands, and uninstalled.

.PARAMETER KeepTemp
    Keep the isolated temporary test tree for inspection.
#>
[CmdletBinding()]
param(
    [string]$JumpBinary = "",
    [switch]$KeepTemp
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression.FileSystem

$script:Passed = 0
$script:TempRoot = $null
$script:ChildProcesses = New-Object System.Collections.ArrayList
$script:Utf8 = New-Object System.Text.UTF8Encoding($false)
$script:WinPsModulePath = (Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\Modules') + ';' + (Join-Path $env:ProgramFiles 'WindowsPowerShell\Modules')

function Pass {
    param([string]$Message)
    $script:Passed++
    Write-Host ("[PASS] " + $Message)
}

function Fail {
    param([string]$Message)
    throw ("FAIL: " + $Message)
}

function Assert-True {
    param([bool]$Condition, [string]$Message)
    if (-not $Condition) { Fail $Message }
}

function Assert-Equals {
    param([string]$Actual, [string]$Expected, [string]$Label)
    if (-not [string]::Equals($Actual, $Expected, [System.StringComparison]::Ordinal)) {
        Fail ("{0}: expected '{1}', got '{2}'" -f $Label, $Expected, $Actual)
    }
}

function Assert-Contains {
    param([string]$Text, [string]$Needle, [string]$Label)
    if ($null -eq $Text -or $Text.IndexOf($Needle, [System.StringComparison]::OrdinalIgnoreCase) -lt 0) {
        Fail ("{0}: expected output to contain '{1}', got:`n{2}" -f $Label, $Needle, $Text)
    }
}

function Get-Sha256 {
    param([string]$Path)
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Write-Utf8 {
    param([string]$Path, [string]$Text)
    [System.IO.File]::WriteAllText($Path, $Text, $script:Utf8)
}

function Invoke-ChildProcess {
    param(
        [Parameter(Mandatory = $true)][string]$FileName,
        [Parameter(Mandatory = $true)][string]$Arguments,
        [Parameter(Mandatory = $true)][string]$WorkingDirectory,
        [hashtable]$Environment = @{},
        [int]$TimeoutMs = 60000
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
    foreach ($key in $Environment.Keys) {
        $psi.EnvironmentVariables[[string]$key] = [string]$Environment[$key]
    }

    $process = New-Object System.Diagnostics.Process
    $process.StartInfo = $psi
    if (-not $process.Start()) {
        Fail ("Could not start process: {0}" -f $FileName)
    }
    try { $process.StandardInput.Close() } catch {}
    $stdoutTask = $process.StandardOutput.ReadToEndAsync()
    $stderrTask = $process.StandardError.ReadToEndAsync()
    if (-not $process.WaitForExit($TimeoutMs)) {
        try { $process.Kill() } catch {}
        $process.Dispose()
        Fail ("Process timed out after {0} ms: {1} {2}" -f $TimeoutMs, $FileName, $Arguments)
    }

    $stdout = ""
    $stderr = ""
    if ($stdoutTask.Wait(5000)) { $stdout = [string]$stdoutTask.Result }
    if ($stderrTask.Wait(5000)) { $stderr = [string]$stderrTask.Result }
    $exitCode = $process.ExitCode
    $process.Dispose()
    return @{
        ExitCode = $exitCode
        StdOut   = $stdout
        StdErr   = $stderr
        Combined = ($stdout + "`n" + $stderr).Trim()
    }
}

function Invoke-CmdScript {
    param(
        [Parameter(Mandatory = $true)][string]$ScriptPath,
        [Parameter(Mandatory = $true)][string]$IsolatedLocalAppData,
        [Parameter(Mandatory = $true)][string]$WorkingDirectory
    )
    $tempPrefix = [System.IO.Path]::GetTempPath()
    if (-not $IsolatedLocalAppData.StartsWith($tempPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
        Fail ("Refusing to run installer/uninstaller with non-temporary LOCALAPPDATA: {0}" -f $IsolatedLocalAppData)
    }
    $cmdExe = Join-Path $env:SystemRoot 'System32\cmd.exe'
    $arguments = '/d /s /c ""' + $ScriptPath + '""'
    $environment = @{
        LOCALAPPDATA = $IsolatedLocalAppData
        JUMP_NO_PAUSE = '1'
        PSModulePath = $script:WinPsModulePath
    }
    return (Invoke-ChildProcess -FileName $cmdExe -Arguments $arguments -WorkingDirectory $WorkingDirectory -Environment $environment)
}

function Invoke-WindowsPowerShell {
    param(
        [Parameter(Mandatory = $true)][string]$ScriptPath,
        [Parameter(Mandatory = $true)][string]$ScriptArguments,
        [Parameter(Mandatory = $true)][string]$WorkingDirectory
    )
    $psExe = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $arguments = '-NoLogo -NoProfile -ExecutionPolicy Bypass -File "' + $ScriptPath + '" ' + $ScriptArguments
    $environment = @{ PSModulePath = $script:WinPsModulePath }
    return (Invoke-ChildProcess -FileName $psExe -Arguments $arguments -WorkingDirectory $WorkingDirectory -Environment $environment)
}

function Get-ZipFileEntries {
    param([string]$ZipPath)
    $zip = [System.IO.Compression.ZipFile]::OpenRead($ZipPath)
    try {
        $result = New-Object System.Collections.ArrayList
        foreach ($entry in $zip.Entries) {
            if (-not $entry.FullName.EndsWith('/')) {
                [void]$result.Add($entry.FullName.Replace('\', '/'))
            }
        }
        return @($result)
    }
    finally {
        $zip.Dispose()
    }
}

function Get-ChildNames {
    param([string]$Directory)
    return @(Get-ChildItem -LiteralPath $Directory -Force | ForEach-Object { $_.Name } | Sort-Object)
}

function Assert-ArrayEquals {
    param([string[]]$Actual, [string[]]$Expected, [string]$Label)
    $a = @($Actual | Sort-Object)
    $b = @($Expected | Sort-Object)
    if ($a.Count -ne $b.Count) {
        Fail ("{0}: expected [{1}], got [{2}]" -f $Label, ($b -join ', '), ($a -join ', '))
    }
    for ($i = 0; $i -lt $a.Count; $i++) {
        if (-not [string]::Equals($a[$i], $b[$i], [System.StringComparison]::Ordinal)) {
            Fail ("{0}: expected [{1}], got [{2}]" -f $Label, ($b -join ', '), ($a -join ', '))
        }
    }
}

function Stop-OwnedChild {
    param($Process)
    if ($null -eq $Process) { return }
    try {
        if (-not $Process.HasExited) {
            $Process.Kill()
            [void]$Process.WaitForExit(3000)
        }
    }
    catch {}
    try { $Process.Dispose() } catch {}
}

$exitCode = 0

try {
    $psExe = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $pingExe = Join-Path $env:SystemRoot 'System32\PING.EXE'
    if (-not (Test-Path -LiteralPath $psExe -PathType Leaf)) { Fail "Windows PowerShell 5.1 was not found: $psExe" }
    if (-not (Test-Path -LiteralPath $pingExe -PathType Leaf)) { Fail "Dummy x64 payload source was not found: $pingExe" }

    $repoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
    $packageScript = Join-Path $PSScriptRoot 'package.ps1'
    if (-not (Test-Path -LiteralPath $packageScript -PathType Leaf)) { Fail "package.ps1 not found: $packageScript" }

    $tempBase = [System.IO.Path]::GetTempPath()
    $script:TempRoot = Join-Path $tempBase ('JUMP Release Test ' + [Guid]::NewGuid().ToString('N'))
    [void][System.IO.Directory]::CreateDirectory($script:TempRoot)
    $workDir = Join-Path $script:TempRoot 'Working Dir With Spaces'
    [void][System.IO.Directory]::CreateDirectory($workDir)
    Write-Host ("Isolated test root: {0}" -f $script:TempRoot)

    # ------------------------------------------------------------------
    # 1) Build a ZIP with a harmless x64 dummy payload (PING.EXE as jump.exe)
    # ------------------------------------------------------------------
    $dummySourceDir = Join-Path $script:TempRoot 'Dummy Payload Source With Spaces'
    [void][System.IO.Directory]::CreateDirectory($dummySourceDir)
    $dummyPayload = Join-Path $dummySourceDir 'jump.exe'
    [System.IO.File]::Copy($pingExe, $dummyPayload, $false)
    $dummyHash = Get-Sha256 $dummyPayload

    $outputDir = Join-Path $script:TempRoot 'Output Folder With Spaces'
    $scriptArgs = '-BinaryPath "' + $dummyPayload + '" -OutputDirectory "' + $outputDir + '"'
    $pkg = Invoke-WindowsPowerShell -ScriptPath $packageScript -ScriptArguments $scriptArgs -WorkingDirectory $workDir
    Assert-True ($pkg.ExitCode -eq 0) ("package.ps1 failed with dummy payload:`n" + $pkg.Combined)
    $zipPath = Join-Path $outputDir 'JUMP-v0.0.2-windows-x64.zip'
    $shaPath = "$zipPath.sha256"
    Assert-True (Test-Path -LiteralPath $zipPath -PathType Leaf) "Packaged ZIP was not created."
    Assert-True (Test-Path -LiteralPath $shaPath -PathType Leaf) "Packaged ZIP checksum sidecar was not created."
    $zipHash = Get-Sha256 $zipPath
    $sidecarText = ([System.IO.File]::ReadAllText($shaPath)).Trim()
    Assert-Equals $sidecarText ("{0}  JUMP-v0.0.2-windows-x64.zip" -f $zipHash) "ZIP sidecar contents"

    $entries = @(Get-ZipFileEntries -ZipPath $zipPath)
    $expectedEntries = @(
        'JUMP-v0.0.2-windows-x64/README.md',
        'JUMP-v0.0.2-windows-x64/VERSION',
        'JUMP-v0.0.2-windows-x64/SHA256SUMS.txt',
        'JUMP-v0.0.2-windows-x64/install.cmd',
        'JUMP-v0.0.2-windows-x64/install.ps1',
        'JUMP-v0.0.2-windows-x64/uninstall.cmd',
        'JUMP-v0.0.2-windows-x64/uninstall.ps1',
        'JUMP-v0.0.2-windows-x64/payload/jump.exe'
    )
    Assert-ArrayEquals -Actual $entries -Expected $expectedEntries -Label "ZIP entries"
    Pass "package.ps1 creates the versioned ZIP, sidecar, and expected file layout"

    $extractDir = Join-Path $script:TempRoot 'Extracted Package With Spaces'
    [void][System.IO.Directory]::CreateDirectory($extractDir)
    [System.IO.Compression.ZipFile]::ExtractToDirectory($zipPath, $extractDir)
    $packageRoot = Join-Path $extractDir 'JUMP-v0.0.2-windows-x64'
    $templateReadme = [System.IO.File]::ReadAllText((Join-Path $packageRoot 'README.md'))
    Assert-Contains $templateReadme 'JUMP v0.0.2' "README version"
    Assert-Contains $templateReadme 'JUMP\\0.0.2\\jump.exe' "README absolute path example"
    Assert-Contains $templateReadme '"mcp"' "README MCP argument"
    Assert-Contains $templateReadme '"JUMP_PROFILE": "autonomous"' "README autonomous example"
    Assert-Contains $templateReadme '.env' "README .env note"
    Assert-Contains $templateReadme 'SmartScreen' "README SmartScreen caution"
    Assert-Contains $templateReadme 'restart' "README client restart note"
    Pass "README contains the English install, MCP path/profile, .env, restart, and SmartScreen guidance"

    # ------------------------------------------------------------------
    # 2) Fresh install into an isolated LocalAppData path with spaces
    # ------------------------------------------------------------------
    $isolatedLocal = Join-Path $script:TempRoot 'Local App Data With Spaces'
    $sharedBase = Join-Path $isolatedLocal 'JUMP'
    $otherVersion = Join-Path $sharedBase '0.0.0'
    [void][System.IO.Directory]::CreateDirectory($otherVersion)
    Write-Utf8 (Join-Path $otherVersion 'keep.txt') 'other-version-sentinel'
    $cachePath = Join-Path $sharedBase 'apps-cache.json'
    Write-Utf8 $cachePath '{"version":2,"sentinel":"keep-this-cache"}'
    $userDataDir = Join-Path $sharedBase 'user-data'
    [void][System.IO.Directory]::CreateDirectory($userDataDir)
    $userSettings = Join-Path $userDataDir 'settings.json'
    Write-Utf8 $userSettings '{"sentinel":"keep-user-settings"}'

    $installCmd = Join-Path $packageRoot 'install.cmd'
    $result = Invoke-CmdScript -ScriptPath $installCmd -IsolatedLocalAppData $isolatedLocal -WorkingDirectory $workDir
    Assert-True ($result.ExitCode -eq 0) ("Fresh install failed:`n" + $result.Combined)
    Assert-Contains $result.Combined 'installed successfully' "Fresh install output"

    $targetDir = Join-Path $sharedBase '0.0.2'
    $installedExe = Join-Path $targetDir 'jump.exe'
    $manifestPath = Join-Path $targetDir 'install-manifest.json'
    Assert-True (Test-Path -LiteralPath $installedExe -PathType Leaf) "Installed jump.exe is missing."
    Assert-Equals (Get-Sha256 $installedExe) $dummyHash "Installed payload checksum"
    Assert-Contains $result.Combined $targetDir "Install output includes absolute target path"
    Assert-Contains $result.Combined '.env' "Install output explains .env"
    $installedFiles = @(Get-ChildNames -Directory $targetDir)
    Assert-ArrayEquals -Actual $installedFiles -Expected @('README.md', 'VERSION', 'install-manifest.json', 'jump.exe', 'uninstall.ps1') -Label "Installed file set"
    $manifest = ([System.IO.File]::ReadAllText($manifestPath)) | ConvertFrom-Json
    Assert-Equals ([string]$manifest.product) 'JUMP' "Manifest product"
    Assert-Equals ([string]$manifest.version) '0.0.2' "Manifest version"
    Assert-Equals ([string]$manifest.architecture) 'x64' "Manifest architecture"
    Assert-True (@($manifest.files).Count -eq 4) "Manifest should list exactly four owned payload files."
    Assert-ArrayEquals -Actual @(Get-ChildNames -Directory $sharedBase) -Expected @('0.0.0', '0.0.2', 'apps-cache.json', 'user-data') -Label "Shared base directory after install"
    Assert-Equals ([System.IO.File]::ReadAllText($cachePath)) '{"version":2,"sentinel":"keep-this-cache"}' "apps-cache.json preserved"
    Assert-Equals ([System.IO.File]::ReadAllText((Join-Path $otherVersion 'keep.txt'))) 'other-version-sentinel' "Other version preserved"
    Assert-Equals ([System.IO.File]::ReadAllText($userSettings)) '{"sentinel":"keep-user-settings"}' "User data preserved"
    Pass "install.cmd installs into isolated LocalAppData\JUMP\0.0.2 and preserves shared data"

    # 3) Refuse to overwrite the existing version installation
    $beforeHash = Get-Sha256 $installedExe
    $secondInstall = Invoke-CmdScript -ScriptPath $installCmd -IsolatedLocalAppData $isolatedLocal -WorkingDirectory $workDir
    Assert-True ($secondInstall.ExitCode -ne 0) "Second install over an existing installation should fail."
    Assert-Contains $secondInstall.Combined 'already' "Existing-install refusal message"
    Assert-Equals (Get-Sha256 $installedExe) $beforeHash "Existing installation unchanged"
    Assert-Equals ([System.IO.File]::ReadAllText($cachePath)) '{"version":2,"sentinel":"keep-this-cache"}' "Cache unchanged after refused reinstall"
    Assert-ArrayEquals -Actual @(Get-ChildNames -Directory $sharedBase) -Expected @('0.0.0', '0.0.2', 'apps-cache.json', 'user-data') -Label "No staging folder left after refused reinstall"
    Pass "Reinstall refuses to overwrite the existing version folder"

    # 4) Refuse to uninstall while the installed jump.exe is running; never kill it
    $runPsi = New-Object System.Diagnostics.ProcessStartInfo
    $runPsi.FileName = $installedExe
    $runPsi.Arguments = '-n 60 127.0.0.2'
    $runPsi.WorkingDirectory = $workDir
    $runPsi.UseShellExecute = $false
    $runPsi.CreateNoWindow = $true
    $runPsi.RedirectStandardOutput = $true
    $runPsi.RedirectStandardError = $true
    $runProc = New-Object System.Diagnostics.Process
    $runProc.StartInfo = $runPsi
    if (-not $runProc.Start()) { Fail "Could not start dummy installed process." }
    [void]$script:ChildProcesses.Add($runProc)
    if ($runProc.WaitForExit(250)) { Fail "Dummy installed process exited before the running-process check." }

    $uninstallCmd = Join-Path $packageRoot 'uninstall.cmd'
    $blockedUninstall = Invoke-CmdScript -ScriptPath $uninstallCmd -IsolatedLocalAppData $isolatedLocal -WorkingDirectory $workDir
    Assert-True ($blockedUninstall.ExitCode -ne 0) "Uninstall while jump.exe is running should fail."
    Assert-Contains $blockedUninstall.Combined 'running' "Running-process refusal message"
    Assert-True (-not $runProc.HasExited) "Uninstaller must not terminate the running process."
    Assert-True (Test-Path -LiteralPath $installedExe -PathType Leaf) "Installed jump.exe should remain when in use."
    Assert-True (Test-Path -LiteralPath $manifestPath -PathType Leaf) "Manifest should remain when uninstall is refused."
    Stop-OwnedChild -Process $runProc
    [void]$script:ChildProcesses.Remove($runProc)
    $runProc = $null
    Pass "Uninstall refuses while jump.exe is running, without killing the process"

    # 5) Uninstall removes only verified owned files; unlisted user files survive
    $customFile = Join-Path $targetDir 'custom-user-notes.txt'
    Write-Utf8 $customFile 'do-not-delete-this-user-file'
    $uninstallResult = Invoke-CmdScript -ScriptPath $uninstallCmd -IsolatedLocalAppData $isolatedLocal -WorkingDirectory $workDir
    Assert-True ($uninstallResult.ExitCode -eq 0) ("Uninstall failed:`n" + $uninstallResult.Combined)
    foreach ($owned in @('jump.exe', 'README.md', 'VERSION', 'uninstall.ps1', 'install-manifest.json')) {
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $targetDir $owned))) ("Owned file was not removed: {0}" -f $owned)
    }
    Assert-True (Test-Path -LiteralPath $customFile -PathType Leaf) "Unlisted user file must be preserved by uninstall."
    Assert-Equals ([System.IO.File]::ReadAllText($customFile)) 'do-not-delete-this-user-file' "Unlisted file contents"
    Assert-ArrayEquals -Actual @(Get-ChildNames -Directory $targetDir) -Expected @('custom-user-notes.txt') -Label "Remaining files in version folder"
    Assert-ArrayEquals -Actual @(Get-ChildNames -Directory $sharedBase) -Expected @('0.0.0', '0.0.2', 'apps-cache.json', 'user-data') -Label "Shared base directory after uninstall"
    Assert-Equals ([System.IO.File]::ReadAllText($cachePath)) '{"version":2,"sentinel":"keep-this-cache"}' "apps-cache.json after uninstall"
    Assert-Equals ([System.IO.File]::ReadAllText((Join-Path $otherVersion 'keep.txt'))) 'other-version-sentinel' "Other version after uninstall"
    Assert-Equals ([System.IO.File]::ReadAllText($userSettings)) '{"sentinel":"keep-user-settings"}' "User settings after uninstall"

    $noManifest = Invoke-CmdScript -ScriptPath $uninstallCmd -IsolatedLocalAppData $isolatedLocal -WorkingDirectory $workDir
    Assert-True ($noManifest.ExitCode -ne 0) "Uninstall without a manifest must refuse to delete a non-owned folder."
    Assert-Contains $noManifest.Combined 'manifest' "Missing-manifest refusal message"
    Assert-True (Test-Path -LiteralPath $customFile -PathType Leaf) "Unlisted user file must survive refused uninstall."
    [System.IO.File]::Delete($customFile)
    [System.IO.Directory]::Delete($targetDir, $false)
    $noOpUninstall = Invoke-CmdScript -ScriptPath $uninstallCmd -IsolatedLocalAppData $isolatedLocal -WorkingDirectory $workDir
    Assert-True ($noOpUninstall.ExitCode -eq 0) "Uninstall of an absent version should succeed as a no-op."
    Assert-Contains $noOpUninstall.Combined 'not installed' "No-op uninstall message"
    Pass "Uninstall removes only owned files and preserves unlisted files, cache, user data, and other versions"

    # 6) Refuse to touch an unrelated pre-existing version folder
    $isolatedExisting = Join-Path $script:TempRoot 'Existing Local App Data With Spaces'
    $existingTarget = Join-Path $isolatedExisting 'JUMP\0.0.2'
    [void][System.IO.Directory]::CreateDirectory($existingTarget)
    $precious = Join-Path $existingTarget 'precious-user-file.txt'
    Write-Utf8 $precious 'pre-existing-data'
    $existingInstall = Invoke-CmdScript -ScriptPath $installCmd -IsolatedLocalAppData $isolatedExisting -WorkingDirectory $workDir
    Assert-True ($existingInstall.ExitCode -ne 0) "Install over an existing unrelated folder should fail."
    Assert-Contains $existingInstall.Combined 'already' "Existing-folder refusal message"
    Assert-Equals ([System.IO.File]::ReadAllText($precious)) 'pre-existing-data' "Pre-existing folder contents"
    Assert-ArrayEquals -Actual @(Get-ChildNames -Directory $existingTarget) -Expected @('precious-user-file.txt') -Label "Pre-existing folder files after refused install"
    Assert-ArrayEquals -Actual @(Get-ChildNames -Directory (Join-Path $isolatedExisting 'JUMP')) -Expected @('0.0.2') -Label "No staging folder left after existing-folder refusal"
    Pass "Install refuses to overwrite an unrelated pre-existing version folder"

    # 7) Package rejects a non-PE payload; installer rejects a tampered payload
    $badBinaryDir = Join-Path $script:TempRoot 'Bad Payload With Spaces'
    [void][System.IO.Directory]::CreateDirectory($badBinaryDir)
    $badBinary = Join-Path $badBinaryDir 'jump.exe'
    Write-Utf8 $badBinary 'this is not a Windows executable'
    $badOutput = Join-Path $script:TempRoot 'Bad Output With Spaces'
    $badPackageArgs = '-BinaryPath "' + $badBinary + '" -OutputDirectory "' + $badOutput + '"'
    $badPackage = Invoke-WindowsPowerShell -ScriptPath $packageScript -ScriptArguments $badPackageArgs -WorkingDirectory $workDir
    Assert-True ($badPackage.ExitCode -ne 0) "package.ps1 should reject a non-PE payload."
    Assert-Contains $badPackage.Combined 'not usable' "Non-PE packaging rejection"
    Assert-True (-not (Test-Path -LiteralPath (Join-Path $badOutput 'JUMP-v0.0.2-windows-x64.zip'))) "No ZIP should be produced for a non-PE payload."

    $tamperRoot = Join-Path $script:TempRoot 'Tampered Extracted Package With Spaces'
    [void][System.IO.Directory]::CreateDirectory($tamperRoot)
    Copy-Item -Path (Join-Path $packageRoot '*') -Destination $tamperRoot -Recurse -Force
    [System.IO.File]::AppendAllText((Join-Path $tamperRoot 'payload\jump.exe'), 'tampered-byte')
    $isolatedTamper = Join-Path $script:TempRoot 'Tampered Local App Data With Spaces'
    $tamperInstall = Invoke-CmdScript -ScriptPath (Join-Path $tamperRoot 'install.cmd') -IsolatedLocalAppData $isolatedTamper -WorkingDirectory $workDir
    Assert-True ($tamperInstall.ExitCode -ne 0) "Installer should reject a payload whose checksum does not match."
    Assert-Contains $tamperInstall.Combined 'checksum mismatch' "Tampered-payload rejection"
    Assert-True (-not (Test-Path -LiteralPath (Join-Path $isolatedTamper 'JUMP\0.0.2'))) "Tampered payload must not create an install target."
    Pass "Packaging rejects non-PE input and installation rejects a tampered payload"

    # 8) Optional noninteractive smoke test with the real JUMP binary
    if (-not [string]::IsNullOrWhiteSpace($JumpBinary)) {
        $realBinary = (Resolve-Path -LiteralPath $JumpBinary -ErrorAction Stop).Path
        $realHash = Get-Sha256 $realBinary
        $realOutput = Join-Path $script:TempRoot 'Real Output With Spaces'
        $realArgs = '-BinaryPath "' + $realBinary + '" -OutputDirectory "' + $realOutput + '"'
        $realPackage = Invoke-WindowsPowerShell -ScriptPath $packageScript -ScriptArguments $realArgs -WorkingDirectory $workDir
        Assert-True ($realPackage.ExitCode -eq 0) ("Real-binary packaging failed:`n" + $realPackage.Combined)

        $realExtract = Join-Path $script:TempRoot 'Real Extracted Package With Spaces'
        [void][System.IO.Directory]::CreateDirectory($realExtract)
        [System.IO.Compression.ZipFile]::ExtractToDirectory((Join-Path $realOutput 'JUMP-v0.0.2-windows-x64.zip'), $realExtract)
        $realPackageRoot = Join-Path $realExtract 'JUMP-v0.0.2-windows-x64'
        $realLocal = Join-Path $script:TempRoot 'Real Local App Data With Spaces'
        $realInstall = Invoke-CmdScript -ScriptPath (Join-Path $realPackageRoot 'install.cmd') -IsolatedLocalAppData $realLocal -WorkingDirectory $workDir
        Assert-True ($realInstall.ExitCode -eq 0) ("Real-binary install failed:`n" + $realInstall.Combined)

        $realTarget = Join-Path $realLocal 'JUMP\0.0.2'
        $realInstalledExe = Join-Path $realTarget 'jump.exe'
        Assert-True (Test-Path -LiteralPath $realInstalledExe -PathType Leaf) "Real installed jump.exe is missing."
        Assert-Equals (Get-Sha256 $realInstalledExe) $realHash "Real installed binary checksum"

        $realVersion = Invoke-ChildProcess -FileName $realInstalledExe -Arguments '--version' -WorkingDirectory $workDir -TimeoutMs 15000
        Assert-True ($realVersion.ExitCode -eq 0) ("Installed jump.exe --version failed:`n" + $realVersion.Combined)
        Assert-Contains $realVersion.Combined 'jump 0.0.2' "--version output"
        $realHelp = Invoke-ChildProcess -FileName $realInstalledExe -Arguments '--help' -WorkingDirectory $workDir -TimeoutMs 15000
        Assert-True ($realHelp.ExitCode -eq 0) ("Installed jump.exe --help failed:`n" + $realHelp.Combined)
        Assert-Contains $realHelp.Combined 'Usage:' "--help output"
        Assert-Contains $realHelp.Combined 'mcp' "--help MCP subcommand"

        $realUninstallScript = Join-Path $realTarget 'uninstall.ps1'
        $realUninstall = Invoke-ChildProcess -FileName $psExe -Arguments ('-NoLogo -NoProfile -ExecutionPolicy Bypass -File "' + $realUninstallScript + '"') -WorkingDirectory $workDir -Environment @{ LOCALAPPDATA = $realLocal; PSModulePath = $script:WinPsModulePath }
        Assert-True ($realUninstall.ExitCode -eq 0) ("Real-binary uninstall failed:`n" + $realUninstall.Combined)
        Assert-True (-not (Test-Path -LiteralPath $realTarget)) "Real-binary temporary install folder should be removed after uninstall."
        Pass "Available jump.exe passes temporary package, install, --version/--help, and installed uninstall.ps1 smoke checks"
    }

    Write-Host ("PASS: {0} release-template checks passed." -f $script:Passed)
}
catch {
    $exitCode = 1
    Write-Host ''
    Write-Host $_.Exception.Message -ForegroundColor Red
}
finally {
    foreach ($ownedProcess in @($script:ChildProcesses)) {
        Stop-OwnedChild -Process $ownedProcess
    }
    if ($null -ne $script:TempRoot -and [System.IO.Directory]::Exists($script:TempRoot)) {
        if ($KeepTemp) {
            Write-Host ("Kept isolated test root: {0}" -f $script:TempRoot)
        }
        else {
            try { [System.IO.Directory]::Delete($script:TempRoot, $true) }
            catch { Write-Warning ("Could not remove isolated test root '{0}': {1}" -f $script:TempRoot, $_.Exception.Message) }
        }
    }
}

exit $exitCode
