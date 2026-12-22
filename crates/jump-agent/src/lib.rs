//! JUMP agent harness: tool-calling loop against OpenCode's OpenAI-compatible API.
//!
//! Uses the same `execute` / `help` / `starting` / `done` contract as the MCP server, but runs
//! in-process for quick testing of computer-use models.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use reqwest::Client;
use serde::Serialize;
use serde_json::{Value, json};

use jump_codemode::{HELP_TEXT, RunOptions, RunOutput, run_script};
use jump_core::{Controller, overlay};

pub const DEFAULT_MODEL: &str = "deepseek-v4.1-flash-fast";
const USER_AGENT: &str = "JUMP-agent/0.1";

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub max_steps: u32,
    pub timeout_ms: Option<u64>,
    /// Maximum number of images (screenshots) to keep in the history sent to the model.
    pub keep_images: usize,
    pub runs_dir: PathBuf,
    pub max_tokens: Option<u32>,
    /// Optional reasoning effort (e.g. "low", "medium", "high"); None = model default.
    pub reasoning_effort: Option<String>,
}

/// Loads `.env` by searching upward from the current directory (like dotenv, without overwriting
/// process variables). Returns the map of values defined in the file.
fn load_dotenv_file() -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(mut dir) = std::env::current_dir() else {
        return map;
    };
    for _ in 0..8 {
        let candidate = dir.join(".env");
        if candidate.is_file() {
            if let Ok(iter) = dotenvy::from_path_iter(&candidate) {
                for item in iter.flatten() {
                    map.insert(item.0, item.1);
                }
            }
            break;
        }
        if !dir.pop() {
            break;
        }
    }
    map
}

/// Reads project configuration: first `.env` (it takes precedence over the inherited environment,
/// which may bring another OPENCODE_API_KEY from another harness), then environment variables.
/// Keys: OPENCODE_BASE_URL, OPENCODE_API_KEY, JUMP_AGENT_MODEL (default `deepseek-v4.1-flash-fast`).
pub fn config_value(file_map: &HashMap<String, String>, key: &str) -> Option<String> {
    file_map
        .get(key)
        .cloned()
        .or_else(|| std::env::var(key).ok())
        .filter(|v| !v.trim().is_empty())
}

