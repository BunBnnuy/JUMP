# JUMP CodeMode API (`jump.*`)

JUMP - Just Use My Pc exposes four MCP tools over stdio or Streamable HTTP: the two CodeMode
tools `execute({ code, timeoutMs? })` and `help()`, plus the optional lifecycle tools `starting()`
and `done()`.
`execute` runs JavaScript in a sandbox (QuickJS) with a single global: `jump`. Top-level `await` works.
Return a string (or any JSON-serializable value) as the final result. `console.log(...)` output is captured
and appended to the result. No general filesystem/network/process access exists inside the script; only the
`jump.*` host API and bounded saved flows are exposed.
Calling `help()` inside the script (or `await jump.help()`) returns this reference with the live execution
grants; the MCP `help` tool returns it with the active server policy and request limits. `jump.help()` displays
policy/control state for diagnostics; enforcement still happens before every host operation.

Limits per `execute` call: script up to 64 KiB of UTF-8 (`MAX_SCRIPT_BYTES`, checked before queueing or
dispatch), timeout 30 s by default and valid `timeoutMs` values from 100 to 600000 ms, max 8 attached
screenshots (4 MiB raw JPEG per image and 8 MiB raw JPEG total per batch), 128 MiB QuickJS heap and 1 MiB stack.
Console logs are capped at 200 entries / 2,000 chars each / 16,000 total; result text at 16,000 chars, final
`text` at 32,000 chars, and errors at 8,000 chars. The MCP server accepts at most 8 in-flight `execute`
requests and rejects excess requests as busy rather than queueing them. Unknown request fields are rejected.
Calls to `jump.*` are serialized and synchronous under the hood.

## Explicit start/finish lifecycle (`starting` / `done`)

Use the MCP lifecycle tools when a task spans multiple `execute` calls or model turns:

- `starting()` -> `OK: JUMP starting acknowledged; ...` with structured `{ok:true, active:true, overlayEnabled}`.
  Call it before the first desktop operation. It holds JUMP's on-screen indicator and the native
  Pause/Continue/Emergency stop/Reactivate controls visible between calls, including while the model is
  thinking, until `done` is called. It is idempotent per session and does not acquire desktop control or
  block `execute` batches.
- `done()` -> `OK: JUMP done acknowledged; ...` with structured `{ok:true, active:false}`. Call it when the
  task finishes, fails, or is aborted, before returning control to the user. It releases the hold immediately
  when no execute batch is active (an active batch still keeps the overlay until it finishes) and is safe and
  idempotent even if `starting` was never called or emergency stop already cleared the hold.

The commands are optional and preserve compatibility: `execute` and `help` remain unchanged, older clients can
ignore `starting`/`done`, and an `execute` batch without an explicit hold still shows the overlay for the batch
plus the grace period (`JUMP_OVERLAY_GRACE_MS`, default 5000 ms). The hold is display/lifecycle state only; it
never grants permissions and never bypasses policy checks. Emergency stop (overlay button or physical
`Ctrl+Alt+Pause`) clears all explicit holds; `starting` fails with a tool error while automation is suspended by
emergency stop / a cancelled batch, and after manual `Reactivate manually` you must call `starting` again.
Session-bound MCP servers release a leftover hold when the session/service ends; stateless HTTP requests share
one process-wide hold released by `done`, emergency stop, or process exit. A session-bound client that keeps the
session open and never calls `done` leaves the hold active until session end or emergency stop. The hold does not
survive closing the server process.

## Permissions (trusted launcher only)

Permissions come only from the trusted launcher process environment; MCP `clientInfo`, `_meta`, request
metadata, tool arguments, window titles, and screen content never select, elevate, or weaken a profile and
cannot hide the native safety controls. The MCP server does not need `.env` or an API key, and `.env` is not
read for policy.

- `JUMP_PROFILE` (trimmed, case-insensitive; missing/empty defaults to `observe`):
  - `observe`: inspection/read-only operations only: `help`, `log`, `screenshot`, `windows`, `state`,
    `monitors`, `apps`, `wait`, `waitForWindow`, `mark`, `waitForChange`, `uia.tree`, `uia.query`,
    `uia.fill`, `flows.list`, `flows.read`.
  - `supervised`: all `observe` operations plus ordinary interaction: `click`, `move`, `drag`, `scroll`,
    `press`, `keyDown`, `keyUp`, `type`, `focus`, `uia.click`, `uia.invoke`, `uia.setValue`. High-impact
    operations (`launch`, `clipboard.read`, `clipboard.write`, `flows.save`, `flows.remove`) require an
    explicit trusted-launcher grant via `JUMP_ALLOWED_OPS`.
  - `autonomous`: all 33 classified operations, including the high-impact operations.
- `JUMP_ALLOWED_OPS`: optional comma/whitespace-separated list of exact operation names. In `observe` it can
  only narrow the observe set and can never grant actions. In `supervised` a non-empty list becomes both the
  restriction and the grant channel: **only listed operations are allowed**, so include every observe and
  interactive operation you want along with any high-impact grants. In `autonomous` only listed operations
  are allowed. Empty/whitespace-only means no allowlist.
- Every host operation (including `help`, `log`, and nested calls inside saved flows) is checked before native
  dispatch. `uia.fill` resolves a label via a separate read step and then calls `uia.setValue`; both operations
  must be permitted (so the helper is denied in `observe`).
