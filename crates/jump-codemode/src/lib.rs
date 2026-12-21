//! JUMP CodeMode runtime: runs JavaScript in QuickJS (sandbox) with the global `jump.*` API.
//!
//! `jump.*` calls are synchronous under the hood (they block the execution thread, which runs in
//! `spawn_blocking`), but the exposed API is `async` so `await jump.click(...)` works
//! naturally in the code written by models.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use rquickjs::promise::MaybePromise;
use rquickjs::{CatchResultExt, CaughtError, Context, Ctx, Function, Runtime};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use jump_core::{
    ClickOpts, Controller, DragOpts, InputOwnership, LaunchOpts, MoveOpts, PressOpts, ScreenMark,
    ScreenshotOpts, TypeOpts, UiaFilter, WaitChangeOpts, WindowInfo, WindowSelector, overlay,
};

pub const HELP_TEXT: &str = include_str!("help.md");
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
pub const DEFAULT_MAX_IMAGES: usize = 8;

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub timeout_ms: u64,
    pub max_images: usize,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            timeout_ms: DEFAULT_TIMEOUT_MS,
            max_images: DEFAULT_MAX_IMAGES,
        }
    }
}

impl RunOptions {
    pub fn with_timeout_ms(timeout_ms: Option<u64>) -> Self {
        let mut o = Self::default();
        if let Some(ms) = timeout_ms {
            o.timeout_ms = ms.clamp(100, 600_000);
        }
        o
    }
}

/// Image attached to the result (JPEG in base64).
#[derive(Debug, Clone)]
pub struct ImageOut {
    pub mime: &'static str,
    pub data: String,
}

#[derive(Debug, Clone, Default)]
pub struct RunTimings {
    pub total_ms: f64,
    pub screenshots: u32,
    pub screenshots_ms: f64,
    pub host_calls: u32,
}

/// Result of running a CodeMode script.
#[derive(Debug, Clone)]
pub struct RunOutput {
    pub ok: bool,
    /// Main text for the model: result + logs (or ERROR + logs).
    pub text: String,
    pub result_text: String,
    pub logs: Vec<String>,
    pub images: Vec<ImageOut>,
    pub error: Option<String>,
    pub timings: RunTimings,
}

