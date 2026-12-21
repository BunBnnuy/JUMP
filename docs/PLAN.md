# JUMP — Architecture plan (draft v0.1)

> JUMP (*Just Use My Pc*): computer-use MCP server for Windows, written in Rust,
> optimized for latency and focused on **CodeMode**.

## 1. Goal and principles

1. **Minimize model turns.** Each inference turn costs hundreds of ms to several seconds;
   a JUMP action costs micro/milliseconds. The biggest gain comes from a single tool call
   executing a complete script (open app → wait → type → capture → return text + image).
2. **Native Rust against Win32** (`windows` crate). No Electron, no Node, no auxiliary processes
   on the hot path. A single binary, fast startup, zero runtime overhead.
3. **CodeMode:** expose 1–2 MCP tools (`execute`, `help`) instead of 20–30 atomic tools.
   The model writes JavaScript that orchestrates the `jump.*` API inside a QuickJS sandbox.
4. **Measure everything.** Every execution records timings (capture, encode, input, waits, inference, tokens)
   to optimize with data.

## 2. OpenCode API (verified)

- `GET {OPENCODE_BASE_URL}/models` → 200 with 40+ models (metadata: context, modalities, tools, reasoning, cost).
- `POST {OPENCODE_BASE_URL}/chat/completions` requires:
  - `Authorization: Bearer <OPENCODE_API_KEY>`
  - `x-opencode-session: <stable per-conversation id>` (without it, returns 400 `MissingSessionID`)
  - a custom `User-Agent` (e.g. `JUMP/0.1`), not the SDK's generic one.
- Verified with `deepseek-v4.1-flash-fast`:
  - Tool calling (`finish_reason: "tool_calls"`) works.
  - Vision works (image `data:image/png;base64,...` in a `user` message).
  - Images inside a `role: "tool"` message with `content: [{type:"text"}, {type:"image_url"}]` work.
  - Returns `reasoning_content` and `usage.opencode` (cost/allowance); `max_tokens` includes reasoning tokens.
- Credentials in `.env` (git-ignored; see `.env.example`). **Do not commit.**
- Proposed default model for testing: `deepseek-v4.1-flash-fast` (described as being for computer use,
  vision + tools + 1M context). Candidates to compare: `gpt-6-luna`, `grok-4.7`, `claude-haiku-5-5`,
  `qwen3.8-flash`, `gemini-4-argon`, `glm-5.3-flash`.

## 3. Workspace structure

```
JUMP/
├─ Cargo.toml                  # workspace
├─ crates/
│  ├─ jump-core/               # Windows control: capture, input, windows, apps, state
│  ├─ jump-mcp/                # `jump` binary: MCP server + CodeMode runtime (QuickJS)
│  └─ jump-agent/              # test harness against OpenCode's OpenAI-compatible API
├─ docs/PLAN.md
├─ .env                        # ignored
└─ .env.example
```

Subcommands of the `jump` binary:

- `jump mcp` → MCP server over stdio (main transport for MCP clients).
- `jump mcp --http 127.0.0.1:PORT` → Streamable HTTP (later phase).
- `jump agent "<task>"` → runs the harness against OpenCode (configurable model).
- `jump doctor` → checks DPI awareness, capture backend, elevation, monitors, API.
- `jump repl` → development REPL for testing `jump.*` scripts without a model.

## 4. Windows layer (`jump-core`)