impl AgentConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let file_map = load_dotenv_file();
        let base_url = config_value(&file_map, "OPENCODE_BASE_URL")
            .unwrap_or_else(|| "https://opencode.ai/inference/go/openai/v1".to_string());
        let api_key = config_value(&file_map, "OPENCODE_API_KEY").ok_or_else(|| {
            anyhow::anyhow!("OPENCODE_API_KEY is not set (create .env, see .env.example)")
        })?;
        let model = config_value(&file_map, "JUMP_AGENT_MODEL")
            .unwrap_or_else(|| DEFAULT_MODEL.to_string());
        let reasoning_effort = config_value(&file_map, "JUMP_AGENT_REASONING");
        Ok(Self {
            base_url,
            api_key,
            model,
            max_steps: 15,
            timeout_ms: None,
            keep_images: 2,
            runs_dir: PathBuf::from(".jump/runs"),
            max_tokens: None,
            reasoning_effort,
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentResult {
    pub ok: bool,
    pub final_text: String,
    pub model: String,
    pub steps: u32,
    pub tool_calls: u32,
    pub llm_ms: f64,
    pub tool_ms: f64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cost_usd: f64,
    pub run_dir: Option<String>,
    pub run_log: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct StepLog {
    step: u32,
    tool: String,
    code: Option<String>,
    timeout_ms: Option<u64>,
    model_ms: f64,
    tool_ms: f64,
    ok: bool,
    text_chars: usize,
    images: Vec<String>,
    error: Option<String>,
    output_preview: Option<String>,
    prompt_tokens: u64,
    completion_tokens: u64,
    finish_reason: Option<String>,
}

#[derive(Debug, Serialize)]
struct RunLog {
    task: String,
    model: String,
    base_url: String,
    ok: bool,
    final_text: String,
    steps: Vec<StepLog>,
    llm_ms: f64,
    tool_ms: f64,
    prompt_tokens: u64,
    completion_tokens: u64,
    cost_usd: f64,
}

fn system_prompt() -> String {
    r#"You are JUMP, an autonomous computer-use agent controlling a real Windows 11 desktop through the `execute` tool (CodeMode).

How it works:
- `execute({ code, timeoutMs? })` runs JavaScript in a sandbox with a global `jump` API. Top-level `await` works. Return a string (or JSON value) at the end.
- A single tool result can contain text plus screenshots attached by calling `await jump.screenshot()`. Screenshots appear to you as images in the tool result.
- `help` is a separate tool returning the full API reference; inside an `execute` script you can also call `jump.help()` (returns a Promise<string>) or `help()`. Use it if unsure about a signature or option.
- `starting` and `done` are separate lifecycle tools. Call `starting` once before your first desktop operation and call `done` when you finish (or abort/return control). `starting` keeps JUMP's on-screen indicator and Pause/Emergency stop controls visible between calls while you think; `done` releases the hold promptly. They are optional (execute works without them), and emergency stop clears the hold until manual reactivation.

Critical rules:
0. Lifecycle: for multi-call desktop work, call the `starting` tool before the first `execute` call and call the `done` tool when done, before your final response (including when a task fails or is aborted). Do not use `done` until you are actually returning control.
1. Batch a COMPLETE flow into ONE execute call: launch -> waitForWindow -> inspect/fill/submit -> waitForWindow/observe -> verify. Every extra model turn costs seconds; never call execute once per action.
2. Prefer text over pixels. For accessible apps (Win32, WinForms, WPF, UWP, Electron) call `jump.uia.tree({window?, role?, name?, interactiveOnly?, includeText?})` to discover inputs/buttons as text: `{id, role:"edit"|"button"|"combobox"|"text"|..., name, value?, rect}` (duplicates/chrome are filtered out automatically). Act with `jump.uia.setValue(id, text)`, `jump.uia.click(id)`, `jump.uia.invoke(id)`, or high-level `jump.uia.fill(label, text)` (label -> nearest field), `jump.uia.clickText("Guardar")`, `jump.uia.find({role:"button", name:"Aceptar"})`. Ids belong to the last tree/query call: after the UI changes (login, new dialog, tab) call `jump.uia.tree()` again on the new window. If UIA is unhelpful for a custom-drawn app, fall back to screenshots.
3. Screenshots are expensive; capture ONLY what you need: `jump.screenshot({window: id | "title" | /regex/})` captures just that window, and `{window, region:{x,y,width,height}}` captures a sub-area relative to it. Full monitor/desktop shots are a last resort. Attach at most what you must look at (max 8 per call); old screenshots are dropped from history. While active, the on-screen indicator outline highlights only the window/region being captured on a region/window capture.
4. Coordinates for jump.click/move/drag/scroll are pixels of a screenshot attached earlier in the SAME execute call; with `screenshot({window})` they map to that window's rectangle. Every execute starts with no click space; otherwise pass {screen:true} to use physical pixels (rects from windows()/uia.tree()).
5. Prefer waiting on conditions over fixed sleeps: `jump.launch(app, {waitForWindow})` combines launch+wait; `jump.waitForElement({window, role?, name?, timeoutMs})`, `jump.waitForValue({window, role?, name?, equals|contains, timeoutMs})`, `jump.waitForWindow(selector)`, `jump.waitForWindowClosed(selector)`, `jump.waitForFocus(selector)`. After an action that should change the UI use `await jump.actAndVerify(async () => { ...action... }, { expect: "change" | "element" | "value" | "window" | "windowClosed" | "focus", window?, region?, role?, name?, equals?, timeoutMs: 4000, retries?: 0 })` (marks, acts, waits for the condition, optionally retries the action) or `jump.observe(action, {timeoutMs})`. Plain `waitForChange()` only sees changes after it is called; use `wait(120-250)` only if an animation must settle before a verifying screenshot.
5b. Reusable recipes: save a parameterized flow with `jump.flows.save(name, "// body using args and jump.*", {description})`; list/run with `jump.flows.list()` / `jump.flows.run(name, args)`. Check existing flows before re-discovering a repetitive multi-step task.
6. The desktop UI is in Spanish; app titles/names may be in Spanish (e.g. "Bloc de notas", "Calculadora", "Configuración", "Paint"). `jump.apps()` and `jump.launch()` accept English and Spanish aliases (launch("notepad") works). Notepad restores previous tabs: if its content is not a clean document, open a new window/tab first.
7. Focus the target window before keyboard input. `jump.type(text)` pastes via clipboard by default (fast and exact); if a field rejects paste use `{method:"unicode"}` (types character by character with delayMs 12).
8. SPANISH SHORTCUTS: this Windows is localized to Spanish. Classic Microsoft apps (Notepad, WordPad, Office, some Win32 apps) use shortcuts derived from the Spanish menu labels, NOT the English ones: in Spanish Notepad Ctrl+A = Abrir (opens the file dialog!), Ctrl+E = Seleccionar todo, Ctrl+G = Guardar, Ctrl+B = Buscar; Ctrl+C/V/X/Z/Y/N behave normally. Browsers (Chrome/Edge), VS Code and Electron apps usually keep the standard shortcuts. If a shortcut causes something unexpected, take a screenshot and adapt.
9. Return a concise summary string at the end of each script. Never ask the user questions; work autonomously. When the task is done, reply with a short final answer and no tool call.
10. If an action fails, read the error and adapt (e.g. window not found -> launch then waitForWindow; click blocked -> focus first).

Quick API reference (use help() for full details):
- jump.screenshot({window?, monitor?, region?, quality?, maxWidth?, attach?}) -> {width, height, screen, window, backend, ...}; region is relative to window when window is given
- jump.uia.tree({window?, role?, name?, value?, interactiveOnly?, includeText?, enabled?, focused?, maxElements?}) -> {window, count, elements}; jump.uia.query(opts) / jump.uia.find(target); jump.uia.setValue(id, text, {pattern?}); jump.uia.click(id); jump.uia.invoke(id, {pattern?}); jump.uia.fill(label, text, {window?}); jump.uia.clickText(text, {window?, role?, exact?, index?})
- jump.click(x, y, {button?, count?, modifiers?, screen?}); jump.move(x, y, opts); jump.drag(from, to, opts); jump.scroll(x, y, dy, dx, opts)
- jump.press("ctrl+shift+t"); jump.type("text", {method?, delayMs?}); jump.keyDown(key); jump.keyUp(key)
- jump.windows() / jump.windows("text") / jump.windows({app?, title?, any?, id?}) -> [WindowInfo]; jump.focus(id | "app or title" | {app, title, any, id}); jump.launch(app, {args?, cwd?, waitForWindow?, timeoutMs?})
- jump.waitForWindow(selector, {timeoutMs?, pollMs?}); jump.waitForWindowClosed(selector); jump.waitForFocus(selector); jump.waitForElement(target, opts); jump.waitForValue(target, value, opts); jump.actAndVerify(actionFn, {expect?, ...}); jump.observe(actionFn, opts) / jump.mark() + jump.waitForChange({since, timeoutMs?}); jump.wait(ms)
- jump.flows.list() / jump.flows.save(name, code, {description}) / jump.flows.run(name, args) / jump.flows.read(name) / jump.flows.remove(name)
- jump.apps(query?) -> {apps, count, total}; jump.state(); jump.monitors(); jump.clipboard.read(); jump.clipboard.write(text)
- MCP lifecycle tools (same names via MCP): starting() -> hold overlay/controls between calls; done() -> release hold and return control
"#.to_string()
}

fn tools_json() -> Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "execute",
                "description": "Run JavaScript in the JUMP CodeMode sandbox (QuickJS) with the global `jump` API to control a real Windows desktop. Top-level await works. Return a concise string at the end. Screenshots attached with jump.screenshot() are included as images in the tool result.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "code": {
                            "type": "string",
                            "description": "JavaScript code using jump.* (e.g. await jump.screenshot(); await jump.click(640, 360); return 'clicked';)."
                        },
                        "timeoutMs": {
                            "type": "integer",
                            "description": "Optional timeout in milliseconds (default 30000, max 600000)."
                        }
                    },
                    "required": ["code"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "help",
                "description": "Return the full JUMP `jump.*` CodeMode API reference (signatures, options, examples).",
                "parameters": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "starting",
                "description": "Start an explicit JUMP activity hold before desktop work. Keeps the on-screen indicator and Pause/Emergency stop controls visible between execute calls (including while thinking) until done. Optional; fails while emergency stop is active. Call once before the first desktop action.",
                "parameters": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "done",
                "description": "End the explicit JUMP activity hold started by `starting` and return control to the user. Releases the on-screen indicator promptly when no execute batch is active. Call when the task finishes, fails, or is aborted; safe/idempotent even if starting was not called or emergency stop cleared the hold.",
                "parameters": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            }
        }
    ])
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 1000.0 * 10.0).round() / 10.0
}