impl RunOutput {
    pub fn to_structured(&self) -> Value {
        json!({
            "ok": self.ok,
            "result": if self.ok { Value::String(self.result_text.clone()) } else { Value::Null },
            "error": self.error,
            "logs": self.logs,
            "images": self.images.len(),
            "timings": {
                "totalMs": (self.timings.total_ms * 100.0).round() / 100.0,
                "screenshots": self.timings.screenshots,
                "screenshotsMs": (self.timings.screenshots_ms * 100.0).round() / 100.0,
                "hostCalls": self.timings.host_calls,
            }
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct CoordSpace {
    src_x: i32,
    src_y: i32,
    src_w: u32,
    src_h: u32,
    img_w: u32,
    img_h: u32,
}

impl CoordSpace {
    fn map(&self, x: f64, y: f64) -> (i32, i32) {
        let sx = self.src_x as f64 + x * (self.src_w as f64 / self.img_w.max(1) as f64);
        let sy = self.src_y as f64 + y * (self.src_h as f64 / self.img_h.max(1) as f64);
        (sx.round() as i32, sy.round() as i32)
    }
}

struct HostState {
    images: Vec<ImageOut>,
    logs: Vec<String>,
    coord_space: Option<CoordSpace>,
    marks: Vec<ScreenMark>,
    /// Last window inspected with jump.uia.tree() (for click/invoke/setValue by id).
    uia_window: Option<i64>,
    host_calls: u32,
    screenshots: u32,
    screenshots_ms: f64,
    max_images: usize,
    /// Explicit keyDown/keyUp inputs successfully held by this execute.
    inputs: InputOwnership,
}

impl HostState {
    fn new(max_images: usize, inputs: InputOwnership) -> Self {
        Self {
            images: Vec::new(),
            logs: Vec::new(),
            coord_space: None,
            marks: Vec::new(),
            uia_window: None,
            host_calls: 0,
            screenshots: 0,
            screenshots_ms: 0.0,
            max_images,
            inputs,
        }
    }
}

const PRELUDE: &str = include_str!("prelude.js");

const USER_FILENAME: &str = "jump_code.js";

struct TimeoutCtx {
    stopped: Arc<AtomicBool>,
    timed_out: Arc<AtomicBool>,
    deadline: Instant,
    timeout_ms: u64,
}

impl TimeoutCtx {
    fn timeout_error(&self) -> String {
        format!("script timed out after {} ms", self.timeout_ms)
    }
}

/// Runs a CodeMode script synchronously on the current thread.
/// Never panics due to script errors: it returns them in `RunOutput`.
pub fn run_script(controller: Arc<Controller>, code: String, opts: RunOptions) -> RunOutput {
    let started = Instant::now();
    // Indicator overlay: visible during the entire run and during the subsequent grace period.
    overlay::begin_activity();
    struct OverlayActivityGuard;
    impl Drop for OverlayActivityGuard {
        fn drop(&mut self) {
            overlay::end_activity();
        }
    }
    let _overlay_activity_guard = OverlayActivityGuard;
    let timeout_ms = opts.timeout_ms.clamp(100, 600_000);
    let deadline = started + Duration::from_millis(timeout_ms);

    let stopped = Arc::new(AtomicBool::new(false));
    let timed_out = Arc::new(AtomicBool::new(false));
    let tctx = TimeoutCtx {
        stopped: stopped.clone(),
        timed_out: timed_out.clone(),
        deadline,
        timeout_ms,
    };

    let inputs = InputOwnership::new();
    struct InputCleanupGuard(InputOwnership);
    impl Drop for InputCleanupGuard {
        fn drop(&mut self) {
            self.0.release_all();
        }
    }
    // Safety net: release owned inputs even on early returns or unwinding.
    let _input_cleanup_guard = InputCleanupGuard(inputs.clone());
    let state = Rc::new(RefCell::new(HostState::new(
        opts.max_images,
        inputs.clone(),
    )));
    let rt = match Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            return failed_output(
                format!("failed to initialize QuickJS runtime: {e}"),
                &state,
                started,
            );
        }
    };
    rt.set_memory_limit(128 * 1024 * 1024);
    rt.set_max_stack_size(1024 * 1024);
    {
        let ih_stopped = stopped.clone();
        let ih_timed_out = timed_out.clone();
        rt.set_interrupt_handler(Some(Box::new(move || {
            if Instant::now() >= deadline {
                ih_timed_out.store(true, Ordering::Relaxed);
                ih_stopped.store(true, Ordering::Relaxed);
                true
            } else {
                false
            }
        })));
    }

    let ctx = match Context::full(&rt) {
        Ok(ctx) => ctx,
        Err(e) => {
            return failed_output(
                format!("failed to initialize QuickJS context: {e}"),
                &state,
                started,
            );
        }
    };

    let run_result: Result<String, String> =
        ctx.with(|ctx| run_in_context(ctx, &controller, &code, &state, &tctx));
    // Best-effort cleanup on success, script error, or timeout.
    inputs.release_all();

    let total_ms = started.elapsed().as_secs_f64() * 1000.0;
    let timed_out_flag = timed_out.load(Ordering::Relaxed);
    let st = state.borrow();
    let timings = RunTimings {
        total_ms,
        screenshots: st.screenshots,
        screenshots_ms: st.screenshots_ms,
        host_calls: st.host_calls,
    };
    let logs: Vec<String> = st.logs.clone();
    let images: Vec<ImageOut> = st.images.clone();

    match run_result {
        Ok(result_json) => {
            if timed_out_flag {
                return failure_output(tctx.timeout_error(), logs, images, timings);
            }
            let parsed: Value = serde_json::from_str(&result_json).unwrap_or(Value::Null);
            let result_text = parsed
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mut text_parts: Vec<String> = Vec::new();
            if !result_text.trim().is_empty() {
                text_parts.push(truncate(&result_text, 16_000));
            }
            if !logs.is_empty() {
                text_parts.push(format!("[console]\n{}", truncate(&logs.join("\n"), 8_000)));
            }
            if text_parts.is_empty() {
                if images.is_empty() {
                    text_parts.push("(no output)".to_string());
                } else {
                    text_parts.push(format!(
                        "OK ({} screenshot{} attached)",
                        images.len(),
                        if images.len() == 1 { "" } else { "s" }
                    ));
                }
            }
            RunOutput {
                ok: true,
                text: text_parts.join("\n\n"),
                result_text,
                logs,
                images,
                error: None,
                timings,
            }
        }
        Err(err) => {
            let err = if timed_out_flag {
                tctx.timeout_error()
            } else {
                err
            };
            failure_output(err, logs, images, timings)
        }
    }
}

fn failure_output(
    err: String,
    logs: Vec<String>,
    images: Vec<ImageOut>,
    timings: RunTimings,
) -> RunOutput {
    RunOutput {
        ok: false,
        text: error_text(&err, &logs),
        result_text: String::new(),
        logs,
        images,
        error: Some(err),
        timings,
    }
}

fn failed_output(message: String, state: &Rc<RefCell<HostState>>, started: Instant) -> RunOutput {
    let st = state.borrow();
    RunOutput {
        ok: false,
        text: format!("ERROR: {message}"),
        result_text: String::new(),
        logs: st.logs.clone(),
        images: st.images.clone(),
        error: Some(message),
        timings: RunTimings {
            total_ms: started.elapsed().as_secs_f64() * 1000.0,
            screenshots: st.screenshots,
            screenshots_ms: st.screenshots_ms,
            host_calls: st.host_calls,
        },
    }
}

fn error_text(err: &str, logs: &[String]) -> String {
    let mut s = format!("ERROR: {}", truncate(err, 8_000));
    if !logs.is_empty() {
        s.push_str("\n\n[console]\n");
        s.push_str(&truncate(&logs.join("\n"), 8_000));
    }
    s
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push_str("\n...(truncated)");
    out
}

fn run_in_context(
    ctx: Ctx<'_>,
    controller: &Arc<Controller>,
    code: &str,
    state: &Rc<RefCell<HostState>>,
    tctx: &TimeoutCtx,
) -> Result<String, String> {
    let host_fn = {
        let controller = controller.clone();
        let state = state.clone();
        let stopped = tctx.stopped.clone();
        let timed_out = tctx.timed_out.clone();
        let deadline = tctx.deadline;
        let timeout_ms = tctx.timeout_ms;
        move |method: String, args_json: String| -> String {
            host_call(
                &controller,
                &state,
                &method,
                &args_json,
                &stopped,
                &timed_out,
                deadline,
                timeout_ms,
            )
        }
    };
    let host = Function::new(ctx.clone(), host_fn)
        .map_err(|e| format!("failed to create host bridge: {e}"))?;
    ctx.globals()
        .set("__jump_host_call", host)
        .map_err(|e| format!("failed to install host bridge: {e}"))?;
    ctx.eval::<(), _>(PRELUDE)
        .map_err(|e| format!("failed to initialize runtime prelude: {e}"))?;

    let wrapped = format!("//# sourceURL={USER_FILENAME}\n(async () => {{\n{code}\n}})()");

    let attempt: rquickjs::Result<String> = (|| {
        let maybe: MaybePromise = ctx.eval(wrapped)?;
        let result: rquickjs::Value = maybe.finish()?;
        let formatter: Function = ctx.globals().get("__jump_format_result")?;
        formatter.call((result,))
    })();

    match attempt.catch(&ctx) {
        Ok(s) => Ok(s),
        Err(caught) => Err(format_caught(&ctx, caught)),
    }
}

fn format_caught<'js>(ctx: &Ctx<'js>, caught: CaughtError<'js>) -> String {
    match caught {
        CaughtError::Exception(ex) => {
            let msg = ex.message().unwrap_or_else(|| "Error".to_string());
            let stack = ex.stack().unwrap_or_default();
            let stack = clean_stack(&stack);
            if stack.is_empty() {
                msg
            } else {
                format!("{msg}\n{}", truncate(&stack, 3_000))
            }
        }
        CaughtError::Value(v) => {
            let formatter: Option<Function<'js>> = ctx.globals().get("__jump_format_result").ok();
            if let Some(f) = formatter {
                if let Ok(s) = f.call::<_, String>((v,)) {
                    if let Ok(parsed) = serde_json::from_str::<Value>(&s) {
                        if let Some(t) = parsed.get("text").and_then(Value::as_str) {
                            if !t.is_empty() {
                                return format!("uncaught value: {t}");
                            }
                        }
                    }
                }
            }
            "uncaught value".to_string()
        }
        CaughtError::Error(e) => e.to_string(),
    }
}

fn clean_stack(stack: &str) -> String {
    // The prelude is evaluated as `eval_script` and the user script goes inside
    // `(async () => {\n<code>\n})()`, so its line N is line N+2 of the wrapper.
    // We filter internal prelude frames (known or anonymous functions) and remap the
    // user lines to jump_code.js.
    const PRELUDE_FNS: &[&str] = &[
        "call",
        "opt",
        "pt",
        "sel",
        "str",
        "delayMs",
        "reTest",
        "hasRegexSelector",
        "windowMatches",
        "windowsFiltered",
        "resolveWindowRef",
        "fmtArg",
        "log",
        "sleep",
        "pickFilter",
        "uiaQueryInternal",
        "pollUia",
        "screenshot",
        "move",
        "click",
        "drag",
        "scroll",
        "press",
        "keyDown",
        "keyUp",
        "type",
        "windows",
        "focus",
        "launch",
        "waitForWindow",
        "waitForWindowClosed",
        "waitForFocus",
        "waitForElement",
        "waitForValue",
        "actAndVerify",
        "waitForChange",
        "observe",
        "wait",
        "state",
        "monitors",
        "apps",
        "tree",
        "query",
        "find",
        "clickText",
        "fill",
        "invoke",
        "setValue",
        "list",
        "read",
        "save",
        "remove",
        "run",
        "write",
        "help",
    ];
    let mut out: Vec<String> = Vec::new();
    for line in stack.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("at <eval>") || t.starts_with("at async <anonymous>") {
            continue;
        }
        if let Some(rest) = t.strip_prefix("at ") {
            let fname = rest
                .split(" (eval_script:")
                .next()
                .unwrap_or(rest)
                .trim_start_matches("async ");
            if rest.contains("(eval_script:") && PRELUDE_FNS.contains(&fname) {
                continue;
            }
            // Frames from the script's own wrapper (async IIFE) add nothing for the user.
            if fname == "jump_code.js" || fname.ends_with("/jump_code.js") {
                continue;
            }
        }
        out.push(remap_eval_lines(t));
        if out.len() >= 10 {
            break;
        }
    }
    out.join("\n")
}