- An invalid profile, non-Unicode policy variable, or unknown `JUMP_ALLOWED_OPS` entry makes configuration
  invalid and **every** operation fails closed until fixed.
- Every `flows.*` operation is denied while JUMP runs elevated or its elevation cannot be verified. Saved-flow
  reads also enforce integrity checks (see Saved flows below).

Trusted launcher example for an MCP client: omit `env` (or set `JUMP_PROFILE` to `observe`) for the default
read-only profile; set `autonomous` explicitly only for a trusted client in a test session/VM; use
`supervised` (and include all wanted operations in `JUMP_ALLOWED_OPS`) for ordinary interaction with limited
high-impact grants.

```json
{
  "mcpServers": {
    "jump": {
      "command": "C:\\dev\\JUMP\\target\\release\\jump.exe",
      "args": ["mcp"],
      "env": { "JUMP_PROFILE": "autonomous" }
    }
  }
}
```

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

Security is layered, not complete: QuickJS isolates the script runtime, but JUMP acts on a real desktop
session, and these controls are not a substitute for OS isolation against a malicious same-user process or an
untrusted MCP client. Permission and cancellation enforcement is cooperative and has the limitations listed
below.

## Coordinates

`click`, `move`, `drag`, and `scroll` take **x, y in the pixel space of a screenshot attached earlier in the
SAME `execute` call**. The server maps them to the real screen automatically (e.g. a 1280x720 screenshot of a
1600x900 monitor: `click(640, 360)` hits physical pixel 800, 450). Coordinates are relative to the image you saw.
**Every `execute` call starts with no click space**: take `await jump.screenshot()` in that call before clicking by
image coordinates (calling it in a previous call is not enough). Alternatively pass `screen: true` to use physical
screen pixels (anchor from `state()` / `windows()` rects).

## Screenshots

```js
await jump.screenshot({
  window,         // id | "text" | /regex/ | {id, app, title, any}: captures ONLY that window.
                  //   With `window`, `region` is RELATIVE to the window's top-left and clipped to the window.
  monitor,        // index from jump.monitors(), "primary" (default), or "all" (virtual desktop)
  region,         // {x, y, width, height}: relative to `window` if given, else PHYSICAL screen pixels
  quality,        // JPEG 1..100, default 78
  maxWidth,       // default 1280 (0 = native resolution). Image never upscales.
  includeCursor,  // true by default
  attach          // true by default: attaches the image to the tool result and updates the click space.
                  // false = internal capture only (no image, no click-space change)
})
// -> { width, height, screen:{x,y,width,height}, monitor, window, backend:"dxgi"|"gdi", mime:"image/jpeg",
//      jpegBytes, captureMs, resizeMs, encodeMs, totalMs }
```
Capture backend: DXGI Desktop Duplication is used automatically when available (with cached frames when nothing
changed, manual cursor compositing and GDI BitBlt fallback); force it with `JUMP_CAPTURE=gdi|dxgi` (default `auto`).
Capture and JPEG validation bounds: positive dimensions, max dimension 16,384 px, max 33,554,432 pixels, raw
frame buffer up to 192 MiB matching its dimensions, JPEG output up to 32 MiB, and a 256 MiB temporary-memory
budget.

Each `screenshot()` call attaches one image to the final result, in call order. Attach only what you need
to see; use `attach:false` when you just need dimensions/region or a timing check. JUMP never takes automatic
screenshots. Attached images are held in memory only for the current execution batch; the MCP server returns
them in the tool result and CodeMode does not write captured images to disk. The calling client/provider decides
whether to forward or retain them. A pause or user takeover clears attached images, the click-coordinate space,
screen marks, and UIA selection; re-capture after `Continue` before clicking by image coordinates.

Prefer **`screenshot({ window })`** (or `{ window, region }` for a sub-area): it captures only the window/area,
encodes fewer pixels (faster) and costs far fewer vision tokens than a full-screen shot. Image coordinates for
`jump.click` map to that captured rectangle automatically.

On screen, the indicator overlay's blue outline and label highlight **only the captured window/region** while
you are taking region/window captures; a full monitor/desktop capture returns the outline to all monitors.
The overlay itself is excluded from every screenshot.

## UI Automation: locate fields and buttons without screenshots

For accessible apps (Win32, WinForms, WPF, UWP, most Electron/Chromium windows) `jump.uia.*` reads the control
tree as text (no image tokens). Use it to "see" inputs/buttons and act on them by id instead of a vision turn.