| Capability | Primary technique | Fallback / notes |
|---|---|---|
| Screen capture | **DXGI Desktop Duplication** (`IDXGIOutputDuplication`, D3D11): reused staging texture, dirty rects, ~5–15 ms at 1080p | **GDI BitBlt** (`GetDC(NULL)` + `CAPTUREBLT` + `GetDIBits`): simple and works over RDP/VNC/unusual adapters; first MVP backend. WGC (`windows-capture`) to capture a hidden window (phase 4) |
| Cursor in capture | Manual compositing with `GetCursorInfo` + `DrawIconEx` (DXGI does not include the cursor) | Optional `includeCursor:false` |
| Post-processing | `fast_image_resize` (SIMD) → JPEG (pure `jpeg-encoder`; `turbojpeg`/libjpeg-turbo if we install cmake/nasm) | Optional PNG for crisp text; quality ~78 |
| Coordinates / DPI | Manifest + `SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2)`; everything in physical pixels | Multi-monitor via the virtual desktop |
| Mouse | `SendInput` with `MOUSEEVENTF_ABSOLUTE \| VIRTUALDESK` (0..65535); click/drag/scroll with buttons and modifiers; `SetCursorPos` only if needed | `PostMessage` to an hwnd (background) as a future option |
| Keyboard | `SendInput` with scancodes (`KEYEVENTF_SCANCODE` + `EXTENDEDKEY`) for combos/keys; `KEYEVENTF_UNICODE` for text; paste with the clipboard (Ctrl+V) for long text | `keyDown`/`keyUp` to hold a key down |
| Windows | `EnumWindows`, `GetWindowTextW`, `GetClassNameW`, `GetWindowThreadProcessId`, `DwmGetWindowAttribute` (real bounds, cloaked), `IsIconic`, `QueryFullProcessImageNameW` | Resolve UWP processes (`ApplicationFrameHost` → real child window) |
| Focus / launch | `SetForegroundWindow` (with `AttachThreadInput`/restore if minimized), `ShellExecuteExW` for .exe/.lnk/URL/`shell:AppsFolder\<AUMID>` | Return pid + optional new window |
| State | Monitor API (`EnumDisplayMonitors`, `GetDpiForMonitor`), `GetCursorPos`, foreground window, `GetLastInputInfo` (idle), memory (`GlobalMemoryStatusEx`), power, time, elevation/lock flags | `jump.state()` compact by default |
| Available apps | Background, cached index: Start Menu shortcuts (`.lnk` via COM `IShellLinkW`) + `App Paths` registry + `SearchPathW` (PATH) + running windows/processes; UWP via `shell:AppsFolder`/cached list | `jump.apps(query)` instant after the first scan |
| Clipboard | Win32 `OpenClipboard`/`SetClipboardData(CF_UNICODETEXT)` with retries | `arboard` if it simplifies things |
| Waits | `wait(ms)`, `waitForWindow(...)`, `waitForChange({region})` (image/dirty-rect difference, no model turn) | Timeouts with cancellation |

### Critical notes

- **UIPI:** `SendInput` does not cross into higher-integrity windows; for elevated apps JUMP must run elevated.
  The UAC screen / secure desktop / lock screen cannot be automated (OS limitation).
- **Coordinates:** `screenshot()` returns `{width, height, monitor, scale}` and `click(x,y)` uses by default
  the pixel space of the last capture (the server maps it to the screen). If the image stays
  ≤1280 px wide, clients/APIs do not rescale it and coordinates do not drift.
- **DXGI** may fail in RDP/VM sessions; that is why GDI is a permanent fallback and `jump doctor` detects it.
- **Games/anti-cheat:** `SendInput` may be ignored by games using exclusive RawInput/DirectInput;
  it is not an MVP goal (an Interception-style driver only if requested).

## 5. CodeMode (`jump-mcp`)

Exposed MCP tools (all other capabilities live inside `execute`):

- `execute({ code, timeoutMs? })` — runs JS in QuickJS (`rquickjs`) with the global `jump` object
  (implemented with camelCase `timeoutMs`; `timeout_ms` is accepted as an alias).
- `help()` — full API reference (`crates/jump-codemode/src/help.md`). Also available as
  `help()` / `jump.help()` inside a script.

Sandbox guarantees (implemented):

- Only `jump.*` + `console`/`help`/`return`/`await` exist; no filesystem, network, or processes.
- Time limit with QuickJS interruption (default 30 s, `timeoutMs` up to 600 s), 128 MB memory,
  maximum 8 attached screenshots per call, 200 log lines. Scripts within a single MCP call run
  on their own blocking thread; `jump.*` calls are synchronous underneath.
- Errors/timeouts return actionable messages with the user line remapped (`jump_code.js:N`).

Implemented JS API (see `help.md` for full details):

```ts
await jump.screenshot({ monitor?, region?, quality?, maxWidth?, includeCursor?, attach? })
// Mouse: x,y in pixels of a screenshot attached in THIS same call (or {screen:true} = physical pixels).
await jump.click(x, y, { button?, count?, modifiers?, holdMs?, gapMs?, screen? })
await jump.move(x, y, { durationMs?, screen? }); await jump.drag(from, to, opts?); await jump.scroll(x, y, dy, dx?, opts?)
// Keyboard
await jump.type("text", { method?: "auto" | "unicode" | "paste", delayMs?, restoreClipboard? })
//   auto/paste = clipboard + Ctrl+V (fast and exact; normalizes \n to CRLF). unicode = 12 ms/char by default.
await jump.press("ctrl+shift+t"); await jump.keyDown("shift"); await jump.keyUp("shift")
// Windows / apps
await jump.windows() | jump.windows("text") | jump.windows({ app?, title?, any?, id? })
await jump.focus(id | "text" | { app?, title?, any?, id? }); await jump.launch("notepad", { args?, cwd? })
await jump.waitForWindow(sel, { timeoutMs?, pollMs? })
await jump.observe(async () => { ...action... }, { timeoutMs?, region?, threshold? })  // mark + action + wait for change
const m = await jump.mark(); await jump.waitForChange({ since: m.id, ... }); await jump.waitForChange({ timeoutMs? })
// State / utilities
await jump.state(); await jump.monitors(); await jump.apps(query | { query?, refresh? })
await jump.clipboard.read() /* string */; await jump.clipboard.write("..."); await jump.wait(ms)
```