fn remap_eval_lines(line: &str) -> String {
    const NEEDLE: &str = "eval_script:";
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(pos) = rest.find(NEEDLE) {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + NEEDLE.len()..];
        let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            out.push_str(NEEDLE);
            rest = after;
            continue;
        }
        let line_no: u32 = digits.parse().unwrap_or(0);
        let mapped = if line_no >= 3 { line_no - 2 } else { line_no };
        out.push_str("jump_code.js:");
        out.push_str(&mapped.to_string());
        rest = &after[digits.len()..];
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------
// Host bridge
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn host_call(
    controller: &Controller,
    state: &Rc<RefCell<HostState>>,
    method: &str,
    args_json: &str,
    stopped: &Arc<AtomicBool>,
    timed_out: &Arc<AtomicBool>,
    deadline: Instant,
    timeout_ms: u64,
) -> String {
    if method == "log" {
        let args: Value = serde_json::from_str(args_json).unwrap_or(Value::Null);
        let level = args.get("level").and_then(Value::as_str).unwrap_or("log");
        let message = args.get("message").and_then(Value::as_str).unwrap_or("");
        let mut st = state.borrow_mut();
        if st.logs.len() < 200 {
            let prefix = match level {
                "warn" => "WARN: ",
                "error" => "ERROR: ",
                "info" | "debug" => "",
                _ => "",
            };
            st.logs.push(format!("{prefix}{message}"));
        }
        return json!({ "ok": true, "value": null }).to_string();
    }

    {
        let mut st = state.borrow_mut();
        st.host_calls = st.host_calls.saturating_add(1);
    }

    let args: Value = if args_json.trim().is_empty() || args_json.trim() == "null" {
        Value::Null
    } else {
        match serde_json::from_str(args_json) {
            Ok(v) => v,
            Err(e) => {
                return json!({ "ok": false, "error": format!("invalid host arguments: {e}") })
                    .to_string();
            }
        }
    };

    if stopped.load(Ordering::Relaxed) || Instant::now() >= deadline {
        timed_out.store(true, Ordering::Relaxed);
        return json!({ "ok": false, "error": format!("script timed out after {timeout_ms} ms") })
            .to_string();
    }

    let result = dispatch(
        controller, state, method, &args, stopped, timed_out, deadline, timeout_ms,
    );

    match result {
        Ok(value) => json!({ "ok": true, "value": value }).to_string(),
        Err(e) => {
            let msg = if timed_out.load(Ordering::Relaxed) || Instant::now() >= deadline {
                timed_out.store(true, Ordering::Relaxed);
                format!("script timed out after {timeout_ms} ms")
            } else {
                e.to_string()
            };
            json!({ "ok": false, "error": msg }).to_string()
        }
    }
}

