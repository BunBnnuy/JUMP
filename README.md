![JUMP · Windows MCP](docs/assets/banner.png)

# JUMP — Just Use My Pc

<img src="docs/assets/jump.png" align="right" width="112" alt="The JUMP mascot, a computer with bunny ears">

JUMP connects an AI agent to your Windows desktop through the Model Context Protocol (MCP). In a single call, the agent can launch an app, wait for a window to appear, inspect its controls, and verify the result. The agent decides what to do, and JUMP carries out the actions locally.

**Working MVP** · Windows 10/11 x64 · Rust · QuickJS · MCP over stdio

[Installation](#installation) · [JavaScript API](crates/jump-codemode/src/help.md) · [Technical guide](docs/GUIDE.md) · [Roadmap](#roadmap)

## Installation

You need an interactive Windows session, stable Rust with the MSVC toolchain, and Visual Studio Build Tools with C++ support.

```powershell
git clone https://github.com/BunBnnuy/JUMP.git
cd JUMP
cargo build --release --locked -p jump-mcp
(Resolve-Path .\target\release\jump.exe).Path
```

Configure your MCP client to launch the executable with the `mcp` argument. Replace the example path below with the path PowerShell printed. **The MCP server requires neither an `.env` file nor an OpenCode API key.**

```json
{
  "mcpServers": {
    "jump": {
      "command": "C:\\dev\\JUMP\\target\\release\\jump.exe",
      "args": ["mcp"]
    }
  }
}
```

The [configuration guide](docs/GUIDE.md#using-jump-as-an-mcp-server) includes examples for OpenCode, Claude Desktop, and Codex.

## Your first query

Ask the agent to call `help` to explore the API, then use `execute` to count visible windows. This example returns only the count, without sharing window titles or requesting a screenshot.

```js
const windows = await jump.windows();
return { total: windows.length };
```

CodeMode lets the agent combine multiple `jump.*` calls in JavaScript. Each execution has a default timeout of 30 seconds, a 128 MiB QuickJS heap limit, and a maximum of eight attached screenshots.

## Current features

| Area | What the agent can do |
| --- | --- |
| Apps and windows | Find and launch apps, locate windows, bring them into focus, and wait for changes. |
| Accessibility | Inspect the Windows UI Automation tree, locate controls, fill in fields, and verify values. |
| Input | Use the keyboard, mouse, and clipboard, including drag and scroll gestures. |
| Screen capture | Capture monitors, windows, or regions using DXGI with a GDI fallback and return images to the MCP client. |
| Automation | Combine conditions and waits, save parameterized JavaScript workflows, and run them again. |
| On-screen feedback | Show the agent’s activity and recent actions in an overlay. Typing and UI Automation value changes show character counts instead of the entered text. |

Keep each `keyDown` and its matching `keyUp` in the same `execute` call. When a script exits, JUMP attempts to release any keys it still holds. A blocked Windows call can delay cleanup, and a process crash can prevent it.

> [!WARNING]
> JUMP controls a real desktop. QuickJS isolates the JavaScript runtime, but the current server API lets agents launch programs, type, and read information from your session. Use a trusted client and start with a standard user account in a test environment. Your MCP client may forward screenshots to its AI provider.

## Roadmap

The following features are planned for future releases. The current MVP does not yet provide these safeguards.

- [ ] **Execution lifecycle.** Treat each `execute` call as a batch with its own state, limits, cancellation, and resource cleanup.
- [ ] **Permissions and trust.** Inherit permissions through trusted client integrations, offer local profiles, and validate caches and external workflows, especially when JUMP runs with elevated privileges.
- [ ] **Privacy.** Capture screenshots only on request and release local copies when JUMP delivers the batch results or cancels the batch. Hide protected UI Automation values while allowing writes. Restore the clipboard after using it to paste text, preserving any changes the user made in the meantime.
- [ ] **Concurrency.** Coordinate agents and JUMP instances through a shared queue for each desktop.
- [ ] **User takeover.** Pause when the user takes control of the keyboard or mouse. Keep progress in memory and verify the target window when the user clicks **Continue**. If the outcome of an action is uncertain, ask the agent to reassess before retrying.
- [ ] **Emergency stop.** Cancel the current batch and queued work, release held keys and mouse buttons, and suspend automation until the user manually reactivates it.
- [ ] **On-screen controls.** Show status, permissions, and recent actions without exposing typed text. Add controls to pause, resume, and stop automation.
- [ ] **Validation.** Test script compatibility, multiple instances, interruptions, privacy, performance, and multi-monitor setups.

Development focuses on the MCP server. The optional commands for testing with external AI models run independently of the server.

## Documentation

- [Technical guide and auxiliary commands](docs/GUIDE.md)
- [CodeMode API reference](crates/jump-codemode/src/help.md)
- [MVP security audit](docs/SECURITY-AUDIT.md)
- [Original technical plan](docs/PLAN.md) · Historical context. This README summarizes the current scope.