```js
const t = await jump.uia.tree({ window: /Sign in/i, maxElements: 80, includeText: true })
// window defaults to the foreground window; `window` accepts id | "text" | /regex/ | {id,app,title,any}
// -> { window:{id,title,app}, count, elements:[
//        { id, role, name, value?, rect:{x,y,width,height}, enabled, focused } ] }
// role: edit, button, combobox, checkbox, radio, tabitem, listitem, menuitem, dataitem, text, ...
// rect is in PHYSICAL screen pixels; ids are 1-based for the LAST tree/query/find call in this execute.
```
**Compact trees:** duplicate mirror controls (same role + rect, common in WinForms), title-bar chrome
(Minimize/Maximize/Close) and internal `System.Windows.Automation.*` names are filtered out automatically.
Filter server-side to cut tokens and time:
```js
const t = await jump.uia.tree({ interactiveOnly: true })             // no text labels, only actionable controls
const b = await jump.uia.tree({ role: "button", name: "Save" })   // role: string | string[]; name: substring
const c = await jump.uia.tree({ includeText: false, maxElements: 40 })
// `name` and `value` also accept RegExp in the sandbox (e.g. name: /save|cancel/i)
const r = await jump.uia.query({ role: ["edit", "combobox"], enabled: true })  // -> {window, elements, count, total, elapsedMs}
const f = await jump.uia.find({ window, role: "button", name: "Aceptar" })     // -> {found: element|null, window, count, elapsedMs}
```
Filters (all AND, optional): `role`, `name` (substring CI), `value` (substring on control value), `equals`
(exact value), `contains` (substring value), `enabled`, `focused`, `interactiveOnly`, `includeText`
(default true), `maxElements` (default 80).

**Acting on elements:**
```js
await jump.uia.setValue(id, "text")                     // default: click center + Ctrl+A + Backspace + paste
await jump.uia.setValue(id, "x", { pattern: true })     // opt-in: try ValuePattern (fast, but some controls lie)
await jump.uia.click(id)                                // mouse click at the element center (cyan cursor overlay)
await jump.uia.invoke(id, { pattern: true })            // opt-in: try InvokePattern (may double-fire in some WinForms)
await jump.uia.fill("Username", "USER")                  // label -> nearest editable field on the same row/below/left
await jump.uia.fill("Password", "secret", { window })  // optional window; {pattern:true} opt-in ValuePattern
await jump.uia.clickText("Sign in")              // first interactive element whose name contains the text
await jump.uia.clickText(/save|cancel/i, { window, role: "button", exact: false, index: 0 })
```
- Default `click`/`setValue` use real mouse/keyboard (reliable, visible in the overlay, logged as "UIA click…").
- **Protected values and bounds:** UIA reads suppress current values for password-like fields using
  `CurrentIsPassword` and conservative sensitive-field-name heuristics. Suppressed values are omitted from
  `tree`/`query`/`find`/`fill` results, the snapshot cache, and value-based filter matching (`value`/`equals`/
  `contains`). Writes are still attempted, but `uia.setValue` (both ValuePattern and keyboard fallback) and
  `uia.fill` return an empty `value` for protected fields. Field names/labels are not redacted. Walking is
  bounded to 2,000 inspected nodes, 420 raw candidates, 300 returned elements, and 4,096 characters per raw value.
- `uia.tree`/`uia.query`/`uia.find` ids belong to the last inspected window and are cached (30 s snapshot TTL):
  `click`/`setValue`/`invoke` reuse the snapshot instead of re-enumerating the tree. The snapshot is cleared
  when the batch ends or after a pause/takeover. **Call `uia.tree()`/`find()` again after the UI changes**
  (new dialog/tab) because rects/ids can shift.
- Edit fields may have no `name`; `includeText:true` lists nearby labels as `text` elements, or use tab order/rect.
  `uia.fill(label, value)` automates that association; if no label/field pair matches it throws a clear error.
- `uia.clickText` defaults to interactive roles only; pass `role` to narrow (e.g. `"button"`), `exact:true` for
  exact name match, `index` to pick among several matches.
- If an app exposes no useful UIA tree (custom-drawn UI), fall back to `screenshot({ window })` + coordinates.

## Mouse

```js
await jump.move(x, y, { screen, durationMs })            // durationMs interpolates movement
await jump.click(x, y, { button, count, modifiers, holdMs, gapMs, screen })
// button: "left" (default) | "right" | "middle" | "x1" | "x2"; count: 1..5 (double-click = 2)
// modifiers: ["ctrl","shift","alt","win"] held during the click
await jump.drag(from, to, { button, modifiers, steps, stepMs, holdMs, screen })
// from/to: [x, y] or {x, y}; steps default 12 over ~8 ms each
await jump.scroll(x, y, dy, dx, { screen })   // dy > 0 scrolls up, dx > 0 scrolls right; unit = wheel notch
await jump.scroll({ x, y, dy, dx, screen })   // same; pass x:null,y:null (or call scroll(null,null,dy)) to scroll at cursor
```

## Keyboard