fn parse_args<T: DeserializeOwned>(value: &Value, what: &str) -> jump_core::Result<T> {
    serde_json::from_value(value.clone())
        .map_err(|e| jump_core::JumError::invalid(format!("{what}: {e}")))
}

/// Compact single-line text for the overlay log.
fn preview_text(text: &str, max_chars: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| match c {
            '\n' | '\r' | '\t' => ' ',
            c => c,
        })
        .collect();
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max_chars {
        flat
    } else {
        let mut s: String = flat.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

/// Overlay label for typing text, counting characters without exposing payload.
fn type_overlay_label(text: &str) -> String {
    format!("Type {} chars", text.chars().count())
}

fn uia_hwnd(state: &Rc<RefCell<HostState>>) -> jump_core::Result<i64> {
    state.borrow().uia_window.ok_or_else(|| {
        jump_core::JumError::invalid("no UIA window available: call jump.uia.tree() first")
    })
}

fn resolve_uia_window(
    controller: &Controller,
    wval: Option<&Value>,
) -> jump_core::Result<WindowInfo> {
    if let Some(v) = wval.filter(|v| !v.is_null()) {
        let selector: WindowSelector = parse_args(v, "UIA window")?;
        controller
            .windows()?
            .into_iter()
            .find(|w| selector.matches(w))
            .ok_or_else(|| {
                jump_core::JumError::NotFound(format!(
                    "window matching {} (for UIA)",
                    selector.describe()
                ))
            })
    } else {
        controller
            .state()?
            .foreground
            .ok_or_else(|| jump_core::JumError::NotFound("no foreground window for UIA".into()))
    }
}

fn ensure_not_minimized(win: &WindowInfo) -> jump_core::Result<()> {
    if win.minimized {
        return Err(jump_core::JumError::invalid(format!(
            "window \"{}\" is minimized; focus/restore it before inspecting",
            win.title
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Saved flows (.jump/flows/<name>.js)
// ---------------------------------------------------------------------------

fn flows_dir() -> PathBuf {
    if let Ok(d) = std::env::var("JUMP_FLOWS_DIR") {
        let d = d.trim();
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    PathBuf::from(".jump").join("flows")
}

fn valid_flow_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn flow_path(name: &str) -> jump_core::Result<PathBuf> {
    if !valid_flow_name(name) {
        return Err(jump_core::JumError::invalid(format!(
            "invalid flow name {name:?} (use letters, digits, '_', '-', '.', max 64 chars)"
        )));
    }
    Ok(flows_dir().join(format!("{name}.js")))
}

fn flows_list() -> Vec<Value> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(flows_dir()) else {
        return out;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let is_js = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("js"))
            .unwrap_or(false);
        if !is_js {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let description = text
            .lines()
            .find_map(|l| l.trim().strip_prefix("// @description:").map(|s| s.trim().to_string()))
            .unwrap_or_default();
        out.push(json!({
            "name": stem,
            "description": description,
            "chars": text.chars().count(),
        }));
    }
    out.sort_by(|a, b| {
        a["name"]
            .as_str()
            .unwrap_or("")
            .cmp(b["name"].as_str().unwrap_or(""))
    });
    out
}

fn flows_read(name: &str) -> jump_core::Result<String> {
    let path = flow_path(name)?;
    std::fs::read_to_string(&path).map_err(|e| {
        jump_core::JumError::NotFound(format!(
            "flow {name:?} not found in {} ({e})",
            flows_dir().display()
        ))
    })
}

fn flows_save(name: &str, code: &str, description: &str) -> jump_core::Result<Value> {
    let path = flow_path(name)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| jump_core::JumError::msg(format!("create flows dir: {e}")))?;
    }
    let desc = description.replace(['\r', '\n'], " ");
    let mut content = String::new();
    if !desc.trim().is_empty() {
        content.push_str(&format!("// @description: {}\n", desc.trim()));
    }
    content.push_str(code);
    if !content.ends_with('\n') {
        content.push('\n');
    }
    std::fs::write(&path, content)
        .map_err(|e| jump_core::JumError::msg(format!("write flow: {e}")))?;
    Ok(json!({
        "name": name,
        "path": path.to_string_lossy(),
        "chars": code.chars().count(),
    }))
}

fn flows_remove(name: &str) -> jump_core::Result<bool> {
    let path = flow_path(name)?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(jump_core::JumError::msg(format!("remove flow: {e}"))),
    }
}

fn number_arg(args: &Value, key: &str) -> jump_core::Result<f64> {
    args.get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| jump_core::JumError::invalid(format!("missing numeric argument '{key}'")))
}

fn map_point(
    state: &Rc<RefCell<HostState>>,
    x: f64,
    y: f64,
    screen: bool,
) -> jump_core::Result<(i32, i32)> {
    if !x.is_finite() || !y.is_finite() {
        return Err(jump_core::JumError::invalid(
            "coordinates must be finite numbers",
        ));
    }
    if screen {
        return Ok((x.round() as i32, y.round() as i32));
    }
    let st = state.borrow();
    let space = st.coord_space.ok_or_else(|| {
        jump_core::JumError::invalid(
            "no attached screenshot yet: call jump.screenshot() first, or pass {screen:true} to use physical screen pixels",
        )
    })?;
    Ok(space.map(x, y))
}

#[allow(clippy::too_many_arguments)]
fn dispatch(
    controller: &Controller,
    state: &Rc<RefCell<HostState>>,
    method: &str,
    args: &Value,
    stopped: &Arc<AtomicBool>,
    timed_out: &Arc<AtomicBool>,
    deadline: Instant,
    timeout_ms: u64,
) -> jump_core::Result<Value> {
    let stop_check = {
        let stopped = stopped.clone();
        let timed_out = timed_out.clone();
        move || {
            if Instant::now() >= deadline {
                timed_out.store(true, Ordering::Relaxed);
            }
            stopped.load(Ordering::Relaxed) || Instant::now() >= deadline
        }
    };

    match method {
        "help" => Ok(Value::String(HELP_TEXT.to_string())),
        "screenshot" => {
            let opts: ScreenshotOpts = parse_args(args, "screenshot options").unwrap_or_default();
            let attach = args.get("attach").and_then(Value::as_bool).unwrap_or(true);
            let shot = controller.screenshot(&opts)?;
            let shot_json = serde_json::to_value(&shot)
                .map_err(|e| jump_core::JumError::msg(format!("serialize screenshot: {e}")))?;
            if attach {
                let mut st = state.borrow_mut();
                if st.images.len() >= st.max_images {
                    return Err(jump_core::JumError::invalid(format!(
                        "screenshot limit reached ({} attached images per execute call); use attach:false for internal checks or split the work into another execute call",
                        st.max_images
                    )));
                }
                let data = B64.encode(&shot.bytes);
                st.images.push(ImageOut {
                    mime: "image/jpeg",
                    data,
                });
                st.coord_space = Some(CoordSpace {
                    src_x: shot.screen.x,
                    src_y: shot.screen.y,
                    src_w: shot.screen.width.max(1) as u32,
                    src_h: shot.screen.height.max(1) as u32,
                    img_w: shot.width.max(1),
                    img_h: shot.height.max(1),
                });
                st.screenshots = st.screenshots.saturating_add(1);
                st.screenshots_ms += shot.total_ms;
            }
            // The overlay highlights only the captured area when it is a window or region;
            // a normal capture (monitor/desktop) returns the outline to all monitors.
            let region_capture = opts.window.is_some() || opts.region.is_some();
            overlay::set_focus_region(if region_capture {
                Some(shot.screen)
            } else {
                None
            });
            overlay::record_action(if attach {
                format!("Capture {}×{}", shot.width, shot.height)
            } else {
                format!("Internal capture {}×{}", shot.width, shot.height)
            });
            Ok(shot_json)
        }
        "click" => {
            let x = number_arg(args, "x")?;
            let y = number_arg(args, "y")?;
            let opts_val = args.get("opts").cloned().unwrap_or(Value::Null);
            let screen = opts_val
                .get("screen")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (sx, sy) = map_point(state, x, y, screen)?;
            let opts: ClickOpts = parse_args(&opts_val, "click options")?;
            controller.click(sx, sy, &opts)?;
            let count = opts.count.unwrap_or(1);
            let btn = opts
                .button
                .as_deref()
                .unwrap_or("left")
                .trim()
                .to_lowercase();
            let verb = if btn.starts_with('r') {
                "Right click"
            } else if btn.starts_with('m') {
                "Middle click"
            } else if count >= 3 {
                "Triple click"
            } else if count == 2 {
                "Double click"
            } else {
                "Click"
            };
            overlay::record_action(format!("{verb} {sx}, {sy}"));
            Ok(json!({ "x": sx, "y": sy }))
        }
        "move" => {
            let x = number_arg(args, "x")?;
            let y = number_arg(args, "y")?;
            let opts_val = args.get("opts").cloned().unwrap_or(Value::Null);
            let screen = opts_val
                .get("screen")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (sx, sy) = map_point(state, x, y, screen)?;
            let opts: MoveOpts = parse_args(&opts_val, "move options")?;
            controller.move_mouse(sx, sy, &opts)?;
            overlay::record_action(format!("Move to {sx}, {sy}"));
            Ok(json!({ "x": sx, "y": sy }))
        }
        "drag" => {
            let from = args.get("from").cloned().unwrap_or(Value::Null);
            let to = args.get("to").cloned().unwrap_or(Value::Null);
            let opts_val = args.get("opts").cloned().unwrap_or(Value::Null);
            let screen = opts_val
                .get("screen")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (fx, fy) = map_point(
                state,
                number_arg(&from, "x")?,
                number_arg(&from, "y")?,
                screen,
            )?;
            let (tx, ty) = map_point(state, number_arg(&to, "x")?, number_arg(&to, "y")?, screen)?;
            let opts: DragOpts = parse_args(&opts_val, "drag options")?;
            controller.drag((fx, fy), (tx, ty), &opts)?;
            overlay::record_action(format!("Drag ({fx}, {fy}) → ({tx}, {ty})"));
            Ok(json!({
                "from": { "x": fx, "y": fy },
                "to": { "x": tx, "y": ty }
            }))
        }
        "scroll" => {
            let screen = args.get("screen").and_then(Value::as_bool).unwrap_or(false);
            let dy = args.get("dy").and_then(Value::as_f64).unwrap_or(0.0) as i32;
            let dx = args.get("dx").and_then(Value::as_f64).unwrap_or(0.0) as i32;
            let pos = match (args.get("x"), args.get("y")) {
                (Some(Value::Null) | None, Some(Value::Null) | None) => None,
                (Some(xv), Some(yv)) => {
                    let x = xv.as_f64().ok_or_else(|| {
                        jump_core::JumError::invalid("scroll: x must be a number or null")
                    })?;
                    let y = yv.as_f64().ok_or_else(|| {
                        jump_core::JumError::invalid("scroll: y must be a number or null")
                    })?;
                    Some(map_point(state, x, y, screen)?)
                }
                _ => {
                    return Err(jump_core::JumError::invalid(
                        "scroll: pass both x and y (or both null to scroll at the cursor)",
                    ));
                }
            };
            controller.scroll(pos.map(|p| p.0), pos.map(|p| p.1), dy, dx)?;
            if dy != 0 || dx != 0 {
                overlay::record_action(if dx == 0 {
                    format!("Scroll {dy}")
                } else if dy == 0 {
                    format!("Horizontal scroll {dx}")
                } else {
                    format!("Scroll {dy}, {dx}")
                });
            }
            Ok(json!({
                "x": pos.map(|p| p.0),
                "y": pos.map(|p| p.1),
                "dy": dy,
                "dx": dx
            }))
        }
        "press" => {
            let combo = args
                .get("combo")
                .and_then(Value::as_str)
                .ok_or_else(|| jump_core::JumError::invalid("press: missing 'combo'"))?;
            let opts_val = args.get("opts").cloned().unwrap_or(Value::Null);
            let opts: PressOpts = parse_args(&opts_val, "press options")?;
            controller.press(combo, &opts)?;
            overlay::record_action(format!("Key {combo}"));
            Ok(json!({ "combo": combo }))
        }
        "keyDown" => {
            let key = args
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| jump_core::JumError::invalid("keyDown: missing 'key'"))?;
            state.borrow().inputs.key_down(key)?;
            overlay::record_action(format!("Hold {key}"));
            Ok(json!({ "key": key }))
        }
        "keyUp" => {
            let key = args
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| jump_core::JumError::invalid("keyUp: missing 'key'"))?;
            state.borrow().inputs.key_up(key)?;
            overlay::record_action(format!("Release {key}"));
            Ok(json!({ "key": key }))
        }
        "type" => {
            let text = args.get("text").and_then(Value::as_str).unwrap_or("");
            let opts_val = args.get("opts").cloned().unwrap_or(Value::Null);
            let opts: TypeOpts = parse_args(&opts_val, "type options")?;
            controller.type_text(text, &opts)?;
            overlay::record_action(type_overlay_label(text));
            Ok(json!({ "chars": text.chars().count() }))
        }
        "windows" => {
            let wins = controller.windows()?;
            let has_filter = ["id", "app", "title", "any"]
                .iter()
                .any(|k| args.get(*k).map(|v| !v.is_null()).unwrap_or(false));
            if !has_filter {
                return Ok(json!(wins));
            }
            let selector: WindowSelector = parse_args(args, "windows filter")?;
            let filtered: Vec<_> = wins.into_iter().filter(|w| selector.matches(w)).collect();
            Ok(json!(filtered))
        }
        "focus" => {
            let target = args.get("target").cloned().unwrap_or(Value::Null);
            let selector: WindowSelector = parse_args(&target, "focus target")?;
            if selector.id.is_none()
                && selector.app.is_none()
                && selector.title.is_none()
                && selector.any.is_none()
            {
                return Err(jump_core::JumError::invalid(
                    "focus: provide a window id, app, title, or any",
                ));
            }
            let info = controller.focus(&selector)?;
            overlay::record_action(format!("Focus \"{}\"", preview_text(&info.title, 34)));
            Ok(json!(info))
        }
        "launch" => {
            let app = args
                .get("app")
                .and_then(Value::as_str)
                .ok_or_else(|| jump_core::JumError::invalid("launch: missing 'app'"))?
                .to_string();
            let opts_val = args.get("opts").cloned().unwrap_or(Value::Null);
            let mut launch_opts: LaunchOpts = parse_args(&opts_val, "launch options")?;
            launch_opts.app = app;
            let res = controller.launch(&launch_opts)?;
            overlay::record_action(format!("Open \"{}\"", preview_text(&res.target, 30)));
            Ok(json!(res))
        }
        "waitForWindow" => {
            let sel_val = args.get("selector").cloned().unwrap_or(Value::Null);
            let selector: WindowSelector = parse_args(&sel_val, "waitForWindow selector")?;
            if selector.id.is_none()
                && selector.app.is_none()
                && selector.title.is_none()
                && selector.any.is_none()
            {
                return Err(jump_core::JumError::invalid(
                    "waitForWindow: provide a window id, app, title, or any",
                ));
            }
            let opts = args.get("opts").cloned().unwrap_or(Value::Null);
            let timeout = opts
                .get("timeoutMs")
                .and_then(Value::as_u64)
                .unwrap_or(8_000)
                .min(600_000);
            let poll = opts.get("pollMs").and_then(Value::as_u64).unwrap_or(60);
            let res = controller.wait_for_window(&selector, timeout, poll, Some(&stop_check))?;
            match &res.found {
                Some(w) => {
                    overlay::record_action(format!("Window \"{}\"", preview_text(&w.title, 34)))
                }
                None => overlay::record_action("Wait for window (timeout)"),
            }
            Ok(json!(res))
        }
        "uia.tree" => {
            let win = resolve_uia_window(controller, args.get("window"))?;
            ensure_not_minimized(&win)?;
            let filter: UiaFilter = parse_args(args, "uia.tree filter")?;
            let elements = jump_core::uia::dump_tree(win.id, &filter)?;
            state.borrow_mut().uia_window = Some(win.id);
            let count = elements.len();
            Ok(json!({
                "window": { "id": win.id, "title": win.title, "app": win.app },
                "count": count,
                "elements": elements
            }))
        }
        "uia.query" => {
            let t0 = Instant::now();
            let win = resolve_uia_window(controller, args.get("window"))?;
            ensure_not_minimized(&win)?;
            let opts = args.get("opts").cloned().unwrap_or(Value::Null);
            let filter: UiaFilter = parse_args(&opts, "uia.query filter")?;
            let elements = jump_core::uia::dump_tree(win.id, &filter)?;
            state.borrow_mut().uia_window = Some(win.id);
            let count = elements.len();
            let elapsed_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            Ok(json!({
                "window": { "id": win.id, "title": win.title, "app": win.app },
                "count": count,
                "elements": elements,
                "elapsedMs": elapsed_ms
            }))
        }
        "uia.fill" => {
            let win = resolve_uia_window(controller, args.get("window"))?;
            ensure_not_minimized(&win)?;
            let label = args.get("label").and_then(Value::as_str).unwrap_or("");
            let found = jump_core::uia::find_labeled_field(win.id, label)?;
            state.borrow_mut().uia_window = Some(win.id);
            let (field, lab) = match found {
                Some((f, l)) => (Some(f), Some(l)),
                None => (None, None),
            };
            Ok(json!({
                "window": { "id": win.id, "title": win.title, "app": win.app },
                "field": field,
                "label": lab
            }))
        }
        "flows.list" => Ok(json!(flows_list())),
        "flows.read" => {
            let name = args.get("name").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(flows_read(name)?))
        }
        "flows.save" => {
            let name = args.get("name").and_then(Value::as_str).unwrap_or("");
            let code = args.get("code").and_then(Value::as_str).unwrap_or("");
            let description = args.get("description").and_then(Value::as_str).unwrap_or("");
            let saved = flows_save(name, code, description)?;
            overlay::record_action(format!("Save flow \"{}\"", preview_text(name, 28)));
            Ok(saved)
        }
        "flows.remove" => {
            let name = args.get("name").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "removed": flows_remove(name)? }))
        }
        "uia.click" => {
            let id = args
                .get("id")
                .and_then(Value::as_u64)
                .ok_or_else(|| jump_core::JumError::invalid("uia.click: missing 'id'"))?
                as usize;
            let hwnd = uia_hwnd(state)?;
            let info = jump_core::uia::element_info(hwnd, id)?;
            let c = info.rect.center();
            controller.click(c.x, c.y, &ClickOpts::default())?;
            overlay::record_action(format!("UIA click \"{}\"", preview_text(&info.name, 30)));
            Ok(json!({ "x": c.x, "y": c.y, "name": info.name, "role": info.role, "via": "mouse" }))
        }
        "uia.invoke" => {
            let id = args
                .get("id")
                .and_then(Value::as_u64)
                .ok_or_else(|| jump_core::JumError::invalid("uia.invoke: missing 'id'"))?
                as usize;
            let hwnd = uia_hwnd(state)?;
            // By default: mouse click at the center of the element (reliable and visible with the cyan
            // cursor). With {pattern:true}, it first tries InvokePattern (may fire twice
            // on some WinForms controls).
            let use_pattern = args
                .get("pattern")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if use_pattern {
                if let jump_core::uia::InvokeOutcome::Invoked { name } =
                    jump_core::uia::invoke(hwnd, id)?
                {
                    overlay::record_action(format!("UIA invoke \"{}\"", preview_text(&name, 30)));
                    return Ok(json!({ "name": name, "via": "invokePattern" }));
                }
            }
            let info = jump_core::uia::element_info(hwnd, id)?;
            let c = info.rect.center();
            controller.click(c.x, c.y, &ClickOpts::default())?;
            overlay::record_action(format!("UIA click \"{}\"", preview_text(&info.name, 30)));
            Ok(json!({ "name": info.name, "via": "mouse", "x": c.x, "y": c.y }))
        }
        "uia.setValue" => {
            let id = args
                .get("id")
                .and_then(Value::as_u64)
                .ok_or_else(|| jump_core::JumError::invalid("uia.setValue: missing 'id'"))?
                as usize;
            let value = args.get("value").and_then(Value::as_str).unwrap_or("");
            let hwnd = uia_hwnd(state)?;
            // By default: click + Ctrl+A + Backspace + typing (reliable; the cyan cursor marks the
            // field). With {pattern:true}, it tries ValuePattern.SetValue (fast, but some
            // WinForms controls return OK without updating the actual field).
            let use_pattern = args
                .get("pattern")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if use_pattern {
                if let jump_core::uia::SetValueOutcome::Set { name, .. } =
                    jump_core::uia::set_value(hwnd, id, value)?
                {
                    overlay::record_action(format!(
                        "UIA type {} chars into \"{}\"",
                        value.chars().count(),
                        preview_text(&name, 24)
                    ));
                    return Ok(json!({ "name": name, "value": value, "via": "valuePattern" }));
                }
            }
            let info = jump_core::uia::element_info(hwnd, id)?;
            let c = info.rect.center();
            controller.click(c.x, c.y, &ClickOpts::default())?;
            controller.press("ctrl+a", &PressOpts::default())?;
            controller.press("backspace", &PressOpts::default())?;
            controller.type_text(value, &TypeOpts::default())?;
            overlay::record_action(format!(
                "UIA type {} chars into \"{}\"",
                value.chars().count(),
                preview_text(&info.name, 24)
            ));
            Ok(json!({ "name": info.name, "value": value, "via": "keys", "x": c.x, "y": c.y }))
        }
        "mark" => {
            let opts: WaitChangeOpts = parse_args(args, "mark options")?;
            if state.borrow().marks.len() >= 32 {
                return Err(jump_core::JumError::invalid(
                    "too many marks in one execute call (max 32)",
                ));
            }
            let mark = controller.mark(&opts)?;
            let region = mark.region;
            let mut st = state.borrow_mut();
            st.marks.push(mark);
            let id = st.marks.len();
            Ok(json!({ "id": id, "region": region }))
        }
        "waitForChange" => {
            let opts: WaitChangeOpts = parse_args(args, "waitForChange options")?;
            let since = args
                .get("since")
                .or_else(|| args.get("sinceMark"))
                .and_then(Value::as_u64);
            let res = match since {
                Some(id) => {
                    let mark = {
                        let st = state.borrow();
                        let idx = id.saturating_sub(1) as usize;
                        st.marks.get(idx).cloned().ok_or_else(|| {
                            jump_core::JumError::invalid(format!(
                                "unknown mark id {id}; call jump.mark() first"
                            ))
                        })?
                    };
                    controller.wait_for_change_since(&mark, &opts, Some(&stop_check))?
                }
                None => controller.wait_for_change(&opts, Some(&stop_check))?,
            };
            if res.changed {
                overlay::record_action("Change on screen");
            }
            Ok(json!(res))
        }
        "wait" => {
            let ms = args
                .get("ms")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .clamp(0.0, 600_000.0) as u64;
            let target = Instant::now() + Duration::from_millis(ms);
            loop {
                if stop_check() {
                    return Err(jump_core::JumError::msg(format!(
                        "script timed out after {timeout_ms} ms"
                    )));
                }
                let now = Instant::now();
                if now >= target {
                    break;
                }
                let remaining = target - now;
                let sleep = remaining.min(Duration::from_millis(20));
                std::thread::sleep(sleep);
            }
            Ok(json!({ "waitedMs": ms }))
        }
        "state" => {
            let st = controller.state()?;
            Ok(json!(st))
        }
        "monitors" => {
            let mons = controller.monitors()?;
            Ok(json!(mons))
        }
        "apps" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .map(|s| s.to_string());
            let refresh = args
                .get("refresh")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let res = controller.apps(query.as_deref(), refresh)?;
            Ok(json!(res))
        }
        "clipboard.read" => {
            let text = controller.clipboard_read()?;
            Ok(json!({ "text": text }))
        }
        "clipboard.write" => {
            let text = args.get("text").and_then(Value::as_str).unwrap_or("");
            controller.clipboard_write(text)?;
            Ok(json!({ "chars": text.chars().count() }))
        }
        other => Err(jump_core::JumError::invalid(format!(
            "unknown host method {other:?}"
        ))),
    }
}

