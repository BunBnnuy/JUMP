# JUMP — Just Use My PC

A **computer-use MCP server for Windows**, written in Rust, focused on speed and **CodeMode**:
instead of dozens of atomic tools, JUMP exposes only two CodeMode MCP tools (`execute` and `help`)
plus two optional display-lifecycle tools (`starting` and `done`). The
model writes JavaScript that orchestrates the global `jump.*` API inside a QuickJS sandbox: in a
single call it can launch an app, wait for its window, type, click, verify with a screenshot, and
return text + images.

JUMP controls a real desktop. Its permission policy and saved-flow integrity checks come only
from the **trusted launcher process environment**, and it keeps native on-screen safety controls
separate from the decorative activity overlay. Read the [Security and trust](#security-and-trust)
section before enabling autonomous mode.

## Requirements

- Windows 10/11 x64 and an interactive desktop session (it does not work as a session 0 service).
- Windows PowerShell 5.1 for the optional per-user HTTP launcher scripts in
  [`scripts/http/`](../scripts/http/); see [docs/HTTP.md](HTTP.md).
- Stable Rust with the MSVC toolchain (tested with 1.99) and Visual Studio Build Tools (C++).
- PowerShell 5.1 only to enumerate UWP/MSIX apps when the Start Menu app index is scanned. JUMP
  resolves `powershell.exe` from the Windows system directory, never from `PATH`.

## Build

```powershell
cargo build --release --locked -p jump-mcp
# binary: target\release\jump.exe
cargo test --workspace
```

## Security and trust

### Trusted launcher configuration (not `.env`)

`jump mcp` reads permissions from its own process environment. Configure them in the **MCP
client's launcher configuration** (the client starts `jump.exe` with these variables) or in the
parent process environment for CLI commands. Do not put security settings in `.env`: the MCP
server does not load `.env`, and `.env` is only for the optional `jump agent` / `jump models` /
`jump doctor` provider settings.

**Default / observe fallback:** if `JUMP_PROFILE` is missing or empty, JUMP starts in `observe`
(inspection/read operations only). This is the safe configuration for clients that only need to
inspect windows or take screenshots.

**Autonomous (full access):** set `JUMP_PROFILE=autonomous` in the trusted launcher environment.
This enables all classified operations unless `JUMP_ALLOWED_OPS` narrows them. Use it only with a
trusted client and a test session or VM.

**Supervised (ordinary interaction, explicit grants):** set `JUMP_PROFILE=supervised`. Without
`JUMP_ALLOWED_OPS`, observe and ordinary interaction operations are allowed and high-impact
operations (`launch`, `clipboard.read`, `clipboard.write`, `flows.save`, `flows.remove`) are
denied. **When `JUMP_ALLOWED_OPS` is set in supervised mode, the list is also the restriction:**
only exact listed operations are allowed, so include every observe/interactive operation you
want plus the high-impact operations you explicitly grant.

```jsonc
// OpenCode (opencode.json): autonomous via the client's process environment.
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "jump": {
      "type": "local",
      "command": ["C:\\dev\\JUMP\\target\\release\\jump.exe", "mcp"],
      "environment": {
        "JUMP_PROFILE": "autonomous"
      },
      "enabled": true
    }
  }
}
```

```json
// Claude Desktop (claude_desktop_config.json): autonomous via env.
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

```toml
# Codex (~/.codex/config.toml): autonomous via the server's env table.
[mcp_servers.jump]
command = 'C:\dev\JUMP\target\release\jump.exe'
args = ["mcp"]
env = { JUMP_PROFILE = "autonomous" }
```

For a minimal **observe fallback** configuration, omit the `env` / `environment` block entirely
(or set `JUMP_PROFILE` to `observe`). To keep observe-only mode and narrow it further, for example:

```json
"env": {
  "JUMP_PROFILE": "observe",
  "JUMP_ALLOWED_OPS": "help, state, windows, screenshot"
}
```

A usable **supervised grant** example that allows all ordinary operations plus `launch`,
`clipboard.read`, and `flows.save` (while still denying `clipboard.write` and `flows.remove`):

```json
"env": {
  "JUMP_PROFILE": "supervised",
  "JUMP_ALLOWED_OPS": "help, log, screenshot, windows, state, monitors, apps, wait, waitForWindow, mark, waitForChange, uia.tree, uia.query, uia.fill, flows.list, flows.read, click, move, drag, scroll, press, keyDown, keyUp, type, focus, uia.click, uia.invoke, uia.setValue, launch, clipboard.read, flows.save"
}
```

Use the same `env`/`environment` keys with the JSON clients shown above; in the Codex TOML example,
put them inside `env = { ... }`. Restart the MCP server/client after changing launcher variables.
For CLI use (`jump repl`, `jump agent`, `jump bench`), set the same variables in the process
environment before starting the command, for example
`$env:JUMP_PROFILE = "autonomous"` in PowerShell.

### Permission profiles

`JUMP_PROFILE` is trimmed and matched case-insensitively. Missing or empty defaults to `observe`.
An invalid profile value, a non-Unicode policy variable, or an unknown `JUMP_ALLOWED_OPS` entry
makes policy configuration invalid and **every** operation check fails closed until fixed.

| Profile | Allowed operations without `JUMP_ALLOWED_OPS` |
|---|---|
| `observe` (default) | `help`, `log`, `screenshot`, `windows`, `state`, `monitors`, `apps`, `wait`, `waitForWindow`, `mark`, `waitForChange`, `uia.tree`, `uia.query`, `uia.fill`, `flows.list`, `flows.read` |
| `supervised` | All `observe` operations plus `click`, `move`, `drag`, `scroll`, `press`, `keyDown`, `keyUp`, `type`, `focus`, `uia.click`, `uia.invoke`, `uia.setValue`. High-impact operations require a grant. |
| `autonomous` | All 33 classified operations, including `help`, `log`, observation, interaction, and high-impact operations |

High-impact operations: `launch`, `clipboard.read`, `clipboard.write`, `flows.save`,
`flows.remove`.

`JUMP_ALLOWED_OPS` is an optional comma- and/or whitespace-separated list of exact operation
names:

- In `observe` it can only narrow the observe set; it can never grant actions.
- In `supervised` a non-empty list becomes the restriction and trusted-launcher grant channel:
  only listed operations are allowed, and listed high-impact operations may be granted.
- In `autonomous` a non-empty list restricts operations to the listed set.
- Empty or whitespace-only means no allowlist.

Every host operation is checked before dispatch, including `help`, `log`, and nested flow code.
`uia.fill` by itself only resolves a label to a field, but the JavaScript helper then calls
`uia.setValue`, which is a separate interactive operation and is denied under `observe`.

MCP request metadata, tool arguments, `clientInfo`, window titles, and screen content never
select or elevate the profile. A client-reported name is only a sanitized, bounded display label
marked as reported and unverified. Invalid `execute`/`help`/`starting`/`done` arguments and
oversized requests are rejected by the MCP server; policy enforcement also re-runs inside CodeMode
for every operation. `starting`/`done` are UI lifecycle tools, not CodeMode host operations: they do
not need a `JUMP_ALLOWED_OPS` entry and never grant desktop permissions.

### Process environment reference

| Variable | Default | Purpose |
|---|---|---|
| `JUMP_PROFILE` | `observe` | Permission profile: `observe`, `supervised`, or `autonomous`. Read from process environment only. |
| `JUMP_ALLOWED_OPS` | unset | Optional exact operation allowlist / supervised grant list. Read from process environment only. |
| `JUMP_FLOW_APPROVED_DIGEST` | unset | One SHA-256 digest (64 hex characters, optional `sha256:` prefix) temporarily approved for reading a flow. Process environment only. |
| `JUMP_FLOW_APPROVED_DIGESTS` | unset | One or more approved digests separated by commas/whitespace. Process environment only. |
| `JUMP_FLOWS_DIR` | `.jump/flows` | Saved-flow directory. The path and its files must not contain reparse points/symlinks. |
| `JUMP_OVERLAY` | `1` | `0`/`false`/`off`/`no` hides only the decorative activity overlay. Native safety controls still start. |
| `JUMP_SOURCE_APP` | auto | Display-only source name; otherwise the client-reported label is used. |
| `JUMP_OVERLAY_GRACE_MS` | `5000` | Decorative overlay linger time after a batch when no explicit `starting` hold is active (clamped 500-60000 ms). |
| `JUMP_OVERLAY_SHOW_ACTIONS` | `0` | Recent-actions log is hidden by default; `1`/`true`/`yes`/`on` explicitly shows it (controls still appear while actionable). |
| `JUMP_OVERLAY_SHOW_IN_CAPTURE` | `0` | Debug only: shows the decorative layer in captures; safety controls remain excluded. |
| `JUMP_CAPTURE` | `auto` | Capture backend: `auto` (DXGI with GDI fallback), `dxgi`, or `gdi`. |
| `JUMP_TRANSPORT` | unset (`stdio` default) | Optional transport selection set by the HTTP launcher (`http`). |
| `JUMP_HTTP_HOST` | unset | HTTP bind IP literal; the Windows launcher default is `127.0.0.1`. |
| `JUMP_HTTP_PORT` | unset | HTTP TCP port; launcher default `8765` (1024-65535). |
| `JUMP_HTTP_PATH` | unset | HTTP MCP path; launcher default `/mcp`. |
| `JUMP_HTTP_MAX_SESSIONS` | unset | Maximum concurrent HTTP sessions; launcher default `4`. |
| `JUMP_HTTP_SESSION_TIMEOUT` | unset | HTTP session timeout in seconds; launcher default `900`. |
| `JUMP_HTTP_TOKEN` | unset | Bearer token for remote HTTP requests; generated into an ACL-protected file and injected by the launcher only. |

The optional Windows PowerShell scripts in [`scripts/http/`](../scripts/http/) inject the HTTP
variables and `JUMP_PROFILE`/optional `JUMP_ALLOWED_OPS` directly into the server process
environment. They never rely on automatic `.env` loading. See [docs/HTTP.md](HTTP.md) for the
CLI/environment contract, installation, token/ACL handling, endpoints (`/mcp`, `/health`,
`/ready`), VPN/tunnel and restricted-firewall guidance, client setup, and session limits.

### Saved-flow integrity

Saved flows live in `<JUMP_FLOWS_DIR or .jump/flows>/<name>.js`. Names are limited to letters,
digits, `_`, `-`, and `.` (max 64 characters, no leading dot, no `..`). Flow content is limited to
256 KiB. Reading, saving, and forgetting flows also refuse when the Windows process token is
elevated or elevation cannot be verified.

- `flows.save` writes the flow and then a sibling `<flow-file>.trust` JSON record
  (`version: 1`, `algorithm: "sha256"`, `digest`, `provenance: "local-save"`) using
  same-directory temporary files and renames. The digest covers the exact saved bytes.
- `flows.read` verifies UTF-8, the size bound, path safety, and the SHA-256 digest. Missing,
  corrupt, or mismatched trust records fail closed. `flows.list` returns only verified trusted
  flows and is bounded in entries and description length.
- A pre-existing or externally edited flow must be re-saved locally or explicitly approved for
  the current process through `JUMP_FLOW_APPROVED_DIGEST` or `JUMP_FLOW_APPROVED_DIGESTS`.
  Approval is checked at read time and is not persisted; remove the variable to revoke it.
  Malformed approval configuration fails flow reads closed.
- `flows.remove` deletes both the flow and its trust record; missing files are idempotent.
- Paths with `..`, reparse points, or symlinks anywhere in the existing path chain are rejected;
  files are opened with `FILE_FLAG_OPEN_REPARSE_POINT` on Windows.

Limitations: the trust sidecar is adjacent to the flow and has no OS ACL, secret key, or
cryptographic signature beyond the digest. A same-user process that can rewrite both files can
rewrite trust. Simultaneous writers are not protected by a cross-process lock. A crash between
the flow write and trust write fails closed on the next read. Reparse checks reduce but do not
eliminate OS-level TOCTOU races.

### Execution controls, privacy, and cleanup

- **Desktop-wide FIFO control queue:** managed batches coordinate across JUMP processes and
  threads in the interactive session through a session-local shared control state
  (`Local\JUMP.Control.V1.*`). One batch owns desktop control at a time; waiters queue in FIFO
  order with a 64-waiter bound and a 120-second default acquisition timeout. Acquisition captures
  the current foreground window as the baseline, and low-level keyboard/mouse monitoring hooks
  must be installed; if the control state or hooks are unavailable, acquisition fails closed
  (`control_unavailable`).
- **Pause and user takeover:** manual `Pause` (overlay button) or physical keyboard/mouse activity
  while a batch owns control latches a pause. Injected JUMP input and clicks on JUMP's visible
  overlay control buttons do not trigger takeover. The script blocks at its next host-call checkpoint; paused
  time is excluded from the script timeout. On `Continue`, `Batch::checkpoint` revalidates that the
  foreground window exactly matches the acquisition baseline; if it changed, the batch stops with
  `foreground_changed`. Held keys are released when pausing, and pre-pause attached screenshots,
  click-coordinate space, marks, and UIA window selection are discarded because they are stale.
  No host call is replayed; scripts must recapture/re-inspect after resuming.
  For 750 ms after `Continue`, plain mouse movement does not latch a new takeover (clicks, wheel,
  and keys still do). A takeover pause ends with the batch that caused it; a manual `Pause` stays
  latched until `Continue`.
- **Emergency stop:** the overlay's `Emergency stop` button or physical `Ctrl+Alt+Pause` latches a
  session-wide suspension, cancels queued waiters, and makes the active batch fail at its next
  checkpoint with `cancelled`; new acquisitions are rejected. `Reactivate manually` (rearm)
  clears the emergency latch and pause flags, but never revives a cancelled batch and never
  preempts a live owner that has not released yet. Native operations also poll
  `control::cancelled()` cooperatively.
- Each managed `execute` call runs as a CodeMode batch with checkpoints before and after every
  host call, in the QuickJS interrupt handler, and in cooperative wait loops, plus cleanup on
  normal completion, errors, timeouts, and cancellation. `run_script_isolated` is the offline
  test runner: it enforces the same sandbox, budgets, policy, and local timeout but never
  acquires a control batch, calls the controller, or touches desktop/overlay hooks.
- Explicit `keyDown` keys are tracked per batch and released in reverse order on `keyUp`, pause,
  or batch end, only after successful injection. Mouse modifiers/buttons held inside
  `click`/`drag`/`press` are released on failure paths. Cleanup is best effort and cannot undo a
  process crash or interrupt a blocking native call already in progress.
- On exit, `finish_batch` releases cached DXGI frames and clears the UIA snapshot cache; the next
  DXGI capture restores its cache lazily. CodeMode never takes automatic screenshots and does not
  persist returned images to disk; explicit `jump.screenshot` calls attach images only when
  requested, and callers (MCP/agent/REPL/doctor) own how returned images are delivered or saved.
- **On-screen safety controls:** the activity overlay (blue border, pill label, optional
  recent-actions panel, cursor ripples) integrates the mouse-operated `Pause`, `Continue`,
  `Emergency stop`, and `Reactivate manually` buttons directly in its panel. They are visible only
  while a batch is active, an explicit `starting` hold is active, or a pause/emergency latch needs
  user action - there is no separate always-on control window. The recent-actions log is hidden by
  default; set `JUMP_OVERLAY_SHOW_ACTIONS=1`/`true`/`yes`/`on` in the trusted launcher environment
  to show it. With it hidden, only the compact controls panel is drawn while actionable. When
  paused or emergency-stopped, the overlay stays visible even if `JUMP_OVERLAY=0` (or
  `overlay::disable()`) or after the activity grace period, so the user can resume or reactivate
  manually. Mouse input passes through the overlay everywhere except the visible buttons
  (`WM_NCHITTEST` returns `HTTRANSPARENT` elsewhere), clicks on those buttons do not trigger the
  physical-takeover hook, and the overlay is excluded from captures. The pill label carries the
  client identity marked as reported by the client, not verified, and guidance lines explain
  paused/emergency states; raw status, elevation and profile are not shown.
- The overlay redacts typed text and UIA values to character counts and applies
  defense-in-depth redaction to action text. `JUMP_OVERLAY=0` hides the overlay during normal
  activity; a paused or emergency-stopped state still shows it with the control buttons.
- **Explicit `starting`/`done` activity hold:** call the optional MCP tools `starting()` before the
  first desktop operation and `done()` when finished or returning control. `starting` keeps the
  on-screen indicator and safety controls visible between `execute` calls (including while the model
  thinks) until `done` releases the hold promptly when no batch is active; it is idempotent per
  session, does not acquire desktop control or block `execute`, and is optional (clients that never
  call it keep the existing per-batch overlay/grace behavior). Emergency stop clears all explicit
  holds; `starting` fails while automation is suspended by emergency stop / a cancelled batch and
  must be called again after manual reactivation. Session-bound servers (stdio/HTTP sessions) release
  leftover holds when the session/service ends; stateless HTTP requests share one process-wide hold
  released by `done`, emergency stop, or process exit. A client that keeps a session open and never
  calls `done` leaves the hold active until session end or emergency stop. The hold never survives
  process termination.
- **Limits:** scripts are limited to 64 KiB (`MAX_SCRIPT_BYTES`), `timeoutMs` to 100–600000 ms
  (default 30000), attached images to 8 per call with a 4 MiB raw-JPEG per-image budget and an
  8 MiB total raw-JPEG budget per batch, and the MCP server accepts at most 8 in-flight
  `execute` requests (excess requests are rejected immediately). QuickJS has a 128 MiB memory
  limit and 1 MiB stack; console logs (200 entries, 2000 chars each, 16000 total), result text,
  and errors are truncated.
- **Cancellation limits:** cancellation is cooperative between Win32/DXGI/COM operations. A
  blocking native call can delay timeout/cancel/pause until it returns. MCP request cancellation
  (`notifications/cancelled` or transport disconnect) is checked once immediately before
  `run_script` is invoked: it prevents a not-yet-started request from running, but does not cancel
  a script already inside `run_script` and never triggers the global emergency stop for other
  jobs. Process termination cannot run cleanup.
- **Overlay control and control-state limits:** the buttons are drawn in the layered overlay
  (mouse-only, no keyboard focus activation) and re-laid out from the primary monitor scale on
  each render; button enablement is classified heuristically from status text. Control
  coordination is session-local (not across different Windows sessions/desktops), and the
  foreground baseline is an exact HWND match. A standard-integrity JUMP cannot send input to
  elevated windows due to UIPI; UAC/secure desktop/lock screen cannot be automated.

### Clipboard, UIA, and capture resource rules

- `jump.type` in `auto`/`paste` mode preserves the clipboard by default
  (`restoreClipboard` defaults to `true`). Before replacing clipboard text it snapshots all
  compatible memory-backed formats, then restores them only if the clipboard sequence number
  still matches the sequence after JUMP wrote the paste text; later user/app changes are never
  overwritten. If a safe snapshot is impossible (handle/delayed/unsupported formats), it leaves
  the clipboard untouched and falls back to Unicode typing (12 ms default delay).
  `restoreClipboard: false` deliberately leaves the pasted text on the clipboard. Restoration is
  best effort and can be partial on failure or if another process races the final restore.
- `jump.clipboard.read()` / `jump.clipboard.write(text)` access the full clipboard text directly
  and are high-impact operations; text is bounded to 4,000,000 UTF-16 units.
- UIA reads suppress values for password-like fields using `CurrentIsPassword` and conservative
  sensitive-name heuristics, including snapshot/cache values and value-based filter matching.
  Writes are still attempted, but `uia.setValue` (ValuePattern and keyboard fallback) and
  `uia.fill` return an empty `value` for protected fields. UIA walking is capped at 2,000 inspected
  nodes, 420 raw candidates, 300 returned elements, and 4,096 characters per raw value. Password
  detection is heuristic for fields that do not expose `IsPassword`; field names/labels are not
  redacted.
- Capture and JPEG encoding validate positive dimensions, maximum dimension 16,384 px, maximum
  pixels 33,554,432, raw frame size 192 MiB, JPEG output 32 MiB, and a 256 MiB temporary-memory
  budget. Frame buffer lengths must match dimensions.

### Application index cache

The Start Menu/UWP app index is cached in memory and on disk at
`%LOCALAPPDATA%\JUMP\apps-cache.json` (falling back to `%TEMP%\jump-apps-cache.json`), with a
12-hour TTL and `refresh: true` / `jump apps --refresh` forcing a rescan.

- Disk cache schema version is 2, with strict metadata, size (4 MiB), entry count (5,000),
  duplicate-name, kind, path/name, AUMID, argument, and field validation. Non-regular files,
  symlinks, stale/future-dated caches, empty caches, and malformed entries are rejected as
  misses and rebuilt atomically from authoritative sources through unique temp files.
- Cache load and save are skipped when JUMP is elevated or elevation cannot be determined;
  elevated processes scan authoritative sources into memory only.
- Before launch resolution uses a cached entry, Start Menu `.lnk` targets/arguments are re-read
  authoritatively with `IShellLinkW` and validated under the known Programs/CommonPrograms
  folders with a matching shortcut stem; UWP entries are checked with
  `SHCreateItemFromParsingName("shell:AppsFolder\\<AUMID>")`. A failed cached candidate triggers
  one bounded rescan from source.
- UWP enumeration runs the system-directory PowerShell binary with a fixed script, bounded
  output, and cancellation. Partial or cancelled scans are not cached.
- Limitations: the cache has no cryptographic signature/MAC. Same-user tampering can force a
  cache miss/rescan or alter non-launch list metadata, and authoritative re-validation does not
  prove a cached UWP display name matches the package's current localized name. Shortcut files
  remain subject to normal Windows TOCTOU/ACL behavior, and shell/COM resolution requires an
  interactive session unless noted otherwise. Cache location follows `LOCALAPPDATA`/`TEMP`.

## Optional test-harness configuration (`.env`)

Only the auxiliary `jump agent`, `jump models`, and `jump doctor` commands use an AI provider.
The MCP server (`jump mcp`) does not need a key, does not load `.env`, and makes no network
calls. Copy `.env.example` to `.env` (already git-ignored) only for those auxiliary commands:

```dotenv
OPENCODE_BASE_URL=https://opencode.ai/inference/go/openai/v1
OPENCODE_API_KEY=...
JUMP_AGENT_MODEL=deepseek-v4.1-flash-fast
```

`jump agent` / `jump models` / `jump doctor` load `.env` by searching upward from the current
directory, and for those provider keys `.env` values take priority over inherited environment
variables. **Do not put security controls or HTTP settings in `.env`** (`JUMP_PROFILE`,
`JUMP_ALLOWED_OPS`, `JUMP_FLOW_APPROVED_DIGEST(S)`, `JUMP_FLOWS_DIR`, `JUMP_HTTP_*`, etc.). The
MCP policy reads the process environment only; configure permissions and approvals in the trusted
launcher environment. The optional Windows HTTP launcher injects its HTTP variables itself and
never assumes dotenv support; the token belongs only in its ACL-protected token file.
`JUMP_AGENT_REASONING` or `--reasoning` sets optional reasoning effort for `jump agent`.

`jump agent` saves `run.json` and screenshots under `.jump/runs/run-*/` and sends screenshots and
tool output to the configured provider; review its privacy policy before using real desktop data.

## Using JUMP as an MCP server

Launch `jump.exe mcp` over stdio from a trusted client. The examples under
[Trusted launcher configuration](#trusted-launcher-configuration-not-env) show the client config
for OpenCode (`environment`), Claude Desktop (`env`), and Codex (`env` table), including the
autonomous configuration, observe fallback, and supervised grant examples.

Exposed tools:

- `execute({ code, timeoutMs? })` → `content: [text, JPEG images…]` + `structuredContent`
  `{ok, result, error, logs, images, timings, id, state, errorInfo}`; `isError: true` on
  failures. Limits: 64 KiB script, timeout 100–600000 ms (default 30000), 8 attached images.
- `help()` → full `jump.*` reference plus the active server policy, effective profile/allowlist,
  operation tiers, lifecycle tools, request limits, and execution grants.
- `starting()` → optional explicit activity hold; keeps the on-screen indicator and
  Pause/Continue/Emergency stop/Reactivate controls visible between calls while the model thinks.
  Structured result `{ok: true, active: true, overlayEnabled}`. Fails while emergency stop / a
  cancelled batch is suspending automation; idempotent per session. It is a UI lifecycle tool, not
  a CodeMode host operation, so it requires no `JUMP_ALLOWED_OPS` entry and grants no permissions.
- `done()` → releases the explicit hold and returns control promptly when no batch is active;
  safe and idempotent even if `starting` was not called or emergency stop already cleared it.
  Structured result `{ok: true, active: false}`.

The `help` tool and `jump.help()` report the policy/control state read from the environment.
Unknown JSON fields in `execute`/`help`/`starting`/`done` arguments are rejected. MCP annotations
mark `execute` as destructive/not read-only, `help` as read-only, and `starting`/`done` as
non-destructive/idempotent. `starting`/`done` are optional lifecycle tools and do not change the
`execute`/`help` contract or require `JUMP_ALLOWED_OPS` entries.

API reference: [`crates/jump-codemode/src/help.md`](../crates/jump-codemode/src/help.md).

### Optional HTTP transport on Windows (PowerShell launcher)

`jump.exe mcp` over **stdio** remains the default and recommended local transport. For remote or
long-lived HTTP use, the opt-in scripts in [`scripts/http/`](../scripts/http/) install, start, stop,
and uninstall a per-user Windows HTTP server. They require a `jump.exe` implementing this contract:

```text
jump.exe mcp --transport http --host 127.0.0.1 --port 8765 --path /mcp --max-sessions 4 --session-timeout 900
```

The launcher injects `JUMP_TRANSPORT=http`, `JUMP_HTTP_HOST`, `JUMP_HTTP_PORT`, `JUMP_HTTP_PATH`,
`JUMP_HTTP_MAX_SESSIONS`, `JUMP_HTTP_SESSION_TIMEOUT`, `JUMP_HTTP_TOKEN`, `JUMP_PROFILE` (default
`observe`), and optional `JUMP_ALLOWED_OPS` directly into the child process, without reading `.env`
or writing persistent environment variables. A per-user Scheduled Task starts it at logon in the
current user's **interactive session** (`Interactive` token, `Limited`, restart on failure every
minute up to 999 attempts). It is not a service/session 0, ends at logoff, and does not bypass
lock-screen, UAC, elevated-window, or single-desktop/session limitations.

- Install from the repository root in the target user's interactive Windows PowerShell 5.1 desktop
  session (no administrator rights): `powershell.exe -NoProfile -ExecutionPolicy Bypass -File
  .\scripts\http\install.ps1 -Executable .\target\release\jump.exe -Profile observe` (optional
  `-BindAddress`, `-AllowNonLoopback`, `-Port`, `-Path`, `-MaxSessions`, `-SessionTimeoutSeconds`,
  `-AllowedOps`). Installation starts the server immediately, verifies the PID and a bounded real
  `GET /health`, and rolls back task/files/processes if the binary or probe fails. Reinstalling
  requires uninstalling first; uninstall and reinstall rotates the token.
- Lifecycle: `.\scripts\http\start.ps1`, `.\scripts\http\stop.ps1`, and
  `.\scripts\http\uninstall.ps1` (installed under `%LOCALAPPDATA%\JUMP\http`). `stop.ps1` disables
  the task so it does not restart; `start.ps1` re-enables it.
- The installer generates a random token and stores it only in `secrets\http-token` with a
  protected ACL limited to the current user (config, logs, and PID files are ACL-restricted too).
  Scripts never print or log the token and never pass it on a command line. The launcher always
  injects it; `/mcp` and `/ready` require a single `Authorization: Bearer <token>` header (`401`
  + `WWW-Authenticate: Bearer` otherwise), while `/health` is the static unauthenticated liveness
  probe returning `{"status":"ok"}`. `/ready` returns `{"status":"ready"}` only when listening and
  policy configuration is valid; it returns `503 {"status":"draining"}` while draining or when
  `JUMP_PROFILE`/`JUMP_ALLOWED_OPS` is invalid, and never checks the desktop. Do not place tokens
  in `.env`, URLs, or logs. A direct loopback CLI bind without a token allows unauthenticated
  `/mcp` but `/ready` still returns `401`; the launcher always sets a token.
- The installer waits for the verified server PID and a bounded real `GET /health`, and verifies
  rollback of task/files/processes before reporting success. `stop.ps1` only stops server
  processes whose install path and CIM command line (`mcp --transport http`) are verified; if
  identity cannot be verified it refuses to kill and reports failure.
- Sessionful HTTP sessions are bounded by `--max-sessions` and `--session-timeout`; when full,
  session-creating `initialize` returns `503 {"error":"session_limit_reached"}` with
  `Retry-After: 1` (including concurrent races). Stateless MCP requests (protocol `2026-07-28`,
  no `Mcp-Session-Id`) do not create sessions and are not subject to session quota/expiry, but
  still obey auth, Host/Origin, the 1 MiB body limit, and the shared global semaphore of 8
  in-flight `execute` calls (excess returns a `server busy` tool error, not queued). Each session
  has an isolated worker/transport; all sessions act on the same user's interactive desktop.
- Default binding is loopback `127.0.0.1`. Use a VPN or authenticated tunnel for remote access.
  For SSH, keep the same port on both ends so `Host` matches, enable keepalives and
  `ExitOnForwardFailure=yes`, and use an external reconnect loop because OpenSSH exits on failure
  and tunnels are runtime processes, not persistent services:
  `ssh -N -T -o ServerAliveInterval=30 -o ServerAliveCountMax=3 -o ExitOnForwardFailure=yes -L 127.0.0.1:8765:127.0.0.1:8765 user@windows-host`.
  See [SSH tunnel reconnection and limits](HTTP.md#ssh-tunnel-reconnection-and-limits). If binding
  a specific VPN address with `-AllowNonLoopback`, configure a **restricted** inbound firewall
  rule manually (VPN address, trusted remote address, TCP 8765, Private profile). The scripts
  **never open or modify Windows Firewall**, reject wildcard binds, and do not validate that a
  specific bind address is private/VPN. There is no TLS/HTTP2, rate limit, custom slow-header/body
  timeout, or configurable Host/Origin/CORS allowlist; proxies must preserve exact `Host`/`Origin`
  and duplicate headers.
- Trust boundary is the current Windows user account, not isolation between processes: ACLs
  protect against other standard users, but same-user processes and administrators can read the
  token/config/logs, inspect process memory/environment, or take ownership. The token is static
  until reinstall with no per-client identity or hot revocation; one token grants the configured
  profile and all sessions. Logs may contain sensitive desktop data. Use a standard account and
  `observe` unless a trusted client needs more.
- **Observe-safe CodeMode capture example** (same CodeMode tool over stdio or Streamable HTTP):

  ```js
  const shot = await jump.screenshot({ monitor: "all", maxWidth: 0 });
  return { width: shot.width, height: shot.height, mime: shot.mime, jpegBytes: shot.jpegBytes, backend: shot.backend };
  ```

  In the 2026-12-22 validation, a remote `execute` call over the tunneled HTTP endpoint in
  `observe` returned an attached JPEG at 1920x1200 (407,124 bytes), checked in memory and not
  saved or published. See [CodeMode capture example](HTTP.md#codemode-capture-example-observe)
  and [validation and known limits](HTTP.md#validation-and-known-limits).
- See [docs/HTTP.md](HTTP.md) for the full installation steps, trust/limits, client header
  examples, VPN/tunnel and restricted-firewall example, `-KeepLogs` cleanup note, token
  retrieval, log locations, session/stateless semantics, validation results, and stdio comparison.

## Commands

```powershell
jump doctor                      # diagnostics: DPI, monitors, capture, windows, apps, OpenCode API
jump repl                        # runs CodeMode JS directly (stdin or interactive); saves images in .jump\repl
jump apps [query] [--refresh]    # searches the app index
jump models                      # lists models from the OpenCode endpoint
jump bench [--runs N] [--json]   # generic benchmark: capture, UIA, windows, apps, waits, flows
jump agent "<task>" [--model M] [--max-steps N] [--max-tokens T] [--keep-images K] [--timeout-ms MS] [--reasoning low]
```

`jump repl`, `jump bench`, and `jump agent` execute through the same CodeMode policy as `jump
mcp`; by default they start in `observe`. Set `JUMP_PROFILE` in the process environment for
actions.

Harness example:

```text
> jump agent "Focus the window 'JUMP Test Pad', type 'hello', take a screenshot, and confirm."
step 1 | LLM 1807ms | execute 421ms | ok | 1 img | ...
...
steps=4 toolCalls=3 llm=5324ms tool=1713ms tokens=9855→620 cost=$0.00325 ok=true
```

## `jump.*` API (summary)

```js
await jump.screenshot({ window, monitor, region, quality, maxWidth, includeCursor, attach }) // attaches image
await jump.uia.tree({ window, role, name, value, equals, contains, interactiveOnly, includeText, maxElements })
await jump.uia.query(opts); await jump.uia.find(target)
await jump.uia.setValue(id, "text"); await jump.uia.click(id); await jump.uia.invoke(id)
await jump.uia.fill("Label", "text", { window }); await jump.uia.clickText("OK", { role: "button" })
await jump.waitForElement({ window, role, name, value, enabled, timeoutMs, pollMs })
await jump.waitForValue({ window, role, name, equals | contains | value, timeoutMs })
await jump.waitForWindowClosed(sel); await jump.waitForFocus(sel)
await jump.actAndVerify(async () => { /* action */ }, { expect: "change"|"element"|"value"|"window"|"windowClosed"|"focus", retries: 0 })
await jump.launch("notepad", { args, cwd, waitForWindow, timeoutMs }); await jump.waitForWindow(sel, { timeoutMs })
await jump.observe(async () => { await jump.click(640, 360); }, { timeoutMs: 3000 })
const m = await jump.mark(); await jump.waitForChange({ since: m.id }); await jump.waitForChange({ timeoutMs })
await jump.flows.list(); await jump.flows.save(name, code, { description }); await jump.flows.run(name, args)
await jump.click(x, y, { button, count, modifiers, screen })
await jump.move(x, y, opts); await jump.drag(from, to, opts); await jump.scroll(x, y, dy, dx, opts)
await jump.press("ctrl+shift+t"); await jump.type("text", { method: "auto"|"unicode"|"paste", delayMs, restoreClipboard }); await jump.keyDown("shift"); await jump.keyUp("shift")
await jump.windows("text" | {app,title,any,id}); await jump.focus(id | "text" | {app,title,any})
await jump.state(); await jump.monitors(); await jump.apps("calc"); await jump.clipboard.read()/write(t)
help(); await jump.help()
```

Saved flows are verified JS recipes in `<JUMP_FLOWS_DIR or .jump/flows>/<name>.js`, run in the
same CodeMode sandbox with policy checks on nested operations. Flow names are validated and
`.trust` digests are checked before code is returned. Details and examples are in
[`help.md`](../crates/jump-codemode/src/help.md).

## Windows lessons

- **Typing:** `jump.type` uses the clipboard + Ctrl+V by default and preserves the clipboard by
  default. Use `{method:"unicode"}` if an app rejects paste; it types character by character with
  a default 12 ms delay (WinUI/Notepad can drop characters when sent too fast).
- **Coordinates:** every `execute` starts with no capture space. Call `jump.screenshot()` in the
  same call before clicking by image coordinates, or pass `{screen:true}` for physical pixels.
  Pause/user takeover releases held keys and discards the old coordinate space, attached
  screenshots, marks, and UIA selection; after continuing, re-capture or re-inspect before
  acting. `Continue` also refuses if the foreground window changed from the batch baseline.
- **UIPI / elevation:** `SendInput` does not cross into elevated windows from a standard process.
  UAC/secure desktop/lock screen cannot be automated. JUMP refuses all `flows.*` operations and
  skips app disk cache read/write when elevated or when elevation is unknown; running elevated is
  discouraged.
- **Clipboard:** internal typing restores compatible clipboard formats only if the sequence
  number is unchanged; unsupported formats fall back to Unicode typing rather than overwriting.
  Direct `jump.clipboard.write` replaces the clipboard by design.
- **UIA and windows:** ids from `uia.tree/query/find` belong to a cached snapshot (30 s TTL,
  cleared by batch cleanup); after a UI change or pause, inspect again. Protected fields do not
  expose values to reads, value filters, or `setValue`/`fill` responses, but can still be written.
- **App cache:** the Start Menu/UWP index is cached for 12 h at
  `%LOCALAPPDATA%\JUMP\apps-cache.json` unless running elevated; use `jump apps --refresh` or
  `jump.apps(query, {refresh:true})` to rescan.
- **Pause and stop shortcuts:** click `Pause`, `Continue`, `Emergency stop`, or `Reactivate
  manually` in the activity overlay panel (visible while a batch or explicit `starting` hold is
  active or paused/stopped). The recent-actions log is hidden by default; set
  `JUMP_OVERLAY_SHOW_ACTIONS=1` explicitly to show it.
  Physical `Ctrl+Alt+Pause` triggers the emergency stop; any physical keyboard/mouse activity
  during a batch latches a takeover pause that requires `Continue` and an unchanged foreground
  window.
- **Localized Windows:** shortcut labels and app aliases can differ by Windows display language;
  JUMP includes English/Spanish app aliases and documents localized shortcut caveats in `help`.

## Security and scope

- `.env` is git-ignored and contains no keys in the repository examples. The MCP server does not
  read `.env` or make network calls; only `jump agent` / `models` / `doctor` contact the
  configured provider. The optional HTTP launcher injects its contract environment directly and
  reads the ACL-protected token file; it never prints the token or modifies firewall rules.
- The optional HTTP launcher runs only in the current user's interactive desktop session via a
  per-user Scheduled Task. Its token/config/log ACLs protect against other standard Windows users
  but not against same-user processes or administrators taking ownership; there is no per-client
  identity, hot token revocation, TLS, rate limit, or custom slow-header timeout, and one token
  grants all sessions and the configured profile. Logs may contain sensitive operational data.
  Use a VPN or tunnel and manual restricted firewall rules for remote access; proxies must
  preserve exact `Host`/`Origin` and duplicate headers; do not expose plain HTTP publicly.
- The QuickJS sandbox exposes no general filesystem, network, or process bindings: only `jump.*`,
  `console`, `help`, and bounded saved flows. Desktop operations still act on the real session:
  use a standard user account and a test session/VM, and enable `autonomous` only for trusted
  clients.
- Security controls are enforced from the trusted launcher process environment and implement
  operation policy, saved-flow digest trust, elevation fail-closed rules, clipboard restore,
  protected UIA reads, native resource limits, cache validation, input ownership cleanup,
  cross-process FIFO control with user-takeover pause/emergency stop, and cooperative
  cancellation. They are not a substitute for OS isolation against a malicious same-user
  process.
- `jump agent` sends screenshots and tool results to the configured provider; its `.jump/runs`
  artifacts may contain sensitive desktop data. Review the provider's privacy policy and clean
  up artifacts as needed.
