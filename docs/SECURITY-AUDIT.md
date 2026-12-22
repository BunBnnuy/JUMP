# Security audit — JUMP (computer use MCP)

Date: December 21, 2026. Scope: workspace source code (crates `jump-mcp`, `jump-codemode`, `jump-core`, `jump-agent`) and the already compiled `target\release\jump.exe` binary. **Audit only: no product code was modified.**

The MCP server **isolates JavaScript from the system** (QuickJS does not expose `std`, `os`, `fs`, `fetch`, or `process`), but **it does not isolate the agent from the desktop**. Anyone who can call `execute` controls the mouse, keyboard, clipboard, screenshots, UI Automation, and `ShellExecute`. There is no confirmation, allowlist, or read-only mode. In practice, a prompt injection is equivalent to real actions in the Windows session.

## Method

Static review of:

- `crates/jump-mcp/src/main.rs` — MCP tools, overlay, harness.
- `crates/jump-codemode/src/lib.rs` and `prelude.js` — sandbox and host bridge.
- `crates/jump-core/src/{apps,windowing,clipboard,input,uia,controller,overlay,encode,state}.rs` — native actions.
- `crates/jump-agent/src/lib.rs` — sending screenshots and the key to OpenCode.
- `docs/PLAN.md`, `README.md`, `crates/jump-codemode/src/help.md`, `.gitignore`, `.env.example`.
- `rquickjs` 0.15 (`Context::full` = `JS_NewContext`, without the `loader` feature) and `rmcp` 3.16 (16 MB stdio line limit).

Checks in the REPL (`jump.exe repl`), without launching processes or reading the real clipboard:

- `std`, `os`, `scriptArgs`, `process`, `require`, and `fetch` are `undefined`.
- `import('std')` fails with `could not load module 'std'`.
- `Object.isFrozen(jump)` is `true` and `__jump_host_call` is not in the global.
- `jump.flows.read` rejects `../secret`, `..\secret`, `foo/bar`, `foo\bar`, `C:/Windows/notepad`, and `.hidden`.

## Threat model

The MCP server communicates over **stdio**. The client (OpenCode, Claude Desktop, Codex, etc.) launches `jump.exe mcp`. The relevant attacker is not the Internet against an open port, but rather:

1. A model manipulated by on-screen content, window titles, UIA values, or pasted text.
2. Another process in the same session that writes the app cache or saved flows.
3. An elevated `jump` reading files that a medium-integrity process can modify.

The `OPENCODE_API_KEY` key is only used by `jump agent`, `jump models`, and `jump doctor`. The MCP server does not need it.

## What is handled well