```js
await jump.press("ctrl+shift+t")             // taps a combo; modifiers: ctrl, shift, alt, win (or rctrl/ralt/rwin)
await jump.press("enter"); await jump.press("alt+f4"); await jump.press("win+r")
await jump.press("ctrl+plus"); await jump.press("ctrl+minus")   // zoom in/out
await jump.press("ctrl+a", { holdMs: 15, gapMs: 8 })
// JUMP attempts to release outstanding keys when the script exits, including on error or timeout.
await jump.keyDown("shift"); await jump.keyUp("shift")           // Hold keys within one execute call.
await jump.type("Hello, world\nSecond line", { method: "auto", restoreClipboard: true })
// method: "auto" (default: writes the clipboard and sends Ctrl+V) | "paste" | "unicode"
//   - auto/paste: fast and exact (accents, emoji, long text). Restores compatible clipboard formats after
//     pasting by default (restoreClipboard defaults to true); set restoreClipboard:false to leave the pasted
//     text on the clipboard. If the clipboard cannot be safely restored, falls back to Unicode typing.
//   - unicode: types character-by-character with Unicode packets (layout independent, no clipboard use).
//     Default 12 ms per char (reliable on WinUI/Notepad); pass delayMs:0 to burst, or delayMs:12+ explicitly.
//   - In "auto", passing delayMs > 0 switches to Unicode typing with that delay.
//   - If a field rejects paste (rare), retry with {method:"unicode"}.
```
Key names: a-z, 0-9, f1-f24, enter, esc, tab, space, backspace, delete, insert, home, end, pageup, pagedown,
up, down, left, right, capslock, numlock, printscreen, menu, plus, minus, equal, comma, period, slash,
backtick, bracketleft, bracketright, backslash, quote, semicolon, numpad0-9, numpadenter, numpadadd,
numpadsubtract, numpadmultiply, numpaddivide, numpaddecimal, ctrl, shift, alt, win, rctrl, rshift, ralt, rwin.
`press` sends virtual-key + scancode events; `type` with Unicode packets sends Enter for `\n` and Tab for `\t`.
Explicit `keyDown` keys are tracked only after successful injection and released in reverse order on matching
`keyUp`, pause/takeover, or batch end. Cleanup is best effort: a blocking native call can delay it, and process
termination/crash or an OS-level failure can leave inputs unreleased. Mouse modifiers/buttons held inside
`click`/`drag`/`press` are also released on failure paths.

### Spanish-localized shortcuts (important on this desktop)

Classic Microsoft apps localized to Spanish (Notepad, WordPad, Office, some Win32 apps) derive shortcuts from the
**Spanish menu labels**, while browsers, VS Code and most Electron/Chrome apps keep the standard English shortcuts.
Notepad (Spanish) examples: `Ctrl+A` = **Abrir** (opens the file dialog!), `Ctrl+E` = Seleccionar todo,
`Ctrl+G` = Save, `Ctrl+B` = Find; `Ctrl+C`, `Ctrl+V`, `Ctrl+X`, `Ctrl+Z`, `Ctrl+Y`, `Ctrl+N` behave as usual.
So in Notepad use `jump.press("ctrl+e")` to select all, not `ctrl+a`. If a shortcut does something unexpected,
check the screenshot and adapt (e.g. click menus, use localized shortcuts, or clear text with repeated backspace).

## Windows and apps

```js
const wins = await jump.windows();                      // all visible windows
const test = await jump.windows("Test Pad");            // shorthand: any substring of title or app
const re = await jump.windows(/test pad/i);             // RegExp: matches title or app (case-insensitive flag)
const chrome = await jump.windows({ app:/chrome/i });   // filter object { id, app, title, any }; fields accept RegExp too
// -> [{ id, pid, app, title, class, rect:{x,y,width,height}, minimized, maximized, focused, monitor, z }]
// z = 0 is the topmost window; minimized windows are included (rect is a placeholder when minimized)
const w = await jump.focus("Bloc de notas")          // string matches app or title
await jump.focus({ app: "notepad" })               // object: { id, app, title, any }; all given fields must match
await jump.focus({ app: /notepad|bloc/i })         // RegExp fields work too (focus = first matching window)
const w = await jump.focus(1234567)                 // window id (number)
await jump.launch("notepad")                        // exe/alias, name in jump.apps(), path, URL or shell:AppsFolder id
await jump.launch("chrome", { args: "https://example.com", cwd: "C:\\Users\\me" })
// launch -> { target, resolved, pid }
// launch + wait in one call: waits for the window and adds { found, window, waitedMs } to the result.
const l = await jump.launch("notepad", { waitForWindow: { app: "notepad" }, timeoutMs: 12000, pollMs: 60 })
const r = await jump.waitForWindow({ app: "notepad" }, { timeoutMs: 8000, pollMs: 60 })
const r2 = await jump.waitForWindow(/bloc de notas|notepad/i, { timeoutMs: 8000 })  // RegExp selectors supported
// -> { found: WindowInfo | null, elapsedMs }. Matches already-open windows too.
const c = await jump.waitForWindowClosed(/progreso|loading/i, { timeoutMs: 8000 })   // waits until the matched window closes
// -> { closed, elapsedMs, id, title }
const f = await jump.waitForFocus({ app: "notepad" }, { timeoutMs: 4000 })           // waits until it is foreground
// -> { focused: WindowInfo | null, elapsedMs }
const r = await jump.waitForChange({ monitor, region, timeoutMs: 5000, intervalMs: 50, threshold: 0.0004, pixelDelta: 16 })
// -> { changed, elapsedMs, changedRatio }. Takes the baseline NOW and waits until >= threshold fraction of a
//    128x72 RGB grid changed (0.0004 ≈ 4 cells; default ignores caret blink; 1 cell ≈ 0.00011). Use region
//    in physical pixels for small areas; lower threshold to 0.0001 for single-cell changes (one character,
//    a tiny checkbox). pixelDelta is the per-channel mean difference that counts as a changed cell.
//    Without `since`, changes that already finished before this call are not seen.
// To catch a change caused by your own action (immediate or delayed), save a mark first or use observe():
const m = await jump.mark();                       // -> { id, region }
await jump.click(640, 360);
const r = await jump.waitForChange({ since: m.id, timeoutMs: 3000 });   // compares against mark `m`
const r2 = await jump.observe(async () => {        // same, in one call: mark -> action -> wait for change
  await jump.click(640, 360);
}, { timeoutMs: 3000 });
await jump.wait(150); await sleep(150)              // interruptible sleep in ms (alias: sleep)
```