// Useful re-export for consumers that build prompts.
pub fn help_text() -> &'static str {
    HELP_TEXT
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(code: &str, timeout_ms: u64) -> RunOutput {
        let controller = Arc::new(Controller::new().expect("controller"));
        run_script(
            controller,
            code.to_string(),
            RunOptions {
                timeout_ms,
                max_images: 8,
            },
        )
    }

    #[test]
    fn returns_value_and_captures_logs() {
        let r = run("console.log('hi', {a: 1}); return {sum: 21 * 2};", 5000);
        assert!(r.ok, "error: {:?}", r.error);
        assert_eq!(r.result_text, "{\"sum\":42}");
        assert!(r.logs.iter().any(|l| l.contains("hi")));
    }

    #[test]
    fn js_error_is_captured_with_location() {
        let r = run("throw new Error('boom');", 5000);
        assert!(!r.ok);
        let err = r.error.unwrap_or_default();
        assert!(err.contains("boom"), "err: {err}");
        assert!(err.contains("jump_code.js:1"), "err: {err}");
    }

    #[test]
    fn infinite_loop_times_out() {
        let r = run("while (true) {}", 250);
        assert!(!r.ok);
        assert!(r.error.unwrap_or_default().contains("timed out"));
    }

    #[test]
    fn help_is_available_inside_sandbox() {
        let r = run("return help().length > 100;", 5000);
        assert!(r.ok, "error: {:?}", r.error);
        assert_eq!(r.result_text, "true");
        let r2 = run("return (await jump.help()).length > 100;", 5000);
        assert!(r2.ok, "error: {:?}", r2.error);
        assert_eq!(r2.result_text, "true");
    }

    #[test]
    fn click_requires_screenshot_space_or_screen_flag() {
        let r = run("await jump.click(10, 10);", 5000);
        assert!(!r.ok);
        assert!(
            r.error
                .unwrap_or_default()
                .contains("no attached screenshot yet")
        );
    }

    #[test]
    fn flows_save_list_run_remove() {
        let name = format!("__jump_test_{}", std::process::id());
        let dir = std::env::temp_dir().join(format!("jump_flows_test_{}", std::process::id()));
        unsafe { std::env::set_var("JUMP_FLOWS_DIR", &dir) };
        let code = format!(
            r#"
const s = await jump.flows.save({name:?}, 'const x = args.a || 0; return "sum=" + (x + 1);', {{description: 'test flow'}});
const l = await jump.flows.list();
const out = await jump.flows.run({name:?}, {{a: 41}});
const src = await jump.flows.read({name:?});
const rm = await jump.flows.remove({name:?});
return {{out: out, count: l.length, desc: l[0] && l[0].description, hasHeader: src.indexOf('@description') >= 0, removed: rm.removed}};
"#
        );
        let r = run(&code, 5000);
        let _ = std::fs::remove_dir_all(&dir);
        unsafe { std::env::remove_var("JUMP_FLOWS_DIR") };
        assert!(r.ok, "error: {:?}", r.error);
        assert_eq!(
            r.result_text,
            "{\"out\":\"sum=42\",\"count\":1,\"desc\":\"test flow\",\"hasHeader\":true,\"removed\":true}"
        );
    }

    #[test]
    fn saved_flows_are_sandboxed_js_only() {
        let r = run("try { await jump.flows.read('../secret'); return 'bad'; } catch (e) { return 'rejected'; }", 5000);
        assert!(r.ok, "error: {:?}", r.error);
        assert_eq!(r.result_text, "rejected");
    }

    #[test]
    fn type_overlay_label_redacts_payload() {
        let secret = "do not put this in an overlay";
        let label = type_overlay_label(secret);
        assert_eq!(label, "Type 29 chars");
        assert!(!label.contains(secret));
    }
}