MCP result of `execute` (implemented):

- `content`: `[ {type:"text", text: <returned value + logs>}, {type:"image", data:<base64>, mimeType:"image/jpeg"}, ... ]`
- Each `jump.screenshot()` attaches its image in order; `attach:false` allows internal captures without spending tokens
  (and without updating the coordinate space).
- `structuredContent`: `{ok, result, error, logs, images, timings:{totalMs, screenshots, screenshotsMs, hostCalls}}`.
- `isError: true` on errors/timeouts; the text includes a user-line trace and logs.
- Old images: the harness keeps only the latest ones (`keep_images`, default 2) and replaces them with a note.

Example of a single MCP call:

```js
await jump.focus("JUMP Test Pad");
await jump.screenshot();               // sets the coordinate space for image-based clicks
await jump.click(430, 205);
await jump.type("Hello from JUMP");    // pastes via clipboard (auto)
await jump.wait(200);
await jump.screenshot();               // second attached image: verification
return "Window focused and text typed";
```

### Localization findings (Spanish Windows)

- Notepad/WordPad/Office and classic Win32 apps use shortcuts derived from the translated menu:
  Notepad («Bloc de notas») has `Ctrl+A` = Abrir (Open), `Ctrl+E` = Seleccionar todo (Select all), `Ctrl+G` = Guardar (Save), `Ctrl+B` = Buscar (Find).
  Browsers/Electron/VS Code keep the standard shortcuts. The agent prompt and `help` warn about this.
- In Notepad (WinUI/TSF), sending `KEYEVENTF_UNICODE` in a burst drops characters; the `auto` method pastes via
  the clipboard (verified exact in Notepad and WinForms) and `unicode` uses 12 ms/character by default.
- `waitForChange` uses a 128x72 grid with per-cell averaging and `pixelDelta=16`: it detects scrolling/text;
  the default threshold `0.0004` (~4 cells) ignores caret blinking. `mark` + `since` detects immediate or
  delayed changes from an action; `observe(action, opts)` wraps it.
- The first `jump.apps()` call takes ~1–1.5 s (COM scan of .lnk + PowerShell `Get-StartApps`);
  afterward it is cached in memory.

## 6. Agent harness (`jump-agent`)

- HTTP client (`reqwest`) against `POST {OPENCODE_BASE_URL}/chat/completions` with a stable
  `x-opencode-session` and `User-Agent: JUMP/<version>`.
- The system prompt explains CodeMode, coordinate conventions, and best practices
  (group actions, wait for changes, return short text).
- Loop: user message → `tool_calls` → runs `execute` in the same core (in-process, without going
  through stdio; optionally `--via-mcp` to test the real transport) → replies `role:"tool"` with
  `[text, image_url(data URL)]` → repeats until `finish_reason: "stop"` or the step limit.
- Context management: replace old screenshots with text; keep only the last N images.
- Per-task metrics: steps, inference latency vs. JUMP execution time, tokens, cost
  (`usage.opencode`), attached screenshots; JSON output in `.jump/runs/`.
- Suite of benign, repeatable tasks: open Notepad and type; Calculator («Calculadora»); Paint; navigate to a
  local page and report a visible piece of data; Explorer; Settings. Compare models and adjust the API based on results.

## 7. Phases