fn print_line(cfg: &AgentConfig, s: &str) {
    let _ = cfg;
    println!("{s}");
}

struct RunCtx {
    run_dir: PathBuf,
    step_logs: Vec<StepLog>,
    image_counter: usize,
    tool_calls: u32,
    llm_steps: u32,
    llm_ms: f64,
    tool_ms: f64,
    prompt_tokens: u64,
    completion_tokens: u64,
    cost_usd: f64,
}

impl RunCtx {
    fn save_image(
        &mut self,
        step: u32,
        img_index: usize,
        mime: &str,
        data_b64: &str,
    ) -> Option<String> {
        let ext = if mime.contains("png") { "png" } else { "jpg" };
        let _ = std::fs::create_dir_all(&self.run_dir);
        self.image_counter += 1;
        let name = format!(
            "step{step:02}_img{}_{}.{}",
            img_index + 1,
            self.image_counter,
            ext
        );
        let path = self.run_dir.join(&name);
        let bytes = B64.decode(data_b64).ok()?;
        std::fs::write(&path, bytes).ok()?;
        Some(path.to_string_lossy().to_string())
    }
}

/// Runs a computer-use task with the configured model and returns the result + metrics.
pub async fn run_task(
    controller: Arc<Controller>,
    task: &str,
    cfg: AgentConfig,
) -> anyhow::Result<AgentResult> {
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(300))
        .build()?;
    let url = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));
    let session_id = format!("jump-agent-{}-{}", std::process::id(), now_secs());

    let mut messages: Vec<Value> = vec![
        json!({ "role": "system", "content": system_prompt() }),
        json!({ "role": "user", "content": task }),
    ];
    let tools = tools_json();

    let run_id = format!("run-{}-{}", now_secs(), std::process::id());
    let mut rctx = RunCtx {
        run_dir: cfg.runs_dir.join(&run_id),
        step_logs: Vec::new(),
        image_counter: 0,
        tool_calls: 0,
        llm_steps: 0,
        llm_ms: 0.0,
        tool_ms: 0.0,
        prompt_tokens: 0,
        completion_tokens: 0,
        cost_usd: 0.0,
    };

    let mut final_text = String::new();
    let mut ok = false;
    let mut api_error: Option<String> = None;

    struct AgentHoldGuard {
        id: u64,
        active: bool,
    }
    impl AgentHoldGuard {
        fn release(&mut self) {
            if self.active {
                overlay::end_hold(self.id);
                self.active = false;
            }
        }
    }
    impl Drop for AgentHoldGuard {
        fn drop(&mut self) {
            self.release();
        }
    }
    let hold_id = overlay::new_holder_id();
    let mut hold_guard = AgentHoldGuard {
        id: hold_id,
        active: false,
    };

    for step in 1..=cfg.max_steps {
        // --- Model call ---
        let mut body = json!({
            "model": cfg.model,
            "messages": messages,
            "tools": tools,
            "tool_choice": "auto",
            "stream": false
        });
        if let Some(mt) = cfg.max_tokens {
            body["max_tokens"] = json!(mt);
        }
        if let Some(re) = &cfg.reasoning_effort {
            body["reasoning_effort"] = json!(re);
        }
        if std::env::var("JUMP_AGENT_DEBUG").is_ok() {
            let _ = std::fs::create_dir_all(&rctx.run_dir);
            let _ = std::fs::write(
                rctx.run_dir.join(format!("request-step{step}.json")),
                serde_json::to_string_pretty(&body).unwrap_or_default(),
            );
        }

        let t_llm = Instant::now();
        let request = client
            .post(&url)
            .header("Authorization", format!("Bearer {}", cfg.api_key))
            .header("x-opencode-session", &session_id)
            .header("User-Agent", USER_AGENT)
            .header("Content-Type", "application/json")
            .json(&body)
            .build();
        let request = match request {
            Ok(r) => r,
            Err(e) => {
                api_error = Some(format!("HTTP request build failed: {e}"));
                break;
            }
        };
        let debug = std::env::var("JUMP_AGENT_DEBUG").is_ok();
        if debug {
            let mut safe = request.headers().clone();
            safe.insert("authorization", "Bearer ***".parse().unwrap());
            eprintln!("[debug] request headers: {:?}", safe);
        }
        let response = match client.execute(request).await {
            Ok(r) => r,
            Err(e) => {
                api_error = Some(format!("HTTP request failed: {e}"));
                break;
            }
        };
        let status = response.status();
        if debug {
            eprintln!(
                "[debug] response {} headers: {:?}",
                status.as_u16(),
                response.headers()
            );
        }
        let raw = response.text().await.unwrap_or_default();
        let llm_elapsed = ms(t_llm.elapsed());
        rctx.llm_ms += llm_elapsed;
        rctx.llm_steps += 1;

        if !status.is_success() {
            api_error = Some(format!(
                "API HTTP {}: {}",
                status.as_u16(),
                raw.chars().take(600).collect::<String>()
            ));
            print_line(
                &cfg,
                &format!(
                    "step {step} | ERROR API {status}: {}",
                    raw.chars().take(300).collect::<String>()
                ),
            );
            break;
        }
        let parsed: Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(e) => {
                api_error = Some(format!(
                    "Invalid JSON from API: {e}: {}",
                    raw.chars().take(300).collect::<String>()
                ));
                break;
            }
        };

        let usage = parsed.get("usage").cloned().unwrap_or(Value::Null);
        let prompt_tokens = usage
            .get("prompt_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let completion_tokens = usage
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        rctx.prompt_tokens += prompt_tokens;
        rctx.completion_tokens += completion_tokens;
        let direct_cost = usage.get("cost").and_then(Value::as_f64).unwrap_or(0.0);
        let list_cost = usage
            .pointer("/opencode/list_cost")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        // On the Go plan, `cost` is 0 and the informational value is in `opencode.list_cost`.
        rctx.cost_usd += if direct_cost > 0.0 {
            direct_cost
        } else {
            list_cost
        };

        let choice = parsed
            .get("choices")
            .and_then(|c| c.get(0))
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "API response without choices: {}",
                    raw.chars().take(300).collect::<String>()
                )
            })?;
        let finish_reason = choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .map(|s| s.to_string());
        let message = choice.get("message").cloned().unwrap_or(Value::Null);
        let content = message
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let tool_calls = message
            .get("tool_calls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        if tool_calls.is_empty() {
            // Model's final response.
            final_text = content.trim().to_string();
            ok = api_error.is_none() && finish_reason.as_deref() != Some("length");
            if !ok && final_text.is_empty() {
                final_text = format!(
                    "The model finished without a final response (finish_reason={:?}).",
                    finish_reason
                );
            }
            print_line(
                &cfg,
                &format!(
                    "step {step} | LLM {:.0}ms | final | tokens {}→{} | {}",
                    llm_elapsed,
                    prompt_tokens,
                    completion_tokens,
                    if ok { "ok" } else { "INCOMPLETE" }
                ),
            );
            break;
        }

        // Save the assistant message (without reasoning_content) with its tool_calls.
        let mut assistant_msg = json!({
            "role": "assistant",
            "content": if content.is_empty() { Value::Null } else { Value::String(content.clone()) },
            "tool_calls": tool_calls
        });
        if let Some(reasoning) = message.get("reasoning_content").and_then(Value::as_str) {
            // Some providers expect reasoning_content back in the same turn; include it if it was provided.
            if !reasoning.is_empty() {
                assistant_msg["reasoning_content"] = Value::String(reasoning.to_string());
            }
        }
        messages.push(assistant_msg);

        // --- Run each tool call ---
        for (call_idx, tc) in tool_calls.iter().enumerate() {
            let call_id = tc
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let fn_name = tc
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let raw_args = tc
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            let args: Value = serde_json::from_str(raw_args).unwrap_or(Value::Null);
            rctx.tool_calls += 1;

            let (tool_text, mut image_parts, step_log_partial) = match fn_name.as_str() {
                "execute" => {
                    let code = args
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let timeout_ms = args.get("timeoutMs").and_then(Value::as_u64);
                    let opts = RunOptions::with_timeout_ms(timeout_ms.or(cfg.timeout_ms));
                    let t_tool = Instant::now();
                    let controller_clone = controller.clone();
                    let run: RunOutput = tokio::task::spawn_blocking(move || {
                        run_script(controller_clone, code, opts)
                    })
                    .await?;
                    let tool_elapsed = ms(t_tool.elapsed());
                    rctx.tool_ms += tool_elapsed;

                    let mut parts: Vec<Value> = Vec::new();
                    let mut saved_files: Vec<String> = Vec::new();
                    for (i, img) in run.images.iter().enumerate() {
                        if let Some(p) =
                            rctx.save_image(step, call_idx * 10 + i, img.mime, &img.data)
                        {
                            saved_files.push(p);
                        }
                        parts.push(json!({
                            "type": "image_url",
                            "image_url": { "url": format!("data:{};base64,{}", img.mime, img.data) }
                        }));
                    }
                    print_line(
                        &cfg,
                        &format!(
                            "step {step} | LLM {:.0}ms | execute {:.0}ms | {} | {} img | {} chars | tokens {}→{}",
                            llm_elapsed,
                            tool_elapsed,
                            if run.ok { "ok" } else { "ERROR" },
                            run.images.len(),
                            run.text.chars().count(),
                            prompt_tokens,
                            completion_tokens
                        ),
                    );
                    if !run.ok {
                        if let Some(err) = &run.error {
                            print_line(
                                &cfg,
                                &format!("         error: {}", err.lines().next().unwrap_or("")),
                            );
                        }
                    }
                    let log = StepLog {
                        step,
                        tool: "execute".to_string(),
                        code: Some(
                            args.get("code")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                        ),
                        timeout_ms: timeout_ms.or(cfg.timeout_ms),
                        model_ms: llm_elapsed,
                        tool_ms: tool_elapsed,
                        ok: run.ok,
                        text_chars: run.text.chars().count(),
                        images: saved_files,
                        error: run.error.clone(),
                        output_preview: Some(run.text.chars().take(600).collect()),
                        prompt_tokens,
                        completion_tokens,
                        finish_reason: finish_reason.clone(),
                    };
                    (run.text.clone(), parts, Some(log))
                }
                "help" => {
                    let text = HELP_TEXT.to_string();
                    print_line(
                        &cfg,
                        &format!(
                            "step {step} | LLM {:.0}ms | help | {} chars | tokens {}→{}",
                            llm_elapsed,
                            text.chars().count(),
                            prompt_tokens,
                            completion_tokens
                        ),
                    );
                    let log = StepLog {
                        step,
                        tool: "help".to_string(),
                        code: None,
                        timeout_ms: None,
                        model_ms: llm_elapsed,
                        tool_ms: 0.0,
                        ok: true,
                        text_chars: text.chars().count(),
                        images: Vec::new(),
                        error: None,
                        output_preview: Some(text.chars().take(600).collect()),
                        prompt_tokens,
                        completion_tokens,
                        finish_reason: finish_reason.clone(),
                    };
                    (text, Vec::new(), Some(log))
                }
                "starting" => {
                    let (text, tool_ok) = if overlay::begin_hold(hold_id) {
                        hold_guard.active = true;
                        (
                            "OK: JUMP starting acknowledged; on-screen indicator and safety controls held until done."
                                .to_string(),
                            true,
                        )
                    } else {
                        hold_guard.active = false;
                        (
                            "ERROR: JUMP activity cannot start while emergency stop is active (or shared control state is unavailable); click Reactivate manually before starting again"
                                .to_string(),
                            false,
                        )
                    };
                    print_line(
                        &cfg,
                        &format!(
                            "step {step} | LLM {:.0}ms | starting | {} | {} chars | tokens {}>{}",
                            llm_elapsed,
                            if tool_ok { "ok" } else { "ERROR" },
                            text.chars().count(),
                            prompt_tokens,
                            completion_tokens
                        ),
                    );
                    let log = StepLog {
                        step,
                        tool: "starting".to_string(),
                        code: None,
                        timeout_ms: None,
                        model_ms: llm_elapsed,
                        tool_ms: 0.0,
                        ok: tool_ok,
                        text_chars: text.chars().count(),
                        images: Vec::new(),
                        error: if tool_ok { None } else { Some(text.clone()) },
                        output_preview: Some(text.chars().take(600).collect()),
                        prompt_tokens,
                        completion_tokens,
                        finish_reason: finish_reason.clone(),
                    };
                    (text, Vec::new(), Some(log))
                }
                "done" => {
                    hold_guard.release();
                    overlay::end_hold(hold_id);
                    let text = "OK: JUMP done acknowledged; on-screen indicator released and control returned."
                        .to_string();
                    print_line(
                        &cfg,
                        &format!(
                            "step {step} | LLM {:.0}ms | done | {} chars | tokens {}>{}",
                            llm_elapsed,
                            text.chars().count(),
                            prompt_tokens,
                            completion_tokens
                        ),
                    );
                    let log = StepLog {
                        step,
                        tool: "done".to_string(),
                        code: None,
                        timeout_ms: None,
                        model_ms: llm_elapsed,
                        tool_ms: 0.0,
                        ok: true,
                        text_chars: text.chars().count(),
                        images: Vec::new(),
                        error: None,
                        output_preview: Some(text.chars().take(600).collect()),
                        prompt_tokens,
                        completion_tokens,
                        finish_reason: finish_reason.clone(),
                    };
                    (text, Vec::new(), Some(log))
                }
                other => {
                    let text = format!(
                        "Unknown tool {other:?}. Available tools: execute, help, starting, done."
                    );
                    print_line(&cfg, &format!("step {step} | unknown tool {other:?}"));
                    let log = StepLog {
                        step,
                        tool: other.to_string(),
                        code: None,
                        timeout_ms: None,
                        model_ms: llm_elapsed,
                        tool_ms: 0.0,
                        ok: false,
                        text_chars: text.chars().count(),
                        images: Vec::new(),
                        error: Some(text.clone()),
                        output_preview: None,
                        prompt_tokens,
                        completion_tokens,
                        finish_reason: finish_reason.clone(),
                    };
                    (text, Vec::new(), Some(log))
                }
            };

            if let Some(log) = step_log_partial {
                rctx.step_logs.push(log);
            }

            // Build `tool` message: text + inline images (format verified with OpenCode).
            let tool_content: Value = if image_parts.is_empty() {
                Value::String(tool_text)
            } else {
                let mut parts = vec![json!({ "type": "text", "text": tool_text })];
                parts.append(&mut image_parts);
                Value::Array(parts)
            };
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": tool_content
            }));
        }

        // Keep only the last `keep_images` screenshots in the history.
        prune_images(&mut messages, cfg.keep_images);

        if step == cfg.max_steps {
            final_text = format!(
                "Reached the limit of {} steps without a final response from the model.",
                cfg.max_steps
            );
            print_line(&cfg, &format!("step {step} | max steps reached"));
        }
    }

    if let Some(err) = &api_error {
        final_text = format!("API error: {err}");
        ok = false;
    }
    if final_text.is_empty() && ok {
        ok = false;
        final_text = "The model did not produce a final response.".to_string();
    }

    // Save the run log (without image base64).
    let log = RunLog {
        task: task.to_string(),
        model: cfg.model.clone(),
        base_url: cfg.base_url.clone(),
        ok,
        final_text: final_text.clone(),
        steps: rctx.step_logs.clone(),
        llm_ms: (rctx.llm_ms * 10.0).round() / 10.0,
        tool_ms: (rctx.tool_ms * 10.0).round() / 10.0,
        prompt_tokens: rctx.prompt_tokens,
        completion_tokens: rctx.completion_tokens,
        cost_usd: rctx.cost_usd,
    };
    let _ = std::fs::create_dir_all(&rctx.run_dir);
    let log_path = rctx.run_dir.join("run.json");
    let _ = std::fs::write(
        &log_path,
        serde_json::to_string_pretty(&log).unwrap_or_default(),
    );

    Ok(AgentResult {
        ok,
        final_text,
        model: cfg.model.clone(),
        steps: rctx.llm_steps,
        tool_calls: rctx.tool_calls,
        llm_ms: (rctx.llm_ms * 10.0).round() / 10.0,
        tool_ms: (rctx.tool_ms * 10.0).round() / 10.0,
        prompt_tokens: rctx.prompt_tokens,
        completion_tokens: rctx.completion_tokens,
        cost_usd: rctx.cost_usd,
        run_dir: Some(rctx.run_dir.to_string_lossy().to_string()),
        run_log: Some(log_path.to_string_lossy().to_string()),
    })
}

