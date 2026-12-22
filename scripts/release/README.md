# JUMP v0.0.2 Windows x64 release packaging

This directory contains the binary-free release template, the packager, and an
isolated verification harness. The template itself contains no executable; a
prebuilt `jump.exe` is injected only into the generated ZIP.

## Files

- `template/README.md` - end-user instructions copied to the ZIP root.
- `template/VERSION` - release label `0.0.2`.
- `template/install.cmd` / `install.ps1` - double-click, per-user, no-admin
  installer. Installs to `%LOCALAPPDATA%\JUMP\0.0.2`.
- `template/uninstall.cmd` / `uninstall.ps1` - manifest- and hash-checked
  uninstaller. The extracted ZIP keeps `uninstall.cmd`; the installed version
  folder keeps `uninstall.ps1` (Windows `cmd.exe` errors if a running batch file
  deletes itself).
- `package.ps1` - validates the prebuilt Windows x64 binary and creates the ZIP.
- `test-release.ps1` - packages and installs only into isolated temporary
  folders with an overridden `LOCALAPPDATA`.

No binary, ZIP, checksum sidecar, or build output belongs in `template/`.

## Exact packaging instructions

From the repository root in Windows PowerShell 5.1:

```powershell
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File .\scripts\release\package.ps1 `
  -BinaryPath .\target\release\jump.exe `
  -OutputDirectory "$env:TEMP\JUMP-release"
```

Use a freshly built Windows x64 binary. For the v0.0.2 release, confirm
`jump.exe --version` reports `jump 0.0.2` before packaging. `package.ps1` checks
that the payload has a valid PE32+ AMD64 header and does not execute it, so it
does not enforce the embedded version string. The package metadata and install
path always use `template\VERSION` (`0.0.2`).

The packager:

1. Requires `README.md`, `VERSION`, both `.cmd` files, and both `.ps1` files in
   `template/`.
2. Rejects a missing/non-PE/non-AMD64 input binary.
3. Builds this archive layout in a temporary directory:

   ```text
   JUMP-v0.0.2-windows-x64\
     README.md
     VERSION
     SHA256SUMS.txt
     install.cmd
     install.ps1
     uninstall.cmd
     uninstall.ps1
     payload\
       jump.exe
   ```

4. Writes `SHA256SUMS.txt` and outputs these files without touching the
   template or installing anything:

   ```text
   %TEMP%\JUMP-release\JUMP-v0.0.2-windows-x64.zip
   %TEMP%\JUMP-release\JUMP-v0.0.2-windows-x64.zip.sha256
   ```

5. Prints the ZIP SHA-256 and the payload SHA-256. Add `-Force` only to replace
   an existing ZIP/sidecar in `-OutputDirectory`.

Publish only the ZIP and, if desired, its `.sha256` sidecar through the
authorized release channel. Do not publish the template as a runnable package:
it has no `payload\jump.exe` until `package.ps1` injects one.

## Safe verification

Run the isolated harness:

```powershell
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File .\scripts\release\test-release.ps1
```

To include the available real `jump.exe` in an extra noninteractive
`--version` / `--help` smoke test:

```powershell
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File .\scripts\release\test-release.ps1 `
  -JumpBinary .\target\release\jump.exe
```

The harness packages into a temporary directory whose name contains spaces and
runs `install.cmd` / `uninstall.cmd` only with a child-process `LOCALAPPDATA`
that is also under that temporary directory. It does not touch the real
`%LOCALAPPDATA%\JUMP`, start JUMP's MCP server, use the desktop, access `.env`,
or contact the network. It covers fresh install, refusal to overwrite, running
process refusal, owned-file-only uninstall, preservation of unlisted files/cache/
other versions, non-PE payload rejection, tampered payload rejection, and (with
`-JumpBinary`) real-binary package/install/uninstall smoke checks.

## Installed layout and ownership

On the target machine, `install.cmd` creates:

```text
%LOCALAPPDATA%\JUMP\0.0.2\
  jump.exe
  README.md
  VERSION
  uninstall.ps1
  install-manifest.json
```

`install-manifest.json` records the product, version, architecture, and SHA-256
of each owned payload file. `uninstall.ps1` acts only on this version folder,
refuses missing/invalid manifests, unsafe paths, reparse points, or a running/
locked `jump.exe`, and never recursively deletes the folder. Shared
`%LOCALAPPDATA%\JUMP\apps-cache.json`, other version folders, and unlisted or
modified files are preserved. The installer uses staging plus an atomic folder
move, so an existing destination is never overwritten.

## Constraints

- Windows 10/11 x64, Windows PowerShell 5.1; no administrator rights.
- No Rust, compiler, network download, API key, or `.env` is needed at install
  or MCP runtime.
- The release is unsigned; README includes the SmartScreen/unknown-publisher
  caution and instructs users to verify the ZIP hash from the trusted release
  channel.