- QuickJS does not expose system modules. The `__jump_host_call` bridge is deleted from the global when the prelude starts, and `jump` is frozen (`crates/jump-codemode/src/prelude.js`).
- Flow names: only ASCII alphanumeric characters, `_`, `-`, and `.`; maximum 64 characters; leading `.`, `..`, `/`, and `\` are rejected. The file is always `<name>.js` under the flows directory (`crates/jump-codemode/src/lib.rs`, `valid_flow_name` / `flow_path`).
- JS runtime limits: 128 MB heap, 1 MB stack, default timeout 30 s (maximum 600 s), 8 attached screenshots, 200 log lines.
- Current transport: stdio only. `docs/PLAN.md` leaves HTTP (`jump mcp --http`) for a later phase; **it is not implemented**.
- `.env` and `.env.*` are in `.gitignore` (`.env.example` is kept). There are no keys in the code or in the example documentation.
- The PowerShell script that enumerates UWP apps (`Get-StartApps`) is a fixed string. It does not interpolate model input.
- `ShellExecuteEx` separates the file and parameters (`lpFile` / `lpParameters`), so an app name is not concatenated into a `cmd.exe` command line except for the `shell:` case documented below.
- The overlay is excluded from screenshots with `WDA_EXCLUDEFROMCAPTURE` (except when `JUMP_OVERLAY_SHOW_IN_CAPTURE=1`).
- In agent debug mode, the `Authorization` header is redacted before it is printed.

The documentation states that the sandbox has no filesystem, network, or processes (`crates/jump-codemode/src/help.md`, `docs/PLAN.md` §5). That is true for QuickJS APIs. `jump.launch`, `jump.flows.*`, and desktop control do cross that boundary. The README acknowledges this in “Security and scope”; `help.md` and the plan present it as an absolute guarantee.

## Summary

| Severity | Finding |
|---|---|
| Critical | `jump.launch` executes any path, URL, UNC path, or protocol handler via `ShellExecuteEx`. |
| Critical | `execute` has no policy, allowlist, confirmation, or dry-run. A prompt injection turns into real actions. |
| High | `%LOCALAPPDATA%\JUMP\apps-cache.json` cache with no integrity protection: poisonable, and dangerous if `jump` is elevated. |
| High | JS flows on disk (`jump.flows.save` / `run`): persistence and execution of planted code. |
| High | `jump.clipboard.read()` hands clipboard text to the model. |
| High | UIA reads `ValuePattern` from editable fields without checking `IsPassword`. |
| High | Monitor or desktop screenshots (and their transmission to OpenCode in `jump agent`) expose whatever is on screen. |
| Medium | `keyDown` is not released when the script ends or times out. |
| Medium | The QuickJS timeout does not interrupt long host calls (capture, UIA, `ShellExecute`, clipboard). |
| Medium | `execute` `code` can reach rmcp's line limit (16 MB). |
| Medium | `jump.type` overwrites the clipboard unless `restoreClipboard: true`. |
| Medium | The overlay label can be spoofed via `clientInfo`; `JUMP_OVERLAY=0` hides it. |
| Medium | `OPENCODE_BASE_URL` does not require HTTPS or an allowed host; `.env` is searched for by walking up directories. |
| Medium | `jump agent` artifacts store JS, previews, and screenshots in the clear. |
| Low | `powershell.exe` is resolved via `PATH`. |
| Low | JPEG casts width/height to `u16`; there is no capture pixel limit. |
| Low | `flows.list` / `flows.save` do not limit the size of `.js` files. |

## Findings

### 1. Critical — unrestricted launching of processes, URLs, and protocols

`Controller::launch` resolves the name and calls `shell_execute` (`crates/jump-core/src/controller.rs`). `shell_execute` uses `ShellExecuteExW` with the `open` verb (`crates/jump-core/src/windowing.rs`).

If the name contains `\`, `/`, `:`, or `"`, it is treated as a direct target and bypasses the Start menu index (`resolve_launch_target` in `crates/jump-core/src/apps.rs`):

- executables and scripts (`.exe`, `.bat`, `.cmd`, `.ps1`, `.js`, `.vbs`, `.hta`, `.lnk`);
- UNC paths (`\\server\share\...`);
- URLs `https:`, `http:`, `file:`;
- handlers `ms-*` and `shell:AppsFolder\...`.

`args` and `cwd` are chosen by the script. `help.md` documents this as a capability (`path, URL or shell:AppsFolder id`).

For targets that start with `shell:`, the code concatenates the target and arguments and passes them to `explorer.exe`:

```text
owned = format!("{} {}", target, args)
("explorer.exe", Some(owned))
```

A poisoned `launch` (see finding 3) can inject extra Explorer arguments.

The same effect can be achieved without `launch`: `jump.press("win+r")` plus `jump.type(...)` opens Run. This is computer use, not a parsing bug, and there is no layer that prevents it.

### 2. Critical — `execute` is a full-control capability, with no policy

The MCP server exposes four tools: the two CodeMode tools `execute` and `help`, plus optional lifecycle tools `starting`/`done` (`crates/jump-mcp/src/main.rs`). `help` only returns the API markdown; `starting`/`done` only hold/release the on-screen activity indicator and safety controls (they fail closed during emergency stop and grant no permissions). All the desktop power is in `execute({ code, timeoutMs? })`.

There is no:

- allowlist of applications, keys, or windows;
- human confirmation for destructive actions;
- `--dry-run` mode (the plan leaves it for later phases);
- separation between “inspect” and “act”.

The result (UIA text, titles, logs, JPEG) goes back to the model. A website, a window title, or a control value can contain instructions. The server will execute them if the model turns them into JavaScript. This is the classic prompt-injection channel in computer-use agents.

Authentication is “whoever launched the process owns stdin/stdout”. That is consistent with local stdio. The day `jump mcp --http` exists (mentioned in `docs/PLAN.md`), the same binary without auth would be remote control of the PC.

