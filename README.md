![JUMP · Windows MCP](docs/assets/banner.png)

# JUMP — Just Use My Pc

<img src="docs/assets/jump.png" align="right" width="112" alt="The JUMP mascot, a computer with bunny ears">

JUMP connects an AI agent to your Windows desktop through the Model Context Protocol (MCP). In a single call, the agent can launch an app, wait for a window to appear, inspect its controls, and verify the result. The agent decides what to do, and JUMP carries out the actions locally.

**Working MVP** · Windows 10/11 x64 · Rust · QuickJS · MCP over stdio · optional Streamable HTTP launcher for Windows

[Installation](#installation) · [JavaScript API](crates/jump-codemode/src/help.md) · [Technical guide](docs/GUIDE.md) · [Roadmap](#roadmap)

## Installation

### Windows x64 prebuilt (no Rust required)

Download JUMP v0.0.2 for Windows x64 from [GitHub Releases](https://github.com/BunBnnuy/JUMP/releases/tag/v0.0.2).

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

### Optional Windows HTTP launcher (PowerShell)

For clients that connect to an MCP server over Streamable HTTP, the opt-in scripts in [`scripts/http/`](scripts/http/) install a per-user server under `%LOCALAPPDATA%\JUMP\http` and register the `JUMP-HTTP` Scheduled Task to start it at **current-user logon in that user's interactive desktop session**. They require a `jump.exe` that implements the HTTP contract `jump mcp --transport http --host 127.0.0.1 --port 8765 --path /mcp --max-sessions 4 --session-timeout 900`; they do not add HTTP support to a binary without it and do not modify Rust source. **stdio (`jump.exe mcp`) remains the default and recommended local transport.**

```powershell
# Run in the target user's interactive Windows PowerShell 5.1 desktop session (no admin rights).
# Installs for the current user, starts now and at logon, and verifies GET /health.
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\http\install.ps1 `
  -Executable .\target\release\jump.exe -Profile observe

# Lifecycle (installed copies also live in %LOCALAPPDATA%\JUMP\http)
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\http\start.ps1
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\http\stop.ps1
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\http\uninstall.ps1

# Authenticated readiness probe; read the token locally without echoing it.
$token = (Get-Content -Raw "$env:LOCALAPPDATA\JUMP\http\secrets\http-token").Trim()
Invoke-RestMethod 'http://127.0.0.1:8765/ready' -Headers @{ Authorization = "Bearer $token" }
```

- The launcher injects the HTTP contract environment (`JUMP_TRANSPORT`, `JUMP_HTTP_HOST`, `JUMP_HTTP_PORT`, `JUMP_HTTP_PATH`, `JUMP_HTTP_MAX_SESSIONS`, `JUMP_HTTP_SESSION_TIMEOUT`, `JUMP_HTTP_TOKEN`, plus the trusted `JUMP_PROFILE`/optional `JUMP_ALLOWED_OPS`) directly into the child process environment. It does **not** read `.env` or assume automatic dotenv loading.
- The installer generates a random token, stores it only in `secrets\http-token` with a current-user-only protected ACL, and never prints, logs, or passes it on the command line. Config, logs, and PID files are ACL-restricted; logs are rotated. The installer also checks that the running server answers a bounded real `GET /health` (`200 {"status":"ok"}`) and verifies rollback postconditions (task/root/processes gone) before claiming rollback success. `/mcp` and `/ready` require a single `Authorization: Bearer <token>` header; `/health` is the static unauthenticated liveness probe. `/ready` returns `200 {"status":"ready"}` only while listening with a valid policy and `503 {"status":"draining"}` while draining or when `JUMP_PROFILE`/`JUMP_ALLOWED_OPS` is invalid; it is not a desktop-readiness check. `stop.ps1` only terminates server processes verified by install path and CIM command line (`mcp --transport http`); unverifiable candidates are left alone and reported as failure.
- Sessionful HTTP sessions are bounded by `--max-sessions` and `--session-timeout`; a full quota returns `503 {"error":"session_limit_reached"}` with `Retry-After: 1` (including concurrent `initialize` races). Stateless MCP requests (protocol `2026-07-28`, no `Mcp-Session-Id`) do not consume session quota or expire, but still require auth/Host/Origin, obey the 1 MiB body limit, and share the global semaphore of 8 in-flight `execute` calls (excess returns a `server busy` tool error, not queued).
- Task Scheduler runs the launcher with the Interactive logon type and Limited run level, with restart-on-failure every minute (up to 999 attempts). It runs only while that user is logged into an interactive session (not a service/session 0), and ends at logoff; lock screen/UAC/elevated-window and multi-session/RDP limitations apply. `stop.ps1` disables the task until `start.ps1` re-enables it.
- Listen on loopback (`127.0.0.1`) by default and use a VPN or authenticated tunnel for remote access. For example, forward the same port over SSH with keepalives and forwarding-failure checks: `ssh -N -T -o ServerAliveInterval=30 -o ServerAliveCountMax=3 -o ExitOnForwardFailure=yes -L 127.0.0.1:8765:127.0.0.1:8765 user@windows-host`. OpenSSH does not auto-reconnect by itself; use a supervised reconnect loop, note that tunnels do not auto-start at logon/reboot, and keep the same port end-to-end so the HTTP `Host` header matches. See [SSH tunnel reconnection and limits](docs/HTTP.md#ssh-tunnel-reconnection-and-limits). Binding a specific VPN address requires `-AllowNonLoopback`; the scripts do not validate that the address is private/VPN and **never open or modify Windows Firewall**; add any restricted firewall rule manually and see [docs/HTTP.md](docs/HTTP.md#vpn-tunnel-and-restricted-firewall-guidance). There is no TLS/HTTP2, rate limit, or custom slow-header/body timeout; proxies must preserve exact `Host`/`Origin` and duplicate headers. Trust is the same Windows user account: ACLs do not isolate from same-user processes or administrators, the token is static until reinstall, and one token grants the configured profile and all sessions.
- `observe` is the default and recommended starting profile for HTTP clients. An observe-safe CodeMode capture call is:

  ```js
  const shot = await jump.screenshot({ monitor: "all", maxWidth: 0 });
  return { width: shot.width, height: shot.height, mime: shot.mime, jpegBytes: shot.jpegBytes, backend: shot.backend };
  ```

  A real remote validation call over an SSH tunnel returned one attached JPEG at 1920x1200 (407,124 bytes) in `observe`; image content was checked in memory and not saved or published. See [CodeMode capture example](docs/HTTP.md#codemode-capture-example-observe) and [validation and known limits](docs/HTTP.md#validation-and-known-limits).

See [docs/HTTP.md](docs/HTTP.md) for the full contract, trust/limits, client examples, VPN/tunnel and restricted-firewall guidance, token handling, logs, and session/stdio limitations.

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

The following capabilities are implemented in the current source tree. Noninteractive workspace checks and unit tests pass, and the scoped HTTP launcher validation is documented in [docs/HTTP.md](docs/HTTP.md#validation-and-known-limits); comprehensive live interactive Windows behavior beyond that scope remains pending integration verification.

| Area | What is implemented |
| --- | --- |
| MCP surface | Four tools: `execute({ code, timeoutMs? })`, `help()`, plus optional display-lifecycle tools `starting()` and `done()`. `execute` returns text/logs, attached JPEG images, and structured content (`id`, terminal `state`, `ok`, `result`, structured `error`, logs, image count, timings including `pausedMs`). `starting` holds the on-screen indicator and safety controls between calls while the model thinks; `done` releases the hold and returns control. Unknown request fields are rejected; `execute` is annotated destructive/not read-only, `help` read-only, and `starting`/`done` non-destructive/idempotent. At most 8 `execute` requests may be in flight; excess requests are rejected as busy. |
| Permissions and saved flows | Trusted-launcher `observe`/`supervised`/`autonomous` profiles and `JUMP_ALLOWED_OPS`; policy checks before every host operation, including nested flow calls. Saved flows are size/path validated and verified with a sibling SHA-256 `.trust` record; external edits fail closed unless explicitly approved by digest in the launcher environment. |
| Execution lifecycle and concurrency | Managed batches use a session-local FIFO desktop control queue (64 waiters, 120-second default acquisition timeout) across threads and JUMP processes, with checkpoints before and after host calls and in wait loops. Every exit path runs cleanup for held inputs, native caches, host state, overlay activity, and control ownership. |
| Human takeover and stop | Physical keyboard/mouse activity during a batch latches a takeover pause; mouse-operated `Pause`, `Continue`, `Emergency stop`, and `Reactivate manually` buttons are drawn inside the activity overlay's controls panel while a batch or explicit `starting` hold is active or paused/emergency-stopped, and physical `Ctrl+Alt+Pause` triggers emergency stop. Continue requires the foreground window baseline to be unchanged. |
| On-screen controls | The activity overlay's client label is marked reported by client/not verified, and its controls panel shows the `Pause` / `Continue` / `Emergency stop` / `Reactivate manually` buttons only while a batch is active, an explicit `starting` hold is active, or a pause/emergency latch needs action (not persistently). The recent-actions log is hidden by default and appears only with the explicit `JUMP_OVERLAY_SHOW_ACTIONS=1` opt-in; with it hidden, only a compact controls-only panel is drawn while actionable. Paused/emergency states keep the overlay visible even with `JUMP_OVERLAY=0` or after the activity grace period; mouse input passes through everywhere except the visible buttons, and the whole overlay is excluded from captures. |
| Apps and windows | Find and launch apps, locate windows, bring them into focus, and wait for changes. The Start Menu/UWP app index uses a validated schema-2 disk cache with authoritative launch-target re-checks and elevation gating. |
| Accessibility | Inspect the Windows UI Automation tree, locate controls, fill in fields, and verify values. Protected fields hide values from reads and value filters; walking and returned elements are bounded. |
| Input | Use the keyboard, mouse, and clipboard, including drag and scroll gestures. Internal paste preserves compatible clipboard formats by default when they can be restored safely. |
| Screen capture | Capture monitors, windows, or regions using DXGI with a GDI fallback and return images to the MCP client only when requested. No automatic screenshots are taken. |
| Automation | Combine conditions and waits, save parameterized JavaScript workflows, and run them again with integrity checks and nested policy enforcement. |
| On-screen feedback | Show the agent's activity in an overlay (pill with reported client label, optional recent-actions panel hidden by default with compact integrated Pause/Continue/Emergency stop/Reactivate controls only while actionable, cursor ripples). Typing, UIA values, and defense-in-depth action text show character counts or redacted summaries instead of entered text. |

Keep each `keyDown` and its matching `keyUp` in the same `execute` call. JUMP tracks explicit held keys and attempts to release them in reverse order on `keyUp`, pause/takeover, or batch end; a blocking Windows call can delay cleanup, and process termination or a crash can prevent it.

> [!WARNING]
> JUMP controls a real desktop. QuickJS isolates the JavaScript runtime, and permission profiles, saved-flow checks, privacy limits, and on-screen controls reduce risk, but they are not a complete security boundary. Use a trusted MCP client, a standard user account, and a test environment or VM. Under `autonomous` or a supervised grant, the agent can launch programs, type, and read information from your session. Your MCP client or its AI provider may receive and retain returned screenshots, logs, and tool results.

## Human takeover, cancellation, and data lifecycle

**Human takeover and on-screen controls.** The activity overlay itself (the pill showing who is controlling the PC, marked reported by client / not verified, plus the optional recent-actions panel) contains the mouse-operated `Pause`, `Continue`, `Emergency stop`, and `Reactivate manually` buttons. They are shown only while a batch is active, an explicit `starting` hold is active, or while a pause/emergency latch needs user action, never as a separate always-on window; when paused or emergency-stopped the overlay stays visible (even with `JUMP_OVERLAY=0` or after the activity grace period) so the user can resume or reactivate manually. The recent-actions log is hidden by default; set `JUMP_OVERLAY_SHOW_ACTIONS=1` (or `true`/`yes`/`on`) explicitly to show it. With it hidden, actionable states draw only the compact controls panel. Mouse input passes through the overlay everywhere except the visible buttons, and the overlay is excluded from captures. There is no keyboard shortcut for `Pause`/`Continue`. While a batch owns desktop control, physical keyboard/mouse activity (excluding JUMP-injected input and clicks on JUMP's visible control buttons) latches a takeover pause. Pause blocks the script at its next checkpoint, excludes paused time from the script timeout, releases held keys, and discards pre-pause attached screenshots, click-coordinate space, marks, and UIA selection because they are stale. No host call is replayed. `Continue` revalidates that the foreground window exactly matches the acquisition baseline; if it changed, the batch stops with `foreground_changed`. Re-capture and re-inspect after continuing. For 750 ms after `Continue`, plain mouse movement does not latch a new takeover (clicks, wheel, and keys still do). A takeover pause ends with the batch that caused it; a manual `Pause` stays latched until `Continue`.

**Explicit `starting` and `done` commands.** For multi-call work, the MCP client/agent can call the optional `starting()` tool before the first desktop operation and `done()` when finished or returning control. `starting` holds the on-screen indicator and the Pause/Continue/Emergency stop/Reactivate controls visible between `execute` calls even while the model is thinking, until `done` releases it promptly (or an active batch finishes). It is idempotent per session, does not acquire desktop control or block `execute`, and never grants permissions. `done` is safe and idempotent even without `starting`. Emergency stop clears all explicit holds; `starting` fails while automation is suspended by emergency stop / a cancelled batch and must be called again after manual reactivation. Session-bound servers (stdio/HTTP sessions) release leftover holds when the session/service ends; stateless HTTP requests share one process-wide hold released by `done`, emergency stop, or process exit. A session that stays open without calling `done` keeps the hold active until session end or emergency stop. Clients that never call `starting`/`done` keep the existing `execute` behavior unchanged, including the decorative overlay grace period.

**Emergency stop and cancellation keys.** The overlay's `Emergency stop` button or physical `Ctrl+Alt+Pause` latches a session-wide emergency stop, which cancels queued waiters, makes the active batch fail at its next checkpoint with `cancelled`, and rejects new acquisitions until `Reactivate manually` (rearm) is invoked. Rearm clears the emergency latch and pause flags but never revives a cancelled batch and never preempts a live owner that has not released. MCP request cancellation (`notifications/cancelled` or transport disconnect) is checked once immediately before `run_script`: it prevents a not-yet-started request from running, but does not cancel an already-running script and never triggers the global emergency stop for other jobs. The in-flight permit is held until the blocking task returns, and the result is discarded if the request is gone.

**Cancellation and control limitations.** Cancellation, pause, timeout, and cleanup are cooperative between Win32/DXGI/COM operations. A blocking native call already in progress can delay them until it returns; some loops only check between polling slices. Process termination or a crash cannot run cleanup. Control coordination is session-local (not across different Windows sessions/desktops), requires low-level input hooks, and fails closed when unavailable. The overlay control buttons are mouse-operated and mouse-only, laid out from the primary monitor scale on each render, and button enablement is heuristic from status text. A standard-integrity JUMP cannot send input to elevated windows due to UIPI, and UAC/secure desktop/lock screen cannot be automated.

**Data lifecycle and privacy.** CodeMode never takes automatic screenshots and never writes captured images to disk. Explicit `jump.screenshot` calls attach images in memory only for the current `execute` call; the MCP server returns them in the tool result, and the calling client/provider decides whether to forward or retain them. Every managed batch exit path releases owned inputs, drops cached DXGI frames and the UIA snapshot cache, releases control ownership, ends per-batch overlay activity (an explicit `starting` hold remains until `done`, emergency stop, or session/server end), and clears host images, logs, marks, coordinate space, and UIA selection. Returned images and results held by callers outlive that cleanup. Other CLI commands (`jump repl`, `jump agent`, `jump doctor`) have their own artifact behavior under `.jump` and are separate from the MCP server.

Internal `type` paste preserves and restores compatible memory-backed clipboard formats by default, but only if the clipboard sequence number still matches the sequence after JUMP wrote the paste text; if safe restoration is not possible it leaves the clipboard untouched and falls back to Unicode typing. Direct `clipboard.read`/`clipboard.write` are high-impact operations that access full clipboard text (bounded to 4,000,000 UTF-16 units), and `write` replaces the clipboard by design. Protected UIA fields suppress values from reads, value filters, and `uia.setValue`/`uia.fill` responses (which return an empty `value` for them), but labels are not redacted and detection is heuristic. Saved-flow integrity uses an adjacent SHA-256 trust record with no OS ACL or secret key; a same-user process that can write both files can rewrite trust, simultaneous writers are not locked, and reparse checks reduce but do not eliminate OS-level TOCTOU races. The app index cache has no cryptographic signature, is skipped when elevated, and is re-validated for launch targets via authoritative sources. `cargo check --workspace --locked` and `cargo test --workspace --locked` pass for the noninteractive unit tests (policy, cache validation, privacy helpers, CodeMode bridge, MCP request handling, HTTP transport/session handling, overlay/control helpers); comprehensive live interactive desktop behavior beyond the scoped HTTP validation remains unverified.

## Roadmap

Status reflects the current source tree. Checked items have implementation code present and pass the noninteractive workspace check and unit tests, but **comprehensive live interactive Windows behavior has not been verified** beyond the scoped HTTP validation in [docs/HTTP.md](docs/HTTP.md#validation-and-known-limits); nothing here is a claim of complete security.

- [x] **Execution lifecycle — code present; live behavior unverified.** Managed `execute` batches with stable IDs and terminal states, policy checks, timeouts/budgets, checkpoints, structured errors, and per-batch cleanup on success, error, timeout, cancellation, and unwinding.
- [x] **Permissions and trust — code present; live behavior unverified.** Trusted-launcher `observe`/`supervised`/`autonomous` profiles, `JUMP_ALLOWED_OPS`, fail-closed invalid configuration, elevated-flow denial, saved-flow SHA-256 trust records and explicit operator digest approval, and validated app-cache launch resolution.
- [x] **Privacy — code present; live behavior unverified.** Capture and images only on explicit request, in-memory batch lifecycle, clipboard preservation for compatible formats with Unicode fallback, protected UIA reads while allowing writes, bounded capture/encoding/input/UIA resources, and bounded logs/results/errors.
- [x] **Concurrency — code present; live behavior unverified.** Session-local cross-process FIFO desktop control queue with stale-owner reaping via PID plus process creation time, foreground baseline capture, and hook-availability fail-closed behavior.
- [x] **User takeover — code present; live behavior unverified.** Physical input takeover pauses at checkpoints, releases held keys, discards stale screenshots/click space/marks/UIA selection, and requires `Continue` with an unchanged foreground window.
- [x] **Emergency stop - code present; live behavior unverified.** `Emergency stop` button in the activity overlay or physical `Ctrl+Alt+Pause` cancels queued waiters and active batches at checkpoints, releases held inputs, and keeps automation suspended until manual `Reactivate manually` rearm.
- [x] **On-screen controls - code present; live behavior verified in this session.** `Pause`/`Continue`/`Emergency stop`/`Reactivate manually` buttons are drawn inside the activity overlay's panel only while a batch or explicit `starting` hold is active or paused/emergency-stopped; the recent-actions log is hidden by default (`JUMP_OVERLAY_SHOW_ACTIONS=1` opt-in); the overlay forces itself visible while paused/emergency-stopped (even with `JUMP_OVERLAY=0`), passes mouse input through outside the visible buttons, is excluded from captures, and keeps the reported/unverified client label on its pill.
- [ ] **Validation and remaining hardening - noninteractive checks pass; live validation pending.** `cargo check --workspace --locked` and noninteractive `cargo test --workspace --locked` pass (126 unit tests, including 37 for the MCP server and HTTP transport); HTTP launcher validation is summarized in [docs/HTTP.md](docs/HTTP.md#validation-and-known-limits). Still verify comprehensive live multi-instance, multi-monitor/DPI, interruption, clipboard, capture, native-control, and performance behavior on interactive Windows and exercise equal-risk edge cases. Known limits remain: cooperative cancellation cannot interrupt a blocking native call, process crashes skip cleanup, the flow trust sidecar has no OS ACL/secret-key protection against a same-user writer, and control coordination is session-local.

Development focuses on the MCP server. The optional commands for testing with external AI models run independently of the server.

## Documentation

- [Technical guide and auxiliary commands](docs/GUIDE.md)
- [HTTP launcher on Windows: interactive install, auth, /ready, SSH tunnel reconnection, validation and limits](docs/HTTP.md)
- [CodeMode API reference](crates/jump-codemode/src/help.md)
- [MVP security audit](docs/SECURITY-AUDIT.md)
- [Original technical plan](docs/PLAN.md) · Historical context. This README summarizes the current scope.
