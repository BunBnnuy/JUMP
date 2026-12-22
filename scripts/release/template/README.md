# JUMP v0.0.2 — Windows x64 portable package

JUMP (Just Use My PC) is a local Model Context Protocol (MCP) server that lets a
trusted AI client inspect and, when explicitly authorized, control the Windows
desktop. This ZIP is a portable, per-user package for 64-bit Windows (x64). It
contains a prebuilt `jump.exe` and script-based install/uninstall helpers.

## Requirements

- 64-bit Windows 10 or 11 on x64 (AMD64), with an interactive desktop session.
- Windows PowerShell 5.1, which is included with Windows.
- **No administrator rights, Rust SDK, compiler, or internet download** is
  needed. Everything required is inside this ZIP.
- An MCP client that can launch a local stdio server, if you want to use JUMP as
  an MCP server.

## What is in this ZIP

```text
JUMP-v0.0.2-windows-x64\
  README.md
  VERSION
  SHA256SUMS.txt
  install.cmd          double-click entry point; invokes install.ps1
  install.ps1          per-user installer
  uninstall.cmd        double-click uninstall entry point; invokes uninstall.ps1
  uninstall.ps1        ownership-checked uninstaller
  payload\
    jump.exe           prebuilt Windows x64 executable
```

`SHA256SUMS.txt` records SHA-256 hashes for the packaged files. The installer
checks `payload\jump.exe` against that list before changing anything.

## Install (per-user, no administrator prompt)

1. Extract the **entire ZIP** to a normal folder, for example:
   `C:\Users\YOUR-USERNAME\Downloads\JUMP-v0.0.2-windows-x64`.
   Do not run the installer directly from inside the ZIP preview.
   Paths containing spaces are supported.
2. Double-click **`install.cmd`** in the extracted folder. Alternatively, from
   PowerShell in that folder, run `.\install.cmd` (or `.\install.ps1` if your
   execution policy already allows local scripts).
3. The installer creates:
   `%LOCALAPPDATA%\JUMP\0.0.2\jump.exe`
   For example: `C:\Users\YOUR-USERNAME\AppData\Local\JUMP\0.0.2\jump.exe`.
   It does not request elevation and does not write to Program Files or the
   registry.
4. The installer prints the installed path and ready-to-adapt MCP JSON using
   your actual path. Copy that path into your client configuration, then
   restart the client completely.

The version-specific folder keeps JUMP 0.0.2 separate from other versions. If
`%LOCALAPPDATA%\JUMP\0.0.2` (or any file at the install base) already exists, the
installer stops without overwriting it. Close clients and run `uninstall.cmd`
from the extracted package (or the installed `uninstall.ps1`) before
reinstalling. Existing `%LOCALAPPDATA%\JUMP\apps-cache.json`, other version
folders, and unrelated user files are never modified. Failed installs remove
their temporary staging folder.

## Configure your MCP client

Use the **absolute** path to the installed `jump.exe` and pass `mcp` as the
argument. Environment-variable placeholders such as `%LOCALAPPDATA%` are not
expanded by JSON MCP configurations, so use a full path. In the examples below,
replace `YOUR-USERNAME` with your Windows user name; the installer prints the
exact path to copy.

### Default: `observe` profile (recommended starting point)

Omitting `env` (or omitting `JUMP_PROFILE`) selects the default `observe`
profile. It allows inspection/read-only operations such as listing windows,
reading UI Automation, and explicit screenshots, while denying clicks, typing,
launches, and clipboard read/write. This is a valid configuration for clients
using the common `mcpServers` JSON layout (for example, Claude Desktop):

```json
{
  "mcpServers": {
    "jump": {
      "command": "C:\\Users\\YOUR-USERNAME\\AppData\\Local\\JUMP\\0.0.2\\jump.exe",
      "args": ["mcp"]
    }
  }
}
```

### Optional: trusted `autonomous` profile

Only if you trust both the client and the AI provider, and preferably only in a
test session or virtual machine, you can opt in explicitly to full desktop
control for this server:

```json
{
  "mcpServers": {
    "jump": {
      "command": "C:\\Users\\YOUR-USERNAME\\AppData\\Local\\JUMP\\0.0.2\\jump.exe",
      "args": ["mcp"],
      "env": {
        "JUMP_PROFILE": "autonomous"
      }
    }
  }
}
```

With `autonomous`, the agent can launch programs, type, click, read the screen
and clipboard (when operations are invoked), and return that data to your MCP
client/provider. Use a standard user account and a test environment. JUMP's
on-screen Pause/Emergency stop controls and policy checks reduce risk but are
not a complete security boundary.

