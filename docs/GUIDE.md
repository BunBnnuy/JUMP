# JUMP — Just Use My Pc

A **computer-use MCP server for Windows**, written in Rust, focused on speed and **CodeMode**:
instead of dozens of atomic tools, JUMP exposes only two (`execute` and `help`). The model writes
JavaScript that orchestrates the global `jump.*` API inside a QuickJS sandbox: in a single call it can
launch an app, wait for its window, type, click, verify with a screenshot, and return text +
images. Fewer inference turns, fewer schema tokens, and local actions in milliseconds.

## Status (Phase 1 — Working MVP)

- **Capture**: DXGI Desktop Duplication (per-monitor frame cache when nothing changes, manual cursor
  compositing) with automatic fallback to GDI `BitBlt`; JPEG (`jpeg-encoder` SIMD), SIMD resizing
  (`fast_image_resize`), multi-monitor, regions, 1280 px maximum width by default (JPEG q78).
  `JUMP_CAPTURE=auto|dxgi|gdi` forces the backend (every capture reports `backend`).
- **Mouse**: `SendInput` (left/right/middle/x1/x2 click, double/triple click, modifiers, move with duration,
  drag with steps, vertical/horizontal wheel).
- **Keyboard**: combos (`ctrl+shift+t`, `win+r`, `alt+f4`, `ctrl+plus`…), `keyDown/keyUp`, `type` via
  clipboard (by default) or Unicode character by character. Layout-independent for text.
- **Windows and apps**: visible enumeration in Z-order, restore and focus, launching by alias/exe/.lnk/URL/UWP
  (`launch(app, {waitForWindow})` launches and waits in a single operation), `waitForWindow`, `waitForWindowClosed`,
  `waitForFocus`, `waitForChange`/`mark`/`observe`, Start Menu app index (.lnk via COM) + UWP/MSIX
  (`Get-StartApps`) + running apps, with EN/ES aliases (`notepad` → «Bloc de notas»). The index is cached on
  disk (`%LOCALAPPDATA%\JUMP\apps-cache.json`, TTL 12 h) and prewarmed in the background when the MCP starts.
- **UI Automation**: `jump.uia.tree/query/find` (text, no image) with a **deduplicated, chrome-free tree**
  (WinForms mirror controls, Minimize/Maximize/Close buttons, System menu), filters `role`, `name`, `value`,
  `equals`, `contains`, `enabled`, `focused`, `interactiveOnly`, `includeText`, `maxElements`; last-snapshot
  cache so `click`/`setValue`/`invoke` by id do not re-enumerate the tree; helpers `uia.fill(label, value)`
  (label → nearest field), `uia.clickText(text)`, and `uia.find(...)`.
- **Condition waits**: `waitForElement`, `waitForValue` (exact string, substring, or RegExp; 60 ms polling),
  `waitForWindow`, `waitForWindowClosed`, `waitForFocus`, and `actAndVerify(action, {expect, retries?})`
  to run an action and verify its effect (visual change, element, value, window, closure, focus).
- **Saved flows**: `jump.flows.save/list/run/read/remove` store parameterized JS recipes in
  `.jump/flows/<name>.js` (or `JUMP_FLOWS_DIR`) and run them in the same sandbox.
- **State**: monitors/DPI, cursor, active window, idle, memory, elevation, clipboard, `wait`.
- **CodeMode**: isolated QuickJS (no fs/network/processes), timeout with interruption, memory limit,
  max. 8 attached screenshots per call, captured `console.*`, errors with location, `help()` inside the script.
- **Efficiency (fewer turns and tokens)**: a single `execute` chains the whole flow (open → wait →
  inspect → fill → submit → verify); captures only the window or region of interest
  (`screenshot({window, region})`); compact UIA with filters and helpers; condition waits; reusable flows.
