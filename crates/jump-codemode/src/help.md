# JUPM CodeMode API (`jump.*`)

`execute` runs JavaScript in a sandbox (QuickJS) with a single global: `jump`. Top-level `await` works.
Return a string (or any JSON-serializable value) as the final result. `console.log(...)` output is captured
and appended to the result. No filesystem/network/process access exists inside the script.
Calling `help()` inside the script (or `await jump.help()`) returns this same reference; the MCP `help` tool does too.

Limits per `execute` call: timeout 30 s by default (pass `timeoutMs` up to 600000), max 8 attached screenshots,
128 MB JS heap. Calls to `jump.*` are serialized and synchronous under the hood.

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
  window,         // id | "texto" | /regex/ | {id, app, title, any}: captures ONLY that window.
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

Each `screenshot()` call attaches one image to the final result, in call order. Attach only what you need
to see; use `attach:false` when you just need dimensions/region or a timing check.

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
const t = await jump.uia.tree({ window: /Inicio de sesión/i, maxElements: 80, includeText: true })
// window defaults to the foreground window; `window` accepts id | "texto" | /regex/ | {id,app,title,any}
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
const b = await jump.uia.tree({ role: "button", name: "Guardar" })   // role: string | string[]; name: substring
const c = await jump.uia.tree({ includeText: false, maxElements: 40 })
// `name` and `value` also accept RegExp in the sandbox (e.g. name: /guardar|cancelar/i)
const r = await jump.uia.query({ role: ["edit", "combobox"], enabled: true })  // -> {window, elements, count, total, elapsedMs}
const f = await jump.uia.find({ window, role: "button", name: "Aceptar" })     // -> {found: element|null, window, count, elapsedMs}
```
Filters (all AND, optional): `role`, `name` (substring CI), `value` (substring on control value), `equals`
(exact value), `contains` (substring value), `enabled`, `focused`, `interactiveOnly`, `includeText`
(default true), `maxElements` (default 80).

**Acting on elements:**
```js
await jump.uia.setValue(id, "texto")                    // default: click center + Ctrl+A + Backspace + paste
await jump.uia.setValue(id, "x", { pattern: true })     // opt-in: try ValuePattern (fast, but some controls lie)
await jump.uia.click(id)                                // mouse click at the element center (cyan cursor overlay)
await jump.uia.invoke(id, { pattern: true })            // opt-in: try InvokePattern (may double-fire in some WinForms)
await jump.uia.fill("Usuario", "USUARIO")               // label -> nearest editable field on the same row/below/left
await jump.uia.fill("Contraseña", "secreto", { window }) // optional window; {pattern:true} opt-in ValuePattern
await jump.uia.clickText("Iniciar sesión")              // first interactive element whose name contains the text
await jump.uia.clickText(/guardar|cancelar/i, { window, role: "button", exact: false, index: 0 })
```
- Default `click`/`setValue` use real mouse/keyboard (reliable, visible in the overlay, logged as "UIA click…").
- `uia.tree`/`uia.query`/`uia.find` ids belong to the last inspected window and are cached: `click`/`setValue`/
  `invoke` reuse the snapshot instead of re-enumerating the tree. **Call `uia.tree()`/`find()` again after the UI
  changes** (new dialog/tab) because rects/ids can shift.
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
await jump.keyDown("shift"); await jump.keyUp("shift")           // hold keys (e.g. shift+click, games)
await jump.type("Hola, mundo\nSegunda línea", { method: "auto", restoreClipboard: false })
// method: "auto" (default: writes the clipboard and sends Ctrl+V) | "paste" | "unicode"
//   - auto/paste: fast and exact (accents, emoji, long text). Overwrites the clipboard unless restoreClipboard:true.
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

### Spanish-localized shortcuts (important on this desktop)

Classic Microsoft apps localized to Spanish (Notepad, WordPad, Office, some Win32 apps) derive shortcuts from the
**Spanish menu labels**, while browsers, VS Code and most Electron/Chrome apps keep the standard English shortcuts.
Notepad (Spanish) examples: `Ctrl+A` = **Abrir** (opens the file dialog!), `Ctrl+E` = Seleccionar todo,
`Ctrl+G` = Guardar, `Ctrl+B` = Buscar; `Ctrl+C`, `Ctrl+V`, `Ctrl+X`, `Ctrl+Z`, `Ctrl+Y`, `Ctrl+N` behave as usual.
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
`window` slices `winRef`: id | "texto" | /regex/ | {id,app,title,any}; omit it to use the foreground window.

```js
// Appears an element (role/name/value/equals/contains/enabled/focused/interactiveOnly...):
const r = await jump.waitForElement({ window: /Inicio de sesión/i, role: "edit", name: "Usuario", timeoutMs: 6000 })
// -> { found: element|null, window:{id,title,app}|null, elapsedMs }
// `name` / `value` accept RegExp too: name: /guardar|cancelar/i (filtered in the sandbox).
const b = await jump.waitForElement({ role: "button", name: "Guardar", enabled: true })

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
const r2 = await jump.actAndVerify(async () => { await jump.type("hola") }, {
  expect: "value", window: /Bloc de notas/i, role: "document", contains: "hola", timeoutMs: 3000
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
await jump.clipboard.write("texto") // -> { chars }
```

## Saved flows (reusable recipes)

Store a parameterized JS recipe once and run it later with one call; flows live in `.jump/flows/<name>.js`
(or `JUMP_FLOWS_DIR`). The file body runs as `async (args) => { <body> }` with `jump`, `args`, `console`,
`sleep` available; use `return` for the result.

```js
await jump.flows.list()        // -> [{ name, description, chars }]
await jump.flows.save("bloc-escribir", `
const l = await jump.launch("notepad", { waitForWindow: { app: "notepad" }, timeoutMs: 12000 });
if (!l.found) throw new Error("no se abrió el Bloc de notas");
await jump.focus(l.window.id);
await jump.wait(250);
await jump.type(args.texto);
return "escrito: " + args.texto.length + " chars";
`, { description: "Abre el Bloc de notas y escribe texto" })
const out = await jump.flows.run("bloc-escribir", { texto: "Hola desde un flujo" })
await jump.flows.read("bloc-escribir")   // source code string
await jump.flows.remove("bloc-escribir") // -> { removed: true|false }
```
`jump.flows.run` executes in the same sandbox and returns the flow's return value. Errors inside the flow throw
to the caller. Saved flows are plain local JS files: keep them small, parameterized and with a `@description`
comment so `jump.flows.list()` is self-documenting.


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
    Elevated windows need JUPM elevated; UAC secure desktop/lock screen cannot be automated.

## Examples

Open Notepad and write text:
```js
await jump.launch("notepad");
let r = await jump.waitForWindow({ app: "notepad" }, { timeoutMs: 8000 });
if (!r.found) r = await jump.waitForWindow({ any: "Bloc de notas" }, { timeoutMs: 4000 });
if (!r.found) return "No se abrió el Bloc de notas";
await jump.focus(r.found.id);
await jump.wait(300);
const wins = await jump.windows({ app: "notepad" });
console.log("titulo:", wins[0] && wins[0].title);
// Notepad may restore previous tabs; Ctrl+N opens a new window/tab if needed (or click "+" on a screenshot).
await jump.type("Hola desde JUPM\nSegunda línea");   // pega por portapapeles (auto)
await jump.wait(200);
await jump.screenshot();
return "Bloc de notas abierto con texto escrito.";
```

Efficient multi-step flow (launch → wait → inspect → fill → submit → wait → verify in ONE call):
```js
// Example: app with a login window followed by a second window/dialog.
await jump.launch("mi-app");
let r = await jump.waitForWindow(/Inicio de sesión/i, { timeoutMs: 20000 });
if (!r.found) return "No se abrió la ventana de inicio de sesión";

// 1) Discover the fields without a screenshot (text only, ~ms):
let t = await jump.uia.tree({ window: r.found.id });
// -> elements: [{id, role:"edit"|"button"|"text", name, rect, ...}, ...]
// Pick the edit ids (by value/name/label order) and the "Iniciar sesión" button id:
const edits = t.elements.filter(e => e.role === "edit");
const loginBtn = t.elements.find(e => e.role === "button" && /iniciar sesión/i.test(e.name));
if (edits.length < 2 || !loginBtn) {
  // Fallback: one small image of only the dialog if UIA is not informative:
  await jump.screenshot({ window: r.found.id });
  return "UIA insuficiente; revisar captura de la ventana";
}
await jump.uia.setValue(edits[0].id, "USUARIO");
await jump.uia.setValue(edits[1].id, "CLAVE");
await jump.uia.click(loginBtn.id);

// 2) Wait for the next window that appears (no polling turns):
r = await jump.waitForWindow(/Panel principal/i, { timeoutMs: 30000 });
if (!r.found) return "No apareció la ventana principal";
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
return "Listo";
```
