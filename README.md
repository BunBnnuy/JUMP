![JUMP · Windows MCP](docs/assets/banner.png)

# JUMP — Just Use My Pc

<img src="docs/assets/jump.png" align="right" width="112" alt="The JUMP mascot, a computer with bunny ears">

JUMP connects an AI agent to your Windows desktop through the Model Context Protocol (MCP). In a single call, the agent can launch an app, wait for a window to appear, inspect its controls, and verify the result. The agent decides what to do, and JUMP carries out the actions locally.

**Working MVP** · Windows 10/11 x64 · Rust · QuickJS · MCP over stdio

[Installation](#installation) · [JavaScript API](crates/jump-codemode/src/help.md) · [Technical guide](docs/GUIDE.md) · [Roadmap](#roadmap)

## Installation

### Windows x64 prebuilt (no Rust required)

Download JUMP v0.0.1 for Windows x64 from [GitHub Releases](https://github.com/BunBnnuy/JUMP/releases/tag/v0.0.1).

1. Extract the entire release archive to a folder.
2. Run `install.cmd` to install, or use the portable binary directly with `jump.exe mcp` in your MCP client configuration.

The prebuilt release does not require Rust, Cargo, or Visual Studio Build Tools. Building from source is only for development or unsupported configurations.

### Build from source

You need an interactive Windows session, stable Rust with the MSVC toolchain, and Visual Studio Build Tools with C++ support.

```powershell
git clone https://github.com/BunBnnuy/JUMP.git
cd JUMP
cargo build --release --locked -p jump-mcp
(Resolve-Path .\target\release\jump.exe).Path
```

Configure your MCP client to launch the executable with the `mcp` argument. Replace the example path below with the path PowerShell printed. **The MCP server requires neither an `.env` file nor an OpenCode API key.** This basic configuration omits `env`, so it uses the default `observe` profile (inspection/read-only operations):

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

### Trusted launcher permissions

Permissions come only from the **trusted launcher process environment**. `JUMP_PROFILE` is trimmed and matched case-insensitively; missing or empty defaults to `observe`. MCP `clientInfo`, request `_meta`, tool arguments, window titles, and screen content never select, elevate, or weaken a profile and cannot hide the native safety controls.

- **`observe` (default):** read-only/inspection operations only: `help`, `log`, `screenshot`, `windows`, `state`, `monitors`, `apps`, `wait`, `waitForWindow`, `mark`, `waitForChange`, `uia.tree`, `uia.query`, `uia.fill`, `flows.list`, `flows.read`. An optional `JUMP_ALLOWED_OPS` list can only narrow this set; it cannot grant actions.
- **`supervised`:** adds ordinary interaction operations: `click`, `move`, `drag`, `scroll`, `press`, `keyDown`, `keyUp`, `type`, `focus`, `uia.click`, `uia.invoke`, `uia.setValue`. High-impact operations (`launch`, `clipboard.read`, `clipboard.write`, `flows.save`, `flows.remove`) require an explicit grant. Without `JUMP_ALLOWED_OPS`, high-impact operations are denied. **When `JUMP_ALLOWED_OPS` is non-empty in `supervised`, only listed operations are allowed** (the list is both the restriction and the grant channel), so include every observe/interactive operation you want plus any high-impact operations you explicitly grant.
- **`autonomous`:** allows all 33 classified operations unless `JUMP_ALLOWED_OPS` narrows them to the listed operations.

`JUMP_ALLOWED_OPS` is a comma- and/or whitespace-separated list of exact operation names; empty/whitespace-only means no allowlist. An invalid profile, a non-Unicode policy variable, or an unknown allowlist entry makes configuration invalid and **every** operation fails closed until fixed. Every `flows.*` operation is also denied while JUMP runs elevated or elevation cannot be verified. Configure these variables in the client's launcher configuration (`env`/`environment`), not in `.env`.

To grant full access explicitly, set `JUMP_PROFILE` to `autonomous` in the launcher environment (use only with a trusted client in a test session or VM):

```json
{
  "mcpServers": {
    "jump": {
      "command": "C:\\dev\\JUMP\\target\\release\\jump.exe",
      "args": ["mcp"],
      "env": {
        "JUMP_PROFILE": "autonomous"
      }
    }
  }
}
```

A supervised example that allows ordinary interaction plus `launch`, `clipboard.read`, and `flows.save`, while still denying `clipboard.write` and `flows.remove`:

```json
{
  "mcpServers": {
    "jump": {
      "command": "C:\\dev\\JUMP\\target\\release\\jump.exe",
      "args": ["mcp"],
      "env": {
        "JUMP_PROFILE": "supervised",
        "JUMP_ALLOWED_OPS": "help, log, screenshot, windows, state, monitors, apps, wait, waitForWindow, mark, waitForChange, uia.tree, uia.query, uia.fill, flows.list, flows.read, click, move, drag, scroll, press, keyDown, keyUp, type, focus, uia.click, uia.invoke, uia.setValue, launch, clipboard.read, flows.save"
      }
    }
  }
}
```

## Your first query

Ask the agent to call `help` to explore the API and the active server policy, then use `execute` to count visible windows. This example returns only the count, without sharing window titles or requesting a screenshot, and works in the default `observe` profile.

```js
const windows = await jump.windows();
return { total: windows.length };
```

CodeMode lets the agent combine multiple `jump.*` calls in JavaScript. Each execution has a default timeout of 30 seconds (`timeoutMs` accepted by the MCP server from 100 to 600000 ms), a 64 KiB script size limit, a 128 MiB QuickJS heap limit, and a maximum of eight attached screenshots (4 MiB raw JPEG per image and 8 MiB total per batch). Console logs, results, and errors are bounded as documented in `help`.

## Current features

The following capabilities are implemented in the current source tree. This documentation pass did not build or run tests or validate live interactive Windows behavior; treat real-desktop behavior as pending integration verification.

| Area | What is implemented |
| --- | --- |
| MCP surface | Exactly two tools: `execute({ code, timeoutMs? })` and `help()`. `execute` returns text/logs, attached JPEG images, and structured content (`id`, terminal `state`, `ok`, `result`, structured `error`, logs, image count, timings including `pausedMs`). Unknown request fields are rejected; `execute` is annotated destructive/not read-only and `help` read-only. At most 8 `execute` requests may be in flight; excess requests are rejected as busy. |
| Permissions and saved flows | Trusted-launcher `observe`/`supervised`/`autonomous` profiles and `JUMP_ALLOWED_OPS`; policy checks before every host operation, including nested flow calls. Saved flows are size/path validated and verified with a sibling SHA-256 `.trust` record; external edits fail closed unless explicitly approved by digest in the launcher environment. |
| Execution lifecycle and concurrency | Managed batches use a session-local FIFO desktop control queue (64 waiters, 120-second default acquisition timeout) across threads and JUMP processes, with checkpoints before and after host calls and in wait loops. Every exit path runs cleanup for held inputs, native caches, host state, overlay activity, and control ownership. |
| Human takeover and stop | Physical keyboard/mouse activity during a batch latches a takeover pause; mouse-operated `Pause`, `Continue`, `Emergency stop`, and `Reactivate manually` buttons are drawn inside the activity overlay's actions panel while a batch is active or paused/emergency-stopped, and physical `Ctrl+Alt+Pause` triggers emergency stop. Continue requires the foreground window baseline to be unchanged. |
| On-screen controls | The activity overlay's client label is marked reported by client/not verified, and its actions panel shows the `Pause` / `Continue` / `Emergency stop` / `Reactivate manually` buttons only while a batch is active or a pause/emergency latch needs action (not persistently). Paused/emergency states keep the overlay visible even with `JUMP_OVERLAY=0` or after the activity grace period; mouse input passes through everywhere except the visible buttons, and the whole overlay is excluded from captures. |
| Apps and windows | Find and launch apps, locate windows, bring them into focus, and wait for changes. The Start Menu/UWP app index uses a validated schema-2 disk cache with authoritative launch-target re-checks and elevation gating. |
| Accessibility | Inspect the Windows UI Automation tree, locate controls, fill in fields, and verify values. Protected fields hide values from reads and value filters; walking and returned elements are bounded. |
| Input | Use the keyboard, mouse, and clipboard, including drag and scroll gestures. Internal paste preserves compatible clipboard formats by default when they can be restored safely. |
| Screen capture | Capture monitors, windows, or regions using DXGI with a GDI fallback and return images to the MCP client only when requested. No automatic screenshots are taken. |
| Automation | Combine conditions and waits, save parameterized JavaScript workflows, and run them again with integrity checks and nested policy enforcement. |
| On-screen feedback | Show the agent's activity and recent actions in an overlay (pill with reported client label, recent-actions panel with integrated Pause/Continue/Emergency stop/Reactivate buttons only while actionable, cursor ripples). Typing, UIA values, and defense-in-depth action text show character counts or redacted summaries instead of entered text. |

Keep each `keyDown` and its matching `keyUp` in the same `execute` call. JUMP tracks explicit held keys and attempts to release them in reverse order on `keyUp`, pause/takeover, or batch end; a blocking Windows call can delay cleanup, and process termination or a crash can prevent it.

> [!WARNING]
> JUMP controls a real desktop. QuickJS isolates the JavaScript runtime, and permission profiles, saved-flow checks, privacy limits, and on-screen controls reduce risk, but they are not a complete security boundary. Use a trusted MCP client, a standard user account, and a test environment or VM. Under `autonomous` or a supervised grant, the agent can launch programs, type, and read information from your session. Your MCP client or its AI provider may receive and retain returned screenshots, logs, and tool results.

## Human takeover, cancellation, and data lifecycle

**Human takeover and on-screen controls.** The activity overlay itself (the pill showing who is controlling the PC, marked reported by client / not verified, plus the recent-actions panel) contains the mouse-operated `Pause`, `Continue`, `Emergency stop`, and `Reactivate manually` buttons. They are shown only while a batch is active or while a pause/emergency latch needs user action, never as a separate always-on window; when paused or emergency-stopped the overlay stays visible (even with `JUMP_OVERLAY=0` or after the activity grace period) so the user can resume or reactivate manually. Mouse input passes through the overlay everywhere except the visible buttons, and the overlay is excluded from captures. There is no keyboard shortcut for `Pause`/`Continue`. While a batch owns desktop control, physical keyboard/mouse activity (excluding JUMP-injected input and clicks on JUMP's visible control buttons) latches a takeover pause. Pause blocks the script at its next checkpoint, excludes paused time from the script timeout, releases held keys, and discards pre-pause attached screenshots, click-coordinate space, marks, and UIA selection because they are stale. No host call is replayed. `Continue` revalidates that the foreground window exactly matches the acquisition baseline; if it changed, the batch stops with `foreground_changed`. Re-capture and re-inspect after continuing.

**Emergency stop and cancellation keys.** The overlay's `Emergency stop` button or physical `Ctrl+Alt+Pause` latches a session-wide emergency stop, which cancels queued waiters, makes the active batch fail at its next checkpoint with `cancelled`, and rejects new acquisitions until `Reactivate manually` (rearm) is invoked. Rearm clears the emergency latch and pause flags but never revives a cancelled batch and never preempts a live owner that has not released. MCP request cancellation (`notifications/cancelled` or transport disconnect) is checked once immediately before `run_script`: it prevents a not-yet-started request from running, but does not cancel an already-running script and never triggers the global emergency stop for other jobs. The in-flight permit is held until the blocking task returns, and the result is discarded if the request is gone.

**Cancellation and control limitations.** Cancellation, pause, timeout, and cleanup are cooperative between Win32/DXGI/COM operations. A blocking native call already in progress can delay them until it returns; some loops only check between polling slices. Process termination or a crash cannot run cleanup. Control coordination is session-local (not across different Windows sessions/desktops), requires low-level input hooks, and fails closed when unavailable. The overlay control buttons are mouse-operated and mouse-only, laid out from the primary monitor scale on each render, and button enablement is heuristic from status text. A standard-integrity JUMP cannot send input to elevated windows due to UIPI, and UAC/secure desktop/lock screen cannot be automated.

**Data lifecycle and privacy.** CodeMode never takes automatic screenshots and never writes captured images to disk. Explicit `jump.screenshot` calls attach images in memory only for the current `execute` call; the MCP server returns them in the tool result, and the calling client/provider decides whether to forward or retain them. Every managed batch exit path releases owned inputs, drops cached DXGI frames and the UIA snapshot cache, releases control ownership, ends overlay activity, and clears host images, logs, marks, coordinate space, and UIA selection. Returned images and results held by callers outlive that cleanup. Other CLI commands (`jump repl`, `jump agent`, `jump doctor`) have their own artifact behavior under `.jump` and are separate from the MCP server.

Internal `type` paste preserves and restores compatible memory-backed clipboard formats by default, but only if the clipboard sequence number still matches the sequence after JUMP wrote the paste text; if safe restoration is not possible it leaves the clipboard untouched and falls back to Unicode typing. Direct `clipboard.read`/`clipboard.write` are high-impact operations that access full clipboard text (bounded to 4,000,000 UTF-16 units), and `write` replaces the clipboard by design. Protected UIA fields suppress values from reads, value filters, and `uia.setValue`/`uia.fill` responses (which return an empty `value` for them), but labels are not redacted and detection is heuristic. Saved-flow integrity uses an adjacent SHA-256 trust record with no OS ACL or secret key; a same-user process that can write both files can rewrite trust, simultaneous writers are not locked, and reparse checks reduce but do not eliminate OS-level TOCTOU races. The app index cache has no cryptographic signature, is skipped when elevated, and is re-validated for launch targets via authoritative sources. `cargo check --workspace --locked` and `cargo test --workspace --locked` pass for the noninteractive unit tests (policy, cache validation, privacy helpers, CodeMode bridge, MCP request handling, overlay/control helpers); live interactive desktop behavior remains unverified.

## Roadmap

Status reflects the current source tree. Checked items have implementation code present and pass the noninteractive workspace check and unit tests, but **live interactive Windows behavior has not been verified**; no desktop operations were performed. Unchecked items are not done. Nothing here is a claim of complete security.

- [x] **Execution lifecycle — code present; live behavior unverified.** Managed `execute` batches with stable IDs and terminal states, policy checks, timeouts/budgets, checkpoints, structured errors, and per-batch cleanup on success, error, timeout, cancellation, and unwinding.
- [x] **Permissions and trust — code present; live behavior unverified.** Trusted-launcher `observe`/`supervised`/`autonomous` profiles, `JUMP_ALLOWED_OPS`, fail-closed invalid configuration, elevated-flow denial, saved-flow SHA-256 trust records and explicit operator digest approval, and validated app-cache launch resolution.
- [x] **Privacy — code present; live behavior unverified.** Capture and images only on explicit request, in-memory batch lifecycle, clipboard preservation for compatible formats with Unicode fallback, protected UIA reads while allowing writes, bounded capture/encoding/input/UIA resources, and bounded logs/results/errors.
- [x] **Concurrency — code present; live behavior unverified.** Session-local cross-process FIFO desktop control queue with stale-owner reaping via PID plus process creation time, foreground baseline capture, and hook-availability fail-closed behavior.
- [x] **User takeover — code present; live behavior unverified.** Physical input takeover pauses at checkpoints, releases held keys, discards stale screenshots/click space/marks/UIA selection, and requires `Continue` with an unchanged foreground window.
- [x] **Emergency stop - code present; live behavior unverified.** `Emergency stop` button in the activity overlay or physical `Ctrl+Alt+Pause` cancels queued waiters and active batches at checkpoints, releases held inputs, and keeps automation suspended until manual `Reactivate manually` rearm.
- [x] **On-screen controls - code present; live behavior verified in this session.** `Pause`/`Continue`/`Emergency stop`/`Reactivate manually` buttons are drawn inside the activity overlay's actions panel only while a batch is active or paused/emergency-stopped; the overlay forces itself visible while paused/emergency-stopped (even with `JUMP_OVERLAY=0`), passes mouse input through outside the visible buttons, is excluded from captures, and keeps the reported/unverified client label on its pill.
- [ ] **Validation and remaining hardening — noninteractive checks pass; live validation pending.** `cargo check --workspace --locked` and noninteractive `cargo test --workspace --locked` pass (88 unit tests); still verify live multi-instance, multi-monitor/DPI, interruption, clipboard, capture, native-control, and performance behavior on interactive Windows and exercise equal-risk edge cases. Known limits remain: cooperative cancellation cannot interrupt a blocking native call, process crashes skip cleanup, the flow trust sidecar has no OS ACL/secret-key protection against a same-user writer, and control coordination is session-local.

Development focuses on the MCP server. The optional commands for testing with external AI models run independently of the server.

## Documentation

- [Technical guide and auxiliary commands](docs/GUIDE.md)
- [CodeMode API reference](crates/jump-codemode/src/help.md)
- [MVP security audit](docs/SECURITY-AUDIT.md)
- [Original technical plan](docs/PLAN.md) · Historical context. This README summarizes the current scope.