- **MCP**: stdio server with `rmcp` (2 tools: `execute`, `help`), inline images in the result.
- **Test harness**: `jump agent "<task>"` against OpenCode's OpenAI-compatible API, with images
  inside `role:"tool"` messages, pruning of old screenshots, `--reasoning <level>` (or `JUMP_AGENT_REASONING`),
  metrics, and a JSON log per run. `jump bench` measures capture, UIA, windows, app index, waits, and flows.

- **On-screen visual indicator (overlay)**: a native layered, click-through, topmost window that shows
  a blue border around **all monitors** (or **only the captured window/region** when taking
  a capture of a region of interest), the label «<Source app> is controlling your PC»
  (the name comes from the MCP client's `clientInfo`: OpenCode, Claude, Codex…), a panel with the **last 3
  actions** on the primary monitor, and a **cyan cursor with ripples** when sending clicks/drags. It appears while
  an `execute` is running and for a few seconds afterward; it is excluded from captures (`WDA_EXCLUDEFROMCAPTURE`),
  so screenshots seen by the model do not include it. Disable it with `JUMP_OVERLAY=0` (see below).

Pending (Phases 3+): WGC for specific windows (today: DXGI for monitors/windows within a monitor + GDI
for the rest), using dirty rects to crop only changed areas, optional OCR for `waitForText`,
native UWP app enumeration (today PowerShell only when the index must be rescanned), formal model suite/benchmark.

## Requirements

- Windows 10/11 x64, interactive session (does not work as a session 0 service).
- Stable Rust with the MSVC toolchain (tested with 1.99) + Visual Studio Build Tools (C++).
- PowerShell 5.1 only to enumerate UWP/MSIX apps the first time (if it fails, that part is skipped).

## Build

```powershell
cargo build --release -p jump-mcp
# binary: target\release\jump.exe
cargo test --workspace
```

## Optional test-agent configuration (`.env`)

Only for auxiliary commands that use an AI provider. The MCP server does not need a key. Copy `.env.example` to `.env` (already in `.gitignore`) and add your key:

```dotenv
OPENCODE_BASE_URL=https://opencode.ai/inference/go/openai/v1
OPENCODE_API_KEY=...
JUMP_AGENT_MODEL=deepseek-v4.1-flash-fast
```

The harness (`jump agent`, `jump models`, `jump doctor`) gives `.env` values priority over inherited
environment variables, so it does not accidentally use another `OPENCODE_API_KEY` from the system. The MCP server **does not
need** `.env` or network access: only `jump agent`/`models`/`doctor` call OpenCode.

### Indicator overlay (environment variables)

| Variable | Default | Purpose |
|---|---|---|
| `JUMP_OVERLAY` | `1` | `0`/`false`/`off` disables the indicator overlay completely. |
| `JUMP_SOURCE_APP` | (auto) | Forces the source app name; otherwise, MCP uses the client's `clientInfo` (e.g. `OpenCode`) and the CLI uses `JUMP CLI` / `JUMP Agent`. |
| `JUMP_OVERLAY_GRACE_MS` | `5000` | How long the overlay stays visible after the last action finishes (it is always visible while a script is running). |
| `JUMP_OVERLAY_SHOW_IN_CAPTURE` | `0` | Debug only: `1` makes the overlay appear in captures (to inspect its design). |
| `JUMP_CAPTURE` | `auto` | Capture backend: `auto` (DXGI with GDI fallback), `dxgi` (fails if unsupported), or `gdi`. |
| `JUMP_FLOWS_DIR` | `.jump/flows` | Saved flows folder (`jump.flows.*`). |
| `JUMP_AGENT_REASONING` | (empty) | Optional reasoning effort for `jump agent` (`low`, `medium`, `high`…); `--reasoning` overrides it. |

The label, the last-3-actions panel, and the cyan cursor are drawn with `tiny-skia` + `ab_glyph` in a
layered Win32 window (`UpdateLayeredWindow`) that covers the virtual desktop. The overlay thread is created only
on first use and stays hidden when there is no activity.

## Using JUMP as an MCP server

The MCP client must launch `jump.exe mcp` over stdio. Examples:

**OpenCode** (`opencode.json`):

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "jump": {
      "type": "local",
      "command": ["C:\\dev\\JUMP\\target\\release\\jump.exe", "mcp"],
      "enabled": true
    }
  }
}
```

**Claude Desktop** (`claude_desktop_config.json`):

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

**Codex** (`~/.codex/config.toml`):

```toml
[mcp_servers.jump]
command = 'C:\dev\JUMP\target\release\jump.exe'
args = ["mcp"]
```

Exposed tools:

- `execute({ code, timeoutMs? })` → `content: [text, JPEG images…]` + `structuredContent`
  `{ok, result, error, logs, images, timings}`; `isError: true` on failures.
- `help()` → full reference for the `jump.*` API.

API reference: [`crates/jump-codemode/src/help.md`](../crates/jump-codemode/src/help.md) (also accessible
with `jump.help()` inside a script or with the `help` tool).

## Commands

```powershell
jump doctor                      # diagnostics: DPI, monitors, capture, windows, apps, OpenCode API
jump repl                        # runs CodeMode JS directly (stdin or interactive); saves images in .jump\repl
jump apps [query] [--refresh]    # searches the app index
jump models                      # lists models from the OpenCode endpoint
jump bench [--runs N] [--json]   # generic benchmark: capture, UIA, windows, apps, waits, flows
jump agent "<task>" [--model M] [--max-steps N] [--max-tokens T] [--keep-images K] [--timeout-ms MS] [--reasoning low]
```

Harness example (actual result on this machine, debug build):

```text
> jump agent "Focus the window 'JUMP Test Pad', type 'Hola JUMP 2026', take a screenshot, and confirm."
step 1 | LLM 1807ms | execute 421ms | ok | 1 img | ...
step 2 | LLM 971ms  | execute 1ms   | ERROR | ... (click without a screenshot in the same call)
step 3 | LLM 1744ms | execute 1291ms | ok | 2 img | ...
step 4 | LLM 801ms  | final | ok
steps=4 toolCalls=3 llm=5324ms tool=1713ms tokens=9855→620 cost=$0.00325 ok=true
```

Each run saves `run.json` and the screenshots in `.jump/runs/run-*/` (ignored by git).

## `jump.*` API (summary)

```js
await jump.screenshot({ window, monitor, region, quality, maxWidth, includeCursor, attach }) // attaches image
//   window: id | "text" | /regex/ | {app,title,any} → captures only that window; region relative to it
//   -> {width, height, screen, window, backend:"dxgi"|"gdi", captureMs, encodeMs, totalMs, ...}
await jump.uia.tree({ window, role, name, value, equals, contains, interactiveOnly, includeText, maxElements })
await jump.uia.query(opts); await jump.uia.find(target)          // structured query / first match
await jump.uia.setValue(id, "text"); await jump.uia.click(id); await jump.uia.invoke(id)
await jump.uia.fill("Label", "text", { window }); await jump.uia.clickText("Aceptar", { role: "button" })
await jump.waitForElement({ window, role, name, value, enabled, timeoutMs, pollMs }) // -> {found, window, elapsedMs}
await jump.waitForValue({ window, role, name, equals | contains | value, timeoutMs })  // value: string | RegExp
await jump.waitForWindowClosed(sel); await jump.waitForFocus(sel)
await jump.actAndVerify(async () => { ...action... }, { expect: "change"|"element"|"value"|"window"|"windowClosed"|"focus", retries: 0 })
await jump.launch("notepad", { args, cwd, waitForWindow, timeoutMs }); await jump.waitForWindow(sel, { timeoutMs })
await jump.observe(async () => { await jump.click(640, 360); }, { timeoutMs: 3000 }) // mark + action + wait for change
const m = await jump.mark(); await jump.waitForChange({ since: m.id }); await jump.waitForChange({ timeoutMs })
await jump.flows.list(); await jump.flows.save(name, code, { description }); await jump.flows.run(name, args)
await jump.click(x, y, { button, count, modifiers, screen })   // coords: space of THIS call's screenshot
await jump.move(x, y, opts); await jump.drag(from, to, opts); await jump.scroll(x, y, dy, dx, opts)
await jump.press("ctrl+shift+t"); await jump.type("text"); await jump.keyDown("shift"); await jump.keyUp("shift")
await jump.windows("text" | {app,title,any,id}); await jump.focus(id | "text" | {app,title,any})
await jump.state(); await jump.monitors(); await jump.apps("calc"); await jump.clipboard.read()/write(t)
help(); await jump.help()
```

Details, options, and examples in [`help.md`](../crates/jump-codemode/src/help.md).

## Windows lessons (key to making it work reliably)

- **Spanish-localized shortcuts**: on Spanish Windows, classic apps (Notepad — «Bloc de notas» —, WordPad,
  Office, some Win32 apps) derive shortcuts from the menu labels: in Notepad («Bloc de notas»), `Ctrl+A` = **Abrir**
  (Open), `Ctrl+E` = Seleccionar todo (Select all), `Ctrl+G` = Guardar (Save), `Ctrl+B` = Buscar (Find). Chrome/Edge, VS Code, and most
  Electron apps keep the standard shortcuts (Ctrl+A select all, Ctrl+L address bar, Ctrl+F find).
  JUMP documents this in `help` and in the agent prompt.
- **Typing**: `jump.type` uses the clipboard + Ctrl+V by default (fast and exact; normalizes line breaks
  to CRLF). Sending Unicode in a burst to WinUI/Notepad drops characters; `{method:"unicode"}` delays 12 ms per
  character by default. If a field rejects paste, use `{method:"unicode"}`.
- **Coordinates**: every `execute` starts with no capture space. Call `jump.screenshot()` in the same call
  before clicking by image coordinates (the server maps image→screen), or pass `{screen:true}` to
  use physical pixels.
- **UIPI / elevation**: `SendInput` does not cross into elevated windows; to control apps as administrator,
  run `jump` elevated. UAC/secure desktop/lock screen cannot be automated.
- **Notepad («Bloc de notas») restores tabs** from previous sessions: if previous content appears, open a new tab
  (the «+» button or Ctrl+N) before typing.
- **Current performance (release, DXGI, 1600x900→1280x720)**: capture ~2–6 ms when there is a new frame
  (instant cache if nothing changed; first capture ~50 ms to initialize D3D11/Duplication), resize ~4–7 ms,
  JPEG ~6–7 ms, total ~15–20 ms per capture; native 1080p ~30 ms. `jump doctor` and `jump bench` report the backend
  and actual timings on this machine. If DXGI is unavailable (some VMs/RDP), it falls back to GDI BitBlt automatically.
- **Clipboard**: `jump.type` (auto/paste) overwrites the clipboard unless `restoreClipboard:true`.
- **UIA and windows**: ids from `uia.tree/query/find` are stored in a cached snapshot (30 s) and invalidated when
  another tree is requested; after a UI change you must inspect again. `uia.fill` associates `text` labels with the
  nearest editable field (same row to the right, aligned below, or to the left) and fails with a clear message
  if it cannot find one. The tree omits mirror controls (same role+rect), title chrome, and internal names
  `System.Windows.Automation.*`.

## Security and scope

- `.env` is git-ignored (verified); there are no keys in the code or documentation. Rotate any
  key that has been shared in a chat.
- The JS sandbox exposes no filesystem, network, or processes: only `jump.*`, `console`, and `help`. Saved flows
  (`jump.flows.*`) are local JS files in `.jump/flows/` that the sandbox can read/run/save (validated
  names, no paths); an agent with real mouse/keyboard control can perform real actions: use it in a
  test session/VM.
- `jump agent` sends screenshots to the configured endpoint (OpenCode); review the provider's
  privacy policy.
- This phase is intended for a local desktop in an interactive session; HTTP transport and
  `--dry-run` mode are left for later phases.