1. **Phase 0 — Foundation (done):** git init, `.gitignore`, `.env`/`.env.example`, OpenCode API verified.
2. **Phase 1 — Working MVP (DONE):** DPI awareness, GDI + JPEG capture, `SendInput` mouse/keyboard
   (click/double/drag/scroll/press/type paste/unicode), `state/windows/monitors/focus/launch/wait`,
   app index (lnk/UWP/running + EN/ES aliases), clipboard, `waitForChange`/`mark`/`observe`,
   QuickJS sandbox with `execute`/`help`, stdio MCP server verified with a JSON-RPC client, `jump doctor`,
   `jump repl`, `jump agent` (OpenCode harness with inline images and history pruning), and unit tests.
   Validated end-to-end: "JUMP Test Pad" task with `deepseek-v4.1-flash-fast` in 4 turns / 3 tool calls /
   5.3 s LLM / 1.7 s tool / ~$0.0033; additionally stdio MCP returned text + JPEG image and handled
   a JS error and a 400 ms timeout in 0.40 s. (Debug GDI capture ~30–50 ms per frame 1600x900→1280x720.)
   **Indicator overlay** (`jump-core::overlay`): blue border on all monitors, label
   «<Source> is controlling your PC» (name from the MCP `clientInfo`; verified live with OpenCode:
   «OpenCode está controlando tu PC»), panel with the last 3 actions, and cyan cursor with ripples for
   clicks/drags. Excluded from captures with `WDA_EXCLUDEFROMCAPTURE` (verified). Controlled with
   `JUMP_OVERLAY=0`, `JUMP_SOURCE_APP`, `JUMP_OVERLAY_GRACE_MS` (default 5000), and, for visual debugging
   only, `JUMP_OVERLAY_SHOW_IN_CAPTURE=1`. With window/region captures (`screenshot({window, region})`)
   the blue outline and label are drawn **only around that region of interest** (the actions panel
   moves down if the region would cover it); returning to a full capture restores all monitors.
   **Efficiency**: `screenshot({window})` (and `region` relative to the window), `jump.uia.tree({window})` to
   discover fields/buttons (role, name, value, rect) without an image, and `jump.uia.setValue/click/invoke(id)`;
   the agent prompt and `help.md` promote complete flows in a single `execute`. Verified with Test Pad
   (UIA tree, setValue via keyboard, click, window/region capture, and focused overlay).
3. **Phase 2 — Speed and efficiency (MOSTLY DONE):**
   - **DXGI Desktop Duplication** (`capture.rs`): D3D11 device + `IDXGIOutputDuplication` per monitor,
     reused staging texture, last-frame cache per monitor (if `AcquireNextFrame(0)` brings no
     new frame, the cached one is reused), region cropping, and manual cursor compositing
     (`GetCursorInfo`/`ICONINFO` + alpha blend or AND/XOR mask). Automatic fallback to GDI BitBlt if the
     adapter/session does not support it; `JUMP_CAPTURE=auto|dxgi|gdi`; capture reports `backend`.
     Measured on this machine (release, 1600x900→1280x720): capture ~2–6 ms (1st ~50 ms for init), resize ~4–7 ms,
     JPEG ~6–7 ms, total ~15–20 ms (native 1080p ~30 ms). DXGI dirty rects are not yet used to crop
     changed areas (pending).
   - **Condition waits**: `waitForElement`, `waitForValue` (string/RegExp, 60 ms polling),
     `waitForWindowClosed`, `waitForFocus`, `launch(app, {waitForWindow})`, and `actAndVerify(action, {expect,
     retries?})` with verification by visual change / element / value / window / closure / focus.
   - **Compact, cached UIA**: dedupe of mirror controls (role+rect), no title chrome or internal
     names, filters `role/name/value/equals/contains/enabled/focused/interactiveOnly/includeText/maxElements`,
     `uia.query/find/clickText/fill`, cached snapshot (TTL 30 s) for actions by id without re-enumerating.
   - **App index**: disk cache (`%LOCALAPPDATA%\JUMP\apps-cache.json`, TTL 12 h) + prewarming
     on a background thread when MCP/agent/REPL starts.
   - **Saved flows**: `jump.flows.save/list/run/read/remove` in `.jump/flows/*.js` (or `JUMP_FLOWS_DIR`).
   - **Benchmark and agent**: `jump bench [--runs N] [--json]` (capture, UIA, windows, apps, waits, flows,
     sandbox overhead) and `--reasoning`/`JUMP_AGENT_REASONING` in `jump agent`.
4. **Phase 3 — Test agent (foundations done):** `jump-agent` harness operational; still missing the repeatable
   task suite and the model comparison (`glm-5.3-flash`, `minimax-m3.1-flash`, `claude-haiku-5-5`,
   `kimi-k3.1-pro-fast`, etc.) with aggregated data.
5. **Phase 4 — Coverage:** native UWP app enumeration (no PowerShell), WGC for specific windows,
   `--dry-run`, HTTP transport, optional OCR for `waitForText`, DXGI dirty rects for changed regions.
   Minor improvements: explicit `close_window`/`minimize`/`maximize`, finer-grained drag.

## 8. Risks and open decisions

- API key exposed in chat: it is only in the ignored `.env`; **rotate it when testing is done**.
- `.env` takes priority over inherited environment variables in the harness (discovered because the session
  environment carried another `OPENCODE_API_KEY` whose Go quota was exhausted and returned 402).
- Elevation: by default JUMP runs with normal privileges; for admin apps, run it elevated.
- `jump-agent` and the MCP server share the same `execute` contract, so model tests
  validate exactly what MCP clients will see.
- No `cmake` on this machine: if we want native libjpeg-turbo, it must be installed (or use pure `jpeg-encoder`).