### 3. High — app cache with no integrity protection (and escalation when `jump` is elevated)

`load_disk_cache` (`crates/jump-core/src/apps.rs`) reads `%LOCALAPPDATA%\JUMP\apps-cache.json` (or `%TEMP%\jump-apps-cache.json`). It only checks:

- `version == 1`;
- `created_at` within the 12 h TTL (with a 300 s margin into the future);
- that `apps` is not empty.

It does not sign the file, does not check that the `.lnk` is still in the Start menu or that `launch` / `target` are under program directories. `resolve_launch_target` uses those paths when the name is not “direct”.

Any process in the same session can rewrite the cache. `jump.launch("notepad")` would then launch the planted target, for up to 12 hours, until a `--refresh`.

The README instructs running `jump` elevated to control elevated apps. In that case LocalAppData is still the user's, writable by a medium-integrity process. The elevated process would execute the payload. The same applies to flows (finding 4) if the flows directory is writable by medium integrity.

### 4. High — saved flows: persistence and execution of planted JS

`jump.flows.save/list/read/remove/run` live in the host, not in QuickJS (`crates/jump-codemode/src/lib.rs`). The directory is `JUMP_FLOWS_DIR` or `.jump/flows` relative to the cwd. The name is filtered; the contents are not.

`flows.run` reads the file and evaluates it in the same sandbox:

```javascript
const fn = new Function('args', 'return (async () => {\n' + src + '\n})();');
```

(`crates/jump-codemode/src/prelude.js`)

An injected model can save a flow and re-execute it in later sessions. A local process that writes a `.js` file with a valid name in that directory gets the agent to execute it. That JS has the same `jump.*` APIs, including `launch`. If `jump` is elevated, the code runs inside the elevated process.

`JUMP_FLOWS_DIR` is not validated: the operator (or the MCP client, which controls the process environment) can point it at any folder, and `flows.save` will create `<name>.js` there.

The name filter **does** prevent path traversal. That was verified in the REPL.

### 5. High — clipboard reading into the model

`clipboard.read` calls `GetClipboardData(CF_UNICODETEXT)` and returns the text to the script, and therefore to the MCP client (`crates/jump-core/src/clipboard.rs`, bridge in `jump-codemode`). The read limit is 8,000,000 UTF-16 units (~16 MB).

Copied passwords, tokens, and 2FA codes are exposed to the model and to the provider if `jump agent` is used. `jump doctor` only prints the character count, not the text.

### 6. High — UIA values from password fields

When walking the tree, edit / combobox / slider / spinner controls read `ValuePattern.CurrentValue` (`crates/jump-core/src/uia.rs`, `collect_entries`). `CurrentIsPassword` is not checked.

If the application exposes the value (not all password fields do; some return empty or bullets), the secret enters the tree, is truncated to 200 characters, and can come back to the model. 200 characters are enough for most passwords and tokens.

`uia.setValue(..., { pattern: true })` can also write the secret via `ValuePattern.SetValue` without going through the keyboard.

### 7. High — full screenshots and exfiltration to the LLM

`jump.screenshot()` by default captures the primary monitor and includes the cursor. `monitor: "all"` covers the virtual desktop. `maxWidth: 0` disables resizing (`crates/jump-core/src/controller.rs`, `encode.rs`).

The image is attached to the MCP result (base64 JPEG). In `jump agent` it is forwarded to `POST {OPENCODE_BASE_URL}/chat/completions` and saved in `.jump/runs/run-*/`. Password managers, chats, documents, and other visible apps travel along with the screenshot.

The overlay is excluded from the image, so the model does not see the “someone is controlling your PC” indicator. The user does see it, unless `JUMP_OVERLAY=0`.

### 8. Medium — keys left held down

`keyDown` sends a `SendInput` key press, and there is no `Drop` to release modifiers at the end of `run_script` (`crates/jump-codemode/src/lib.rs`, `crates/jump-core/src/input.rs`). A script that calls `keyDown("ctrl")` or `keyDown("win")` and ends due to timeout, error, or `return` leaves the key down. Whatever the user types afterward is altered (accidental shortcuts, combinations with Win).

`click` and `drag` do try to release the button and modifiers for that operation if the call finishes. A process killed in the middle of a drag can leave the mouse button down; that is a system issue, not the sandbox.