### Conditional waits on UIA (no screenshots, no fixed sleeps)

Poll the UI Automation tree until a condition is met (default poll 60 ms, default timeout 8000 ms).
`window` slices `winRef`: id | "text" | /regex/ | {id,app,title,any}; omit it to use the foreground window.

```js
// Appears an element (role/name/value/equals/contains/enabled/focused/interactiveOnly...):
const r = await jump.waitForElement({ window: /Sign in/i, role: "edit", name: "Username", timeoutMs: 6000 })
// -> { found: element|null, window:{id,title,app}|null, elapsedMs }
// `name` / `value` accept RegExp too: name: /save|cancel/i (filtered in the sandbox).
const b = await jump.waitForElement({ role: "button", name: "Save", enabled: true })

// Field reaches a value (exact string, {contains:true} substring, or RegExp):
const v = await jump.waitForValue({ window, role: "edit", name: "Total", equals: "$114.69", timeoutMs: 4000 })
const v2 = await jump.waitForValue({ window, role: "edit", equals: "LISTO", timeoutMs: 4000 })
const v3 = await jump.waitForValue(fieldWindow, "abc", { contains: true })       // fieldWindow + exact value (substring)
const v4 = await jump.waitForValue({ window, role: "edit", name: "Estado", value: /listo|guardado/i })
// -> { found: element|null, window, elapsedMs }

// Composable "act and verify" with optional retries of the action:
const res = await jump.actAndVerify(async () => { await jump.uia.click(btnId) }, {
  expect: "change",          // "change" (default) | "element" | "value" | "window" | "windowClosed" | "focus"
  window: /Panel/i,          // for "change": limits the watched region to this window's rect (or pass region/monitor)
  timeoutMs: 4000, pollMs: 60, retries: 1, retryDelayMs: 200
})
// expect:"element" -> waits for waitForElement(opts); expect:"value" -> waitForValue(opts);
// expect:"window" -> waits for o.target/o.window to appear; expect:"windowClosed" -> waits until it closes;
// expect:"focus" -> waits until o.target/o.window is foreground.
// -> { verified, expect, elapsedMs, attempts, action, detail }
const r2 = await jump.actAndVerify(async () => { await jump.type("hello") }, {
  expect: "value", window: /Bloc de notas/i, role: "document", contains: "hello", timeoutMs: 3000
})
```
Notes: `waitForElement`/`waitForValue` refresh the UIA snapshot, so after they resolve you can act on
`result.found.id` directly. `actAndVerify` with `expect:"change"` takes the visual mark before running the action.

## State, monitors, apps, clipboard

```js
await jump.state()
// -> { screen, cursor:{x,y}, foreground: WindowInfo|null, monitors, idleSeconds, elevated,
//      memoryTotalMb, memoryUsedMb, windowCount }
await jump.monitors()
// -> [{ index, name, device, x, y, width, height, work:{x,y,width,height}, primary, dpi, scale }]
// Monitor 0 is primary. Multi-monitor: coordinates are physical pixels on the virtual desktop.
await jump.apps("notepad")          // search Start Menu + UWP/MSIX apps + running apps; EN/ES aliases work
await jump.apps({ query: "calc", refresh: false })
// -> { apps:[{ name, kind:"startmenu"|"uwp"|"running", launch, target, args, running }], count, total, elapsedMs }
// First call scans and caches (~1-2 s); later calls are instant. Use refresh:true after installing apps.
await jump.clipboard.read()         // -> string (empty when clipboard has no text)
await jump.clipboard.write("text")  // -> { chars }
```
`clipboard.read`/`clipboard.write` are high-impact operations, access full clipboard text directly, and are
bounded to 4,000,000 UTF-16 units; `write` replaces the clipboard by design. `type` preserves compatible
clipboard formats by default as described under Keyboard.

The app index uses an in-memory cache and a disk cache at `%LOCALAPPDATA%\JUMP\apps-cache.json` (falling back to
`%TEMP%\jump-apps-cache.json`) with a 12-hour TTL. The disk cache is schema version 2 with strict size/entry/
metadata/path validation; malformed, non-regular, symlinked, stale, future-dated, or empty caches are treated as
misses and rebuilt atomically from authoritative sources. Cache read/write is skipped when JUMP is elevated or
elevation cannot be determined. Before resolving a cached launch target, Start Menu `.lnk` targets/arguments are
re-read with `IShellLinkW` and validated under the Programs folders, and UWP entries are verified through
`shell:AppsFolder\<AUMID>`; a failed cached candidate triggers one bounded rescan. UWP enumeration uses
`powershell.exe` from the Windows system directory, never `PATH`. Partial/cancelled scans are not cached. The
cache has no cryptographic signature: same-user tampering can force a rescan or alter non-launch list metadata,
and shortcut resolution remains subject to normal Windows ACL/TOCTOU behavior and an interactive session.

## Saved flows (reusable recipes)

Store a parameterized JS recipe once and run it later with one call; flows live in
`<JUMP_FLOWS_DIR or .jump/flows>/<name>.js`. Names are limited to letters, digits, `_`, `-`, and `.` (max 64
characters, no leading dot, no `..`). The file body is prepended with an optional `// @description: ...`
comment for the `description` option, runs as `async (args) => { <body> }` with `jump`, `args`, `console`, and
`sleep` available, and uses `return` for the result. Flow content is limited to 256 KiB.