/// Replaces the oldest images in the history with a text note.
fn prune_images(messages: &mut [Value], keep_images: usize) {
    let mut slots: Vec<(usize, usize)> = Vec::new();
    for (mi, m) in messages.iter().enumerate() {
        if let Some(parts) = m.get("content").and_then(Value::as_array) {
            for (pi, p) in parts.iter().enumerate() {
                if p.get("type").and_then(Value::as_str) == Some("image_url") {
                    slots.push((mi, pi));
                }
            }
        }
    }
    if slots.len() <= keep_images {
        return;
    }
    let remove_count = slots.len() - keep_images;
    let to_remove: HashSet<(usize, usize)> = slots.into_iter().take(remove_count).collect();

    for (mi, m) in messages.iter_mut().enumerate() {
        let Some(parts) = m.get("content").and_then(Value::as_array).cloned() else {
            continue;
        };
        let mut removed_any = false;
        let mut new_parts: Vec<Value> = Vec::with_capacity(parts.len());
        for (pi, p) in parts.iter().enumerate() {
            let is_image = p.get("type").and_then(Value::as_str) == Some("image_url");
            if is_image && to_remove.contains(&(mi, pi)) {
                removed_any = true;
                continue;
            }
            new_parts.push(p.clone());
        }
        if removed_any {
            new_parts.push(json!({
                "type": "text",
                "text": "[Previous screenshot omitted to save context; use the most recent screenshot.]"
            }));
            m["content"] = Value::Array(new_parts);
        }
    }
}

/// Lists models available at the endpoint (GET /models) using the `.env` key.
pub async fn list_models(base_url: &str, api_key: &str) -> anyhow::Result<Vec<String>> {
    let client = Client::builder().timeout(Duration::from_secs(30)).build()?;
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let resp = client
        .get(&url)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("User-Agent", USER_AGENT)
        .send()
        .await?;
    if !resp.status().is_success() {
        anyhow::bail!("GET /models -> HTTP {}", resp.status().as_u16());
    }
    let v: Value = resp.json().await?;
    let mut ids: Vec<String> = v
        .get("data")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id").and_then(Value::as_str).map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    Ok(ids)
}