### 9. Medium — the timeout does not cover native work

The QuickJS interrupt switch (`set_interrupt_handler`) only runs while bytecode is executing. `host_call` checks the deadline on **entry** to the call. Inside the call, DXGI/GDI capture, `IUIAutomation::FindAll`, `ShellExecuteEx`, and the clipboard do not check `stop_check`.

`wait`, `waitForWindow`, and `waitForChange` do check it. A `FindAll` on a heavy window or a hung `ShellExecute` can exceed the declared timeout (up to 600 s if the client requests it, and longer if the native call does not return).

### 10. Medium — `execute` size

`ExecuteReq.code` has no maximum length of its own (`crates/jump-mcp/src/main.rs`). rmcp 3.16 drops stdio lines above 16 MB (`DEFAULT_MAX_LINE_LENGTH`). A multi-megabyte script is materialized as a `String` in Rust before entering QuickJS's 128 MB limit. This is local denial of service of the MCP process, not an escape.

### 11. Medium — `jump.type` destroys the clipboard

The default method (`auto` without `delayMs`, and `paste`) writes the text to the clipboard and sends Ctrl+V (`crates/jump-core/src/input.rs`). `restoreClipboard` is `false` if not passed. The previous contents are lost. If another app pastes right afterward, it can paste the agent's text. This is documented in `help.md`; the default is still the unsafe behavior for sensitive data.

### 12. Medium — overlay can be spoofed or hidden

`apply_source_from_client_info` takes `clientInfo.name` (or `title`) from the MCP client and paints it on screen (`crates/jump-mcp/src/main.rs`). `friendly_source_name` (`crates/jump-core/src/overlay.rs`) maps by substring: any name containing `claude`, `cursor`, `codex`, `opencode`, etc. is displayed as that brand. If there is no match, up to 28 characters of the raw name are shown.

A malicious MCP client can label the control as “Claude” or “Windows Update”. `JUMP_OVERLAY=0` / `false` / `off` / `no` disables the indicator completely. The user loses the visual signal that an agent is acting.

### 13. Medium — agent harness destination and secret

`AgentConfig::from_env` (`crates/jump-agent/src/lib.rs`):

- uses `OPENCODE_BASE_URL` as-is, with default `https://opencode.ai/inference/go/openai/v1`;
- does not require an `https` scheme or a specific host;
- searches for `.env` from the cwd upward, up to 8 levels, and **the file wins over environment variables**.

A `.env` planted in a parent directory, or an `http://` URL / different host, causes the API key and screenshots to leave the machine. Reqwest does not pin a certificate beyond the system store.

This does not affect `jump mcp` if nobody calls `jump agent` / `models` / `doctor`.

### 14. Medium — secrets in local artifacts

`jump agent` writes `.jump/runs/run-*/run.json` with the task, the executed JavaScript, and a 600-character preview of each result. With `JUMP_AGENT_DEBUG` it also saves `request-stepN.json`, which includes the screenshots in base64. `.gitignore` ignores `/.jump/`, so it does not enter git; the disk does keep them in plaintext. A `type` or `clipboard.read` inside the script can end up in `run.json`.

`jump doctor` saves `.jump/doctor.jpg` (capture of the primary monitor). `jump repl` saves JPEG/PNG files in `.jump/repl`.

### 15. Low — `powershell.exe` via PATH

`scan_uwp_apps` launches `powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command <fixed script>` (`crates/jump-core/src/apps.rs`). The script does not include user input. If `PATH` is manipulated in the process environment, another binary with that name would be executed. The `Bypass` flag only applies to that fixed script.

### 16. Low — JPEG dimensions and huge screenshots

`encode_jpeg` passes width and height to `jpeg_encoder` as `u16` (`crates/jump-core/src/encode.rs`). With `maxWidth: 0` and a virtual desktop larger than 65535 px on one axis, the value would be truncated. Unlikely on current hardware.

There is no pixel limit before allocating the BGRA/RGB buffer. `monitor: "all"` on multiple 4K monitors allocates a large frame per screenshot (at most 8 attached per `execute`, but each one is encoded in full).

### 17. Low — flows with no size limit