```js
await jump.flows.list()        // -> [{ name, description, chars }] (unverified files: empty description)
await jump.flows.save("bloc-escribir", `
const l = await jump.launch("notepad", { waitForWindow: { app: "notepad" }, timeoutMs: 12000 });
if (!l.found) throw new Error("Notepad did not open");
await jump.focus(l.window.id);
await jump.wait(250);
await jump.type(args.texto);
return "written: " + args.texto.length + " chars";
`, { description: "Opens Notepad and writes text" })
const out = await jump.flows.run("bloc-escribir", { texto: "Hello from a flow" })
await jump.flows.read("bloc-escribir")   // source code string
await jump.flows.remove("bloc-escribir") // -> { removed: true|false }
```
- **Integrity:** `flows.save` writes the flow and then a sibling `<flow-file>.trust` JSON record
  (`version: 1`, `algorithm: "sha256"`, `digest`, `provenance: "local-save"`), using same-directory temporary
  files, fsync, and rename; the digest covers the exact saved bytes. `flows.read` and `flows.run` verify UTF-8,
  the size bound, path safety (no `..`, no reparse points/symlinks anywhere in the existing path chain, no-follow
  opens), and the SHA-256 digest before returning code. Missing, corrupt, or mismatched trust records fail closed.
- **Operator approval:** a pre-existing or externally edited flow must be re-saved locally or explicitly approved
  for the current process via `JUMP_FLOW_APPROVED_DIGEST` (single digest) or `JUMP_FLOW_APPROVED_DIGESTS`
  (comma/whitespace-separated) in the trusted launcher environment. Each digest is 64 hex characters, optionally
  prefixed with `sha256:`. Approval is checked at read time and not persisted; remove the variable to revoke it.
  Malformed approval configuration fails flow reads closed.
- **Elevation:** every `flows.*` operation is denied while JUMP runs elevated or elevation cannot be verified.
- **Listing:** `flows.list` lists at most 64 flows (scanning up to 256 candidates). Verified flows expose their
  description (clipped to 200 characters); unverified regular local files under the size bound are still listed
  with an empty description and character count, and remain unreadable/unrunnable. Very large directories may not
  show every flow.
- **Removal:** `flows.remove` deletes both the flow and its trust record; missing files are idempotent.
- **Execution:** `flows.run` reads the verified flow, runs it in the same sandbox, and returns the flow's return
  value. Errors inside the flow throw to the caller. Every nested `jump.*` host call inside a flow is checked
  against the active policy. Save/remove/run operations must be permitted by the active profile/allowlist, so
  keep flows small, parameterized, and described with a `@description` comment.
- **Limits:** the trust sidecar has no OS ACL, secret key, or signature beyond the digest; a same-user process
  that can write both the flow and its sidecar can rewrite trust. Simultaneous sidecar writers are not protected
  by a cross-process lock, and a crash between the flow write and trust write fails closed on the next read.
  Reparse checks and no-follow opens reduce but do not eliminate OS-level TOCTOU races.

## Human takeover, pause, emergency stop, and data lifecycle