Client configuration keys vary: Claude Desktop typically uses `env` inside
`mcpServers`; OpenCode uses its own `mcp`/`environment` schema; Codex uses TOML.
Whatever the schema, the executable path must be absolute, the first argument
must be `mcp`, and permission settings must be set in the **trusted launcher
environment**, not in `.env`. Start with `observe` and grant more only
deliberately.

### `.env` is not required

The MCP server (`jump.exe mcp`) needs **no `.env` file, no API key, and no
network account**. Do not put `JUMP_PROFILE` or other permission settings in
`.env`; the MCP server reads permissions from the process environment supplied
by the client launcher. `.env` is only for optional auxiliary provider commands
(`jump agent`, `jump models`, `jump doctor`) and is unrelated to normal MCP use.

### Restart the client

After installing, editing the server path, or changing `JUMP_PROFILE`/client
environment settings, **fully quit and restart your MCP client** (and any
background service that owns its MCP connections) so it launches the new
server with the new environment. Existing sessions keep their old configuration
or executable until restarted.

## Uninstall

Close every MCP client or other process that uses this version first.

- **From the extracted package:** double-click `uninstall.cmd`. Keep the
  extracted package until you no longer need to uninstall. It always targets
  `%LOCALAPPDATA%\JUMP\0.0.2`, regardless of where the package is extracted.
- **From the installed folder:** run the installed PowerShell uninstaller:
  `powershell -NoProfile -ExecutionPolicy Bypass -File "$env:LOCALAPPDATA\JUMP\0.0.2\uninstall.ps1"`
  (or `.\uninstall.ps1` from that folder if your execution policy allows local
  scripts). The installed folder keeps `uninstall.ps1` rather than
  `uninstall.cmd` because Windows `cmd.exe` reports an error when a batch file
  deletes itself while it is running.

The uninstaller reads `install-manifest.json` from the version folder and
deletes **only** unmodified files listed in that manifest. It also refuses to
delete anything if the folder lacks a valid manifest, if paths are unsafe, or
when `jump.exe` is in use. If JUMP is running, close it and run the uninstaller
again; the uninstaller never terminates your processes.

Any unrelated or modified files inside the version folder are left in place,
and the folder is removed only if it is empty afterward. The uninstaller never
recursively deletes the version folder, never removes the shared
`%LOCALAPPDATA%\JUMP` folder, and never touches `apps-cache.json`, other version
installations, saved flows, or other user configuration.

## Unsigned build and SmartScreen caution

This release is **not code-signed**. Windows SmartScreen, Defender, or your
browser may warn about an unknown publisher when you open the downloaded ZIP,
extract it, or launch `install.cmd`/`jump.exe`. That warning is expected for an
unsigned build. Verify the ZIP's SHA-256 against the value published through a
trusted JUMP release channel before running anything; checksums shipped inside
the same archive are only an integrity check and do not prove authenticity.
Only if you obtained and verified the package from a source you trust should
you choose the Windows "More info" / "Run anyway" option. Do not disable
SmartScreen, Defender, or system security controls to install JUMP.

`install.cmd` and `uninstall.cmd` start Windows PowerShell with
`-NoProfile -ExecutionPolicy Bypass` for that single process only; they do not
change the machine's or user's persistent execution policy. If your
organization blocks scripts or unsigned executables, follow that policy.

## Notes and troubleshooting

- **"Already installed" / destination exists:** nothing was overwritten. Close
  clients using JUMP 0.0.2, uninstall it with `uninstall.cmd` from the extracted
  package (or the installed `uninstall.ps1`), and run `install.cmd` again.
- **"Access denied" or file in use:** a running client or scanner still holds
  `jump.exe`. Close clients and retry. The installer does not kill processes.
- **Package checksum mismatch:** re-extract the ZIP from a clean copy; do not
  bypass the check. A failed validation leaves existing files untouched.
- **Paths with spaces:** supported throughout. Quote paths when running scripts
  manually in PowerShell.
- **First real desktop call:** JUMP starts its decorative overlay and native
  safety controls lazily when a permitted desktop action runs or when a client calls
  the optional `starting` lifecycle tool (released by `done` or emergency stop).
  Pure JavaScript and denied actions do not start them. The recent-actions log is
  hidden by default; set `JUMP_OVERLAY_SHOW_ACTIONS=1` in the trusted launcher
  environment to show it.
- **Direct `.ps1` launch is blocked:** double-click `install.cmd`/`uninstall.cmd`
  instead, or run the `.cmd` from a terminal. Do not permanently weaken your
  execution policy for this package.
- More documentation for the project is available at
  <https://github.com/BunBnnuy/JUMP>.