`flows.save` writes the entire code. `flows.list` reads every `.js` file in the directory just to count characters and extract `// @description:`. A huge `.js` file planted in the directory degrades or exhausts process memory in `list` or `read`. `flows.run` also evaluates it inside the 128 MB heap.

## Concurrency

`execute` runs in `spawn_blocking`, but there is no global input mutex. DXGI, the clipboard, and UIA snapshots have their own locks; mouse, keyboard, and `ShellExecute` do not. If the MCP client sends two `execute` calls at once, both calls can inject input in parallel. rmcp serves requests concurrently on the Tokio runtime. The practical effect is cursor and keyboard races, not a sandbox escape.

## Non-MCP surface

| Command | Network | Secrets | Desktop |
|---|---|---|---|
| `jump mcp` | No | Does not use `.env` | Yes, via `execute` |
| `jump repl` | No | No | Yes; saves images in `.jump/repl` |
| `jump agent` | Yes, to `OPENCODE_BASE_URL` | Bearer on every POST | Yes, and forwards screenshots |
| `jump doctor` | Only if there is an API key | Does not print the key | Captures and saves it; counts clipboard characters |
| `jump models` | Yes | Bearer | No |
| `jump apps` / `jump bench` | No | No | `bench` captures and can launch wait scripts; it does not launch apps |

## Verification performed

On `target\release\jump.exe repl` (Dec 21, 2026):

```text
{"std":"undefined","os":"undefined","scriptArgs":"undefined","process":"undefined",
 "require":"undefined","fetch":"undefined","jumpFrozen":true,"host":"undefined",
 "evalType":"function","FunctionType":"function"}
import('std') -> blocked: could not load module 'std'
flows.read('../secret' | '..\\secret' | 'foo/bar' | 'C:/Windows/notepad' | '.hidden') -> reject
```

`eval` and `Function` exist. They remain inside QuickJS: they do not add filesystem or network access. `flows.run` depends on `Function` on purpose.

No real `launch` was attempted, the clipboard was not read, and the app cache was not modified.

## Conclusion

No classic sandbox escape appears: there is no arbitrary disk read from JavaScript, no network from QuickJS, and flow path traversal is blocked. The problem is one of **authorization**. The MCP hands full computer use to any code the client sends to `execute`, and trusts a cache, some flows, and a `clientInfo` that another local process or an injected model can influence.

The risk is high in the user's real session, especially with secrets on screen or in the clipboard, and higher if `jump.exe` runs elevated over files writable by medium integrity.

## Possible mitigations (not applied)

Suggested order, from highest to lowest impact:

1. `launch` policy: allowlist of executables / AUMIDs, reject URLs, UNC paths, arbitrary `shell:` targets, and protocol handlers except for a short list. Treat the `Win+R` / `cmd` keyboard route as the same class of action.
2. Do not return `ValuePattern` from controls with `IsPassword`, or values whose name looks secret, unless an explicit flag is set.
3. `clipboard.read` disabled by default, or metadata only (length, whether there is text). `restoreClipboard: true` by default in `type`.
4. Confirm destructive actions (launching, typing, system shortcuts) or provide an inspection-only mode (`screenshot` / `uia.tree` / `windows` / `state`).
5. App cache: do not launch targets unless they were just resolved from the Start menu, or sign/ACL the cache and do not read it when the process is elevated.
6. Flows: a fixed directory under the user profile, ACLs, a size limit, and do not run them if the file was not written by this process. Do not elevate `jump` with `JUMP_FLOWS_DIR` or a cwd writable by medium integrity.
7. On leaving `run_script` (success, error, or timeout), release modifiers and buttons that this script pressed.
8. Check the deadline inside capture, UIA, and native waits; add pixel and `code` byte limits.
9. Overlay: do not map by substring; show the raw name and a fixed JUMP identifier. Do not treat `JUMP_OVERLAY=0` as invisible to the user without a warning on stderr.
10. `OPENCODE_BASE_URL`: require `https` and, if desired, an allowed host. Do not walk up more than one level when searching for `.env`, or search only next to the binary / in the explicit cwd. Do not write request bodies containing images when `JUMP_AGENT_DEBUG` is not intended for secrets; strip secrets from `run.json`.
11. Do not expose HTTP without strong local authentication (the plan already defers it; it should ship with auth from the first commit).