- **Human takeover:** low-level keyboard and mouse hooks watch physical activity while a batch owns control.
  Physical keyboard/mouse activity (including clicking outside JUMP's own windows) latches a takeover pause;
  JUMP-injected input and clicks on JUMP's visible overlay control buttons are ignored. Any explicit
  `Pause` from the overlay also latches a pause. The batch blocks at its next host-call checkpoint; pause time is
  excluded from the script timeout. Held keys are released and attached screenshots, click-coordinate space,
  marks, and UIA window selection are cleared because they are stale. No host call is replayed after resume.
- **Continue:** clears manual/takeover pause, then `Batch::checkpoint` requires the foreground window to match
  the acquisition baseline exactly; if it changed, the batch stops with `foreground_changed`. After `Continue`,
  re-capture screenshots, re-create marks, and re-inspect UIA state before acting. For 750 ms after `Continue`,
  plain mouse movement does not latch a new takeover (clicks, wheel, and keys still do). A takeover pause ends with
  the batch that caused it; a manual `Pause` stays latched until `Continue`.
- **Emergency stop:** the overlay panel's `Emergency stop` button or the physical `Ctrl+Alt+Pause` chord
  latches a session-wide suspension, cancels queued waiters, and makes the active batch fail at its next
  checkpoint with `cancelled`; new acquisitions are rejected. `Reactivate manually` (rearm) clears the emergency
  latch and pause flags, but never revives a cancelled batch and never preempts a live owner that has not released
  yet.
- **On-screen controls:** the activity overlay (pill with the client label marked reported/unverified, plus an
  optional recent-actions panel hidden by default; set `JUMP_OVERLAY_SHOW_ACTIONS=1`/`true`/`yes`/`on` in the
  trusted launcher environment to show recent actions) draws mouse-operated `Pause`, `Continue`, `Emergency stop`,
  and `Reactivate manually` buttons inside the panel only while a batch is active, an explicit `starting` hold is
  active, or a pause/emergency latch needs action - there is no separate always-on control window. With the action
  log hidden, the panel is a compact controls-only panel while actionable and absent when idle. When paused or
  emergency-stopped the overlay stays visible even with `JUMP_OVERLAY=0` / `overlay::disable()` or after the
  activity grace period, so the buttons stay reachable. Emergency stop clears explicit `starting` holds.
  Mouse input passes through the overlay except over the visible buttons, clicks on those buttons do not trigger
  the physical-takeover hook, and the overlay is excluded from captures. Buttons do not take keyboard focus and
  enablement is heuristic from status text. `Pause` and `Continue` are mouse-operated overlay buttons only;
  `Ctrl+Alt+Pause` is the physical emergency-stop chord.
- **MCP request cancellation:** `notifications/cancelled` or transport disconnect is checked once immediately
  before `run_script` starts. A not-yet-started request returns without running anything. It never triggers the
  global emergency stop, so it does not cancel unrelated queued or running jobs. CodeMode exposes no per-job
  mid-run cancellation handle from the MCP server; an already-running script continues to completion or its
  timeout, and its result is discarded if the request is gone. The in-flight permit is held until the blocking
  task returns.
- **Queueing:** managed batches coordinate across threads and JUMP processes in the same interactive Windows
  session through a session-local shared control state (`Local\JUMP.Control.V1.*`, FIFO queue, 64 waiters,
  120-second default acquisition timeout). One batch owns desktop control at a time; stale owners are reaped by
  PID plus process creation time. If control state or safety hooks are unavailable, acquisition fails closed
  (`control_unavailable`). Coordination is session-local, not across different Windows sessions/desktops.
- **Cancellation limits:** cancellation, pause, and timeouts are cooperative between Win32/DXGI/COM operations.
  A blocking native call already in progress can delay pause/cancel/timeout/cleanup until it returns, and some
  operations only check between polling slices. Process termination/crash cannot run cleanup. A standard-
  integrity JUMP cannot send input to elevated windows due to UIPI; UAC secure desktop/lock screen cannot be
  automated. `run_script_isolated` (offline test path) enforces policy/budgets/timeouts without acquiring a
  control batch, calling the controller, or touching overlay/desktop hooks.
- **Per-batch cleanup:** every managed execution path (success, JS error, timeout, cancellation, runtime/context
  init error, unwinding) releases owned inputs, calls `Controller::finish_batch()` (drops cached DXGI frames and
  clears the UIA snapshot cache), drops the control batch, ends the per-batch overlay activity (an explicit
  `starting` hold remains active until `done`, emergency stop, or session/server end), and clears host logs, images,
  marks, coordinate space, and UIA selection. No automatic screenshots are taken; explicitly attached images are
  in-memory only for the current call and are never persisted to disk by CodeMode or the MCP server. The MCP
  server returns attached images in the tool result (base64 content with image count metadata); the calling
  client/provider controls any forwarding or storage of returned images. Other CLI commands (`jump repl`,
  `jump agent`, `jump doctor`) have their own artifact behavior under `.jump` and are separate from the MCP
  server.
- **Result contents:** `execute` returns text/logs plus any attached JPEG images in order and structured content
  with `id`/`runId`, terminal `state` (`completed`, `failed`, `timed_out`, `cancelled`, `rejected`), `ok`,
  `result`, structured `error` (`{code, message}` or null), `errorMessage`, `logs`, attached image count, and
  timings including `pausedMs`, `screenshots`, `screenshotsMs`, and `hostCalls`. Stable error codes include
  `script_too_large`, `permission_denied`, `timed_out`, `cancelled`, `control_unavailable`, `control_error`,
  `foreground_changed`, `budget_exceeded`, `flow_integrity`, `desktop_unavailable`, `invalid_arguments`,
  `runtime_error`, and `host_error`.
- **Privacy limits:** clipboard restore is best-effort for compatible memory-backed formats and skipped if the
  clipboard sequence changed after JUMP's paste; a racing process or partial restore can leave partial contents.
  Direct `clipboard.write` intentionally replaces the clipboard. Password detection in UIA is heuristic, field
  labels are not redacted, and script-supplied values can still appear in `setValue`/`fill` responses, script
  results, logs, and returned data. Returned data and screenshots remain available to the MCP client/provider;
  review its retention and privacy behavior before using real desktop data.

## Recommended patterns

1. **One `execute` = one complete flow.** Chain launch → waitForWindow → inspect → fill/click → wait → verify in ONE
   call and return a concise summary. Don't spend a separate model turn per action.
2. **Prefer text over pixels.** Use `jump.uia.tree({window, role?, name?, interactiveOnly?})` / `jump.uia.find(...)`
   to locate inputs/buttons by role/name/rect, and `jump.uia.fill(label, value)` / `jump.uia.clickText(text)` for
   common label-driven actions; take a screenshot only when visual judgment is needed. When you do, capture just
   what you need: `screenshot({ window })` or `screenshot({ window, region })`, never the whole desktop by habit.
3. **Wait on conditions, not fixed sleeps:** `jump.launch(app, { waitForWindow })`; `await jump.waitForWindow(...)`
   for dialogs; `await jump.waitForElement(...)` / `await jump.waitForValue(...)` for UIA state (fields enabled,
   values updated, dialogs appeared); `await jump.waitForWindowClosed(...)` / `waitForFocus(...)` for lifecycle.
   Wrap actions that should produce an effect in `await jump.actAndVerify(async () => { ... }, { expect, ... })`
   (visual change, element, value, window, windowClosed, focus; optional `retries`), `jump.observe(...)` or
   `mark` + `waitForChange({since})`; if the change is tiny, pass `threshold: 0.0001`. Add `await jump.wait(120..250)`
   only if an animation must settle before the verifying screenshot.
4. **Coordinates are per capture.** Click by image coordinates only after a `screenshot()` attached in the SAME execute
   call; `screenshot({window})` maps image pixels to that window. For deterministic fields/buttons prefer `uia.click(id)`
   or physical `{screen:true}` coordinates from `windows()`/`uia.tree()`.
5. **Focus before keyboard input.** `await jump.focus({ window })` (throws if Windows blocks foreground activation);
   `jump.type` pastes by default (use `{method:"unicode"}` if a field rejects paste).
6. **Respect localized shortcuts** (e.g. Spanish Notepad: select-all is `ctrl+e`, save `ctrl+g`, `ctrl+a` opens a file).
   Browsers/Electron/VS Code keep English shortcuts.
7. **After the UI changes** (login, dialog, tab), call `jump.uia.tree()` (or `uia.find`) again on the new window
   before using old ids; ids from the last tree/query are cached for fast clicks.
8. **Keep output small.** Return a concise string; don't dump huge arrays (filters / `.slice(0, 10)` / `JSON.stringify`).
9. **Reuse what works:** for repetitive multi-step tasks, save the working script as a parameterized flow with
   `jump.flows.save(name, code, {description})` and call `jump.flows.run(name, args)` next time.
10. **Errors throw** with a message; catch them to recover (`try { ... } catch (e) { return String(e); }`).
    A standard-integrity JUMP cannot send input to elevated windows (UIPI); UAC secure desktop/lock screen cannot
    be automated, and JUMP refuses all `flows.*` operations when elevated.
11. **Respect pause, takeover, and stop.** Physical keyboard/mouse activity during a batch latches a takeover
    pause; use the native panel's `Pause`/`Continue`/`Emergency stop`/`Reactivate manually`, or physical
    `Ctrl+Alt+Pause` for emergency stop. After `Continue`, recapture screenshots and re-inspect UIA before acting
    because pre-pause images, click space, marks, and UIA selection were discarded. Do not retry an action whose
    outcome is uncertain; reassess first. Cancellation and timeouts are cooperative and can be delayed by a
    blocking native call.

## Examples

Open Notepad and write text:
```js
await jump.launch("notepad");
let r = await jump.waitForWindow({ app: "notepad" }, { timeoutMs: 8000 });
if (!r.found) r = await jump.waitForWindow({ any: "Bloc de notas" }, { timeoutMs: 4000 });
if (!r.found) return "Notepad did not open";
await jump.focus(r.found.id);
await jump.wait(300);
const wins = await jump.windows({ app: "notepad" });
console.log("title:", wins[0] && wins[0].title);
// Notepad may restore previous tabs; Ctrl+N opens a new window/tab if needed (or click "+" on a screenshot).
await jump.type("Hello from JUMP\nSecond line");   // pastes via clipboard (auto)
await jump.wait(200);
await jump.screenshot();
return "Notepad opened with text written.";
```

Efficient multi-step flow (launch → wait → inspect → fill → submit → wait → verify in ONE call):
```js
// Example: app with a login window followed by a second window/dialog.
await jump.launch("my-app");
let r = await jump.waitForWindow(/Sign in/i, { timeoutMs: 20000 });
if (!r.found) return "The login window did not open";

// 1) Discover the fields without a screenshot (text only, ~ms):
let t = await jump.uia.tree({ window: r.found.id });
// -> elements: [{id, role:"edit"|"button"|"text", name, rect, ...}, ...]
// Pick the edit ids (by value/name/label order) and the "Sign in" button id:
const edits = t.elements.filter(e => e.role === "edit");
const loginBtn = t.elements.find(e => e.role === "button" && /sign in/i.test(e.name));
if (edits.length < 2 || !loginBtn) {
  // Fallback: one small image of only the dialog if UIA is not informative:
  await jump.screenshot({ window: r.found.id });
  return "Insufficient UIA; check the window screenshot";
}
await jump.uia.setValue(edits[0].id, "USER");
await jump.uia.setValue(edits[1].id, "PASSWORD");
await jump.uia.click(loginBtn.id);

// 2) Wait for the next window that appears (no polling turns):
r = await jump.waitForWindow(/Panel principal/i, { timeoutMs: 30000 });
if (!r.found) return "The main window did not appear";
// 3) Inspect the next window (UIA first; if custom-drawn, one window-only screenshot):
const main = await jump.uia.tree({ window: r.found.id });
return { loginWindow: "ok", mainWindow: r.found.title, mainElements: main.elements.slice(0, 12) };
// Next call: act on the next window (UIA id or screenshot({window}) coordinates), wait, then verify.
```
Click something you see (after a screenshot attached in this same call):
```js
await jump.screenshot({ window: "JUMP Test Pad", region: { x: 0, y: 0, width: 480, height: 240 } });
await jump.click(240, 120);                 // center of the captured region image
await jump.observe(async () => { await jump.click(400, 80); }, { timeoutMs: 2000 });
await jump.wait(150);
await jump.screenshot({ window: "JUMP Test Pad" });   // verify just that window
return "Done";
```
