//! JUMP CodeMode runtime: runs JavaScript in QuickJS (sandbox) with the global `jump.*` API.
//!
//! `jump.*` calls are synchronous under the hood (they block the execution thread, which runs in
//! `spawn_blocking`), but the exposed API is `async` so `await jump.click(...)` works
//! naturally in the code written by models.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use rquickjs::promise::MaybePromise;
use rquickjs::{CatchResultExt, CaughtError, Context, Ctx, Function, Runtime};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use jump_core::{
    ClickOpts, Controller, DragOpts, InputOwnership, LaunchOpts, MoveOpts, PressOpts, ScreenMark,
    ScreenshotOpts, TypeOpts, UiaFilter, WaitChangeOpts, WindowInfo, WindowSelector, control,
    overlay,
};

pub mod policy;

pub const HELP_TEXT: &str = include_str!("help.md");
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// Minimum accepted script timeout in milliseconds (also enforced by the MCP server).
pub const MIN_TIMEOUT_MS: u64 = 100;
/// Maximum accepted script timeout in milliseconds (also enforced by the MCP server).
pub const MAX_TIMEOUT_MS: u64 = 600_000;
pub const DEFAULT_MAX_IMAGES: usize = 8;
/// Hard cap on attached images per execution, regardless of caller options.
pub const MAX_IMAGES: usize = DEFAULT_MAX_IMAGES;
/// Maximum UTF-8 byte length of a script accepted by `run_script`.
pub const MAX_SCRIPT_BYTES: usize = 64 * 1024;
/// Maximum size of a saved flow file (single source: policy flow-size bound).
pub const MAX_FLOW_BYTES: usize = policy::MAX_FLOW_BYTES as usize;
/// Maximum number of flows returned by `jump.flows.list`.
pub const MAX_FLOW_LIST_ENTRIES: usize = 64;
/// Alias for `MAX_FLOW_LIST_ENTRIES`.
pub const MAX_FLOW_LIST: usize = MAX_FLOW_LIST_ENTRIES;
/// Maximum directory entries inspected while building the flow list.
pub const MAX_FLOW_SCAN_ENTRIES: usize = 256;
/// Maximum length of a flow description returned by `jump.flows.list`.
pub const MAX_FLOW_DESCRIPTION_CHARS: usize = 200;
/// Per-image raw byte budget for attached captures.
pub const MAX_IMAGE_BYTES_PER_IMAGE: usize = 4 * 1024 * 1024;
/// Total raw byte budget for attached captures in one execution.
pub const MAX_IMAGE_BYTES_TOTAL: usize = 8 * 1024 * 1024;
/// Alias for `MAX_IMAGE_BYTES_TOTAL`.
pub const MAX_IMAGE_BYTES: usize = MAX_IMAGE_BYTES_TOTAL;
/// Maximum number of captured console log entries.
pub const MAX_LOG_ENTRIES: usize = 200;
/// Alias for `MAX_LOG_ENTRIES`.
pub const MAX_LOG_LINES: usize = MAX_LOG_ENTRIES;
/// Maximum character length of a single console log entry.
pub const MAX_LOG_MESSAGE_CHARS: usize = 2000;
/// Maximum total characters retained for console logs in one execution.
pub const MAX_LOG_TOTAL_CHARS: usize = 16_000;
/// Alias for `MAX_LOG_TOTAL_CHARS`.
pub const MAX_LOG_CHARS: usize = MAX_LOG_TOTAL_CHARS;
/// Maximum characters of the script result returned to the caller.
pub const MAX_RESULT_CHARS: usize = 16_000;
/// Maximum characters of the rendered console block included in `text`.
pub const MAX_LOGS_OUTPUT_CHARS: usize = 8_000;
/// Maximum characters of the final human-readable `text` field.
pub const MAX_OUTPUT_CHARS: usize = 32_000;
/// Maximum characters of a single error message.
pub const MAX_ERROR_CHARS: usize = 8_000;

static RUN_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Prewarms the Start Menu app index once, when a managed desktop batch first starts.
static PREWARM_ONCE: std::sync::Once = std::sync::Once::new();

fn prewarm_apps_once() {
    PREWARM_ONCE.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("jump-prewarm".to_string())
            .spawn(jump_core::apps::prewarm);
    });
}

fn new_run_id() -> String {
    let seq = RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("run-{}-{}-{}", std::process::id(), nanos, seq)
}

/// Terminal state of one execution batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    Completed,
    Failed,
    TimedOut,
    Cancelled,
    Rejected,
}

impl RunState {
    pub fn as_str(self) -> &'static str {
        match self {
            RunState::Completed => "completed",
            RunState::Failed => "failed",
            RunState::TimedOut => "timed_out",
            RunState::Cancelled => "cancelled",
            RunState::Rejected => "rejected",
        }
    }

    pub fn is_terminal(self) -> bool {
        true
    }
}

impl std::fmt::Display for RunState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured execution error with a stable machine-readable code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunError {
    pub code: String,
    pub message: String,
}

impl RunError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

fn state_for_error_code(code: &str) -> RunState {
    match code {
        "cancelled" | "cancelled_by_control" | "emergency_stop" => RunState::Cancelled,
        "timed_out" | "timeout" => RunState::TimedOut,
        "script_too_large" | "control_unavailable" => RunState::Rejected,
        _ => RunState::Failed,
    }
}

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
            o.timeout_ms = ms.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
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
    pub paused_ms: f64,
    pub screenshots: u32,
    pub screenshots_ms: f64,
    pub host_calls: u32,
}

/// Result of running a CodeMode script.
#[derive(Debug, Clone)]
pub struct RunOutput {
    /// Unique identifier for this execution batch.
    pub id: String,
    /// Terminal state of the batch.
    pub state: RunState,
    pub ok: bool,
    /// Main text for the model: result + logs (or ERROR + logs).
    pub text: String,
    pub result_text: String,
    pub logs: Vec<String>,
    pub images: Vec<ImageOut>,
    pub error: Option<String>,
    /// Structured error details (`code` + `message`), when the run did not complete.
    pub error_info: Option<RunError>,
    pub timings: RunTimings,
}

impl RunOutput {
    pub fn run_id(&self) -> &str {
        &self.id
    }

    pub fn error_code(&self) -> Option<&str> {
        self.error_info.as_ref().map(|e| e.code.as_str())
    }

    pub fn to_structured(&self) -> Value {
        let error = self.error_info.as_ref().map(|e| {
            json!({
                "code": e.code,
                "message": e.message,
            })
        });
        json!({
            "id": self.id,
            "runId": self.id,
            "state": self.state.as_str(),
            "ok": self.ok,
            "result": if self.ok { Value::String(self.result_text.clone()) } else { Value::Null },
            "error": error,
            "errorMessage": self.error,
            "logs": self.logs,
            "images": self.images.len(),
            "timings": {
                "totalMs": (self.timings.total_ms * 100.0).round() / 100.0,
                "pausedMs": (self.timings.paused_ms * 100.0).round() / 100.0,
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
    image_bytes: usize,
    logs: Vec<String>,
    log_chars: usize,
    coord_space: Option<CoordSpace>,
    marks: Vec<ScreenMark>,
    /// Last window inspected with jump.uia.tree() (for click/invoke/setValue by id).
    uia_window: Option<i64>,
    host_calls: u32,
    screenshots: u32,
    screenshots_ms: f64,
    max_images: usize,
    pause_epoch: u64,
    /// Explicit keyDown/keyUp inputs successfully held by this execute.
    inputs: InputOwnership,
    /// Last host error (code, message) for structured classification if uncaught by JS.
    last_error: Option<(String, String)>,
}

impl HostState {
    fn new(max_images: usize, inputs: InputOwnership) -> Self {
        Self {
            images: Vec::new(),
            image_bytes: 0,
            logs: Vec::new(),
            log_chars: 0,
            coord_space: None,
            marks: Vec::new(),
            uia_window: None,
            host_calls: 0,
            screenshots: 0,
            screenshots_ms: 0.0,
            max_images: max_images.min(DEFAULT_MAX_IMAGES),
            pause_epoch: 0,
            inputs,
            last_error: None,
        }
    }

    fn remember_error(&mut self, code: &str, message: &str) {
        self.last_error = Some((code.to_string(), message.to_string()));
    }

    fn push_log(&mut self, level: &str, message: &str) {
        if self.logs.len() >= MAX_LOG_ENTRIES {
            return;
        }
        let prefix = match level {
            "warn" => "WARN: ",
            "error" => "ERROR: ",
            _ => "",
        };
        let message = truncate(message, MAX_LOG_MESSAGE_CHARS);
        let entry = format!("{prefix}{message}");
        let entry_len = entry.chars().count();
        if self.log_chars + entry_len > MAX_LOG_TOTAL_CHARS {
            let remaining = MAX_LOG_TOTAL_CHARS.saturating_sub(self.log_chars);
            if remaining == 0 {
                return;
            }
            let clipped = truncate(&entry, remaining);
            self.log_chars += clipped.chars().count();
            self.logs.push(clipped);
            return;
        }
        self.log_chars += entry_len;
        self.logs.push(entry);
    }
}

const PRELUDE: &str = include_str!("prelude.js");

const USER_FILENAME: &str = "jump_code.js";

#[derive(Debug, Clone)]
struct StopInfo {
    code: &'static str,
    message: String,
}

enum GateBackend {
    Managed(RefCell<Option<control::Batch>>),
    Isolated,
}

struct GateInner {
    started: Instant,
    timeout_ms: u64,
    backend: GateBackend,
    inputs: InputOwnership,
    stop: RefCell<Option<StopInfo>>,
    last_pause_seen: Cell<Duration>,
    pause_epoch: Cell<u64>,
    /// Time spent waiting in the desktop control queue before owning a batch.
    queue_wait: Cell<Duration>,
    /// Whether a managed batch was acquired and overlay activity started.
    overlay_active: Cell<bool>,
}

/// Execution gate shared by the JS interrupt handler and every host call.
/// In managed mode it lazily acquires a core control batch on the first
/// policy-permitted desktop operation; pure JS, logging, help, invalid input,
/// and policy-denied scripts never touch desktop control, hooks, or overlay.
/// In isolated test mode it enforces local timeouts/checkpoints without
/// touching global desktop control.
#[derive(Clone)]
struct Gate {
    inner: Rc<GateInner>,
}

impl Gate {
    fn new_managed(started: Instant, timeout_ms: u64, inputs: InputOwnership) -> Self {
        Self {
            inner: Rc::new(GateInner {
                started,
                timeout_ms,
                backend: GateBackend::Managed(RefCell::new(None)),
                inputs,
                stop: RefCell::new(None),
                last_pause_seen: Cell::new(Duration::ZERO),
                pause_epoch: Cell::new(0),
                queue_wait: Cell::new(Duration::ZERO),
                overlay_active: Cell::new(false),
            }),
        }
    }

    fn new_isolated(started: Instant, timeout_ms: u64, inputs: InputOwnership) -> Self {
        Self {
            inner: Rc::new(GateInner {
                started,
                timeout_ms,
                backend: GateBackend::Isolated,
                inputs,
                stop: RefCell::new(None),
                last_pause_seen: Cell::new(Duration::ZERO),
                pause_epoch: Cell::new(0),
                queue_wait: Cell::new(Duration::ZERO),
                overlay_active: Cell::new(false),
            }),
        }
    }

    fn managed(&self) -> bool {
        matches!(&self.inner.backend, GateBackend::Managed(_))
    }

    fn overlay_active(&self) -> bool {
        self.inner.overlay_active.get()
    }

    /// Lazily acquires the desktop control batch on the first permitted
    /// non-log/non-help host operation. Isolated runs never acquire a batch.
    fn ensure_batch(&self) -> Result<(), StopInfo> {
        if let Some(existing) = self.stop_error() {
            return Err(existing);
        }
        let GateBackend::Managed(cell) = &self.inner.backend else {
            return Ok(());
        };
        if cell.borrow().is_some() {
            return Ok(());
        }
        let wait_started = Instant::now();
        let acquired = control::Batch::acquire();
        let waited = wait_started.elapsed();
        self.inner.queue_wait.set(
            self.inner
                .queue_wait
                .get()
                .saturating_add(waited),
        );
        match acquired {
            Ok(batch) => {
                *cell.borrow_mut() = Some(batch);
                overlay::ensure_started();
                overlay::begin_activity();
                self.inner.overlay_active.set(true);
                prewarm_apps_once();
                Ok(())
            }
            Err(err) => {
                let info = if control::cancelled() {
                    self.record_stop("cancelled", self.cancel_message())
                } else {
                    self.record_stop("control_unavailable", err)
                };
                Err(info)
            }
        }
    }

    fn paused_duration(&self) -> Duration {
        match &self.inner.backend {
            GateBackend::Managed(cell) => cell
                .borrow()
                .as_ref()
                .map(|b| b.paused_duration())
                .unwrap_or(Duration::ZERO),
            GateBackend::Isolated => Duration::ZERO,
        }
    }

    fn active_elapsed(&self) -> Duration {
        self.inner
            .started
            .elapsed()
            .saturating_sub(self.paused_duration())
            .saturating_sub(self.inner.queue_wait.get())
    }

    fn pause_epoch(&self) -> u64 {
        self.inner.pause_epoch.get()
    }

    fn observe_pause(&self) -> bool {
        let current = self.paused_duration();
        if current > self.inner.last_pause_seen.get() {
            self.inner.last_pause_seen.set(current);
            self.inner.pause_epoch.set(self.inner.pause_epoch.get().saturating_add(1));
            // Never keep injected keys held across a user pause.
            self.inner.inputs.release_all();
            true
        } else {
            false
        }
    }

    fn stop_error(&self) -> Option<StopInfo> {
        self.inner.stop.borrow().clone()
    }

    fn record_stop(&self, code: &'static str, message: String) -> StopInfo {
        let mut guard = self.inner.stop.borrow_mut();
        if let Some(existing) = guard.as_ref() {
            if code == "cancelled" && existing.code != "cancelled" {
                let info = StopInfo { code, message };
                *guard = Some(info.clone());
                return info;
            }
            return existing.clone();
        }
        let info = StopInfo { code, message };
        *guard = Some(info.clone());
        info
    }

    fn timed_out_message(&self) -> String {
        format!("script timed out after {} ms", self.inner.timeout_ms)
    }

    fn cancel_message(&self) -> String {
        "script cancelled by control request".to_string()
    }

    fn external_cancelled(&self) -> bool {
        match &self.inner.backend {
            GateBackend::Managed(_) => control::cancelled(),
            GateBackend::Isolated => false,
        }
    }

    /// Cooperative checkpoint: blocks while paused, revalidates on continue,
    /// releases held inputs after a pause, and enforces cancellation/timeout.
    fn checkpoint(&self) -> Result<(), StopInfo> {
        if let Some(existing) = self.stop_error() {
            return Err(existing);
        }
        if let GateBackend::Managed(cell) = &self.inner.backend {
            let mut borrow = cell.borrow_mut();
            if let Some(batch) = borrow.as_mut() {
                if let Err(err) = batch.checkpoint() {
                    let info = if control::cancelled() {
                        self.record_stop("cancelled", self.cancel_message())
                    } else if err.to_ascii_lowercase().contains("foreground") {
                        self.record_stop("foreground_changed", err)
                    } else {
                        self.record_stop("control_error", err)
                    };
                    return Err(info);
                }
            }
        }
        self.observe_pause();
        if self.external_cancelled() {
            return Err(self.record_stop("cancelled", self.cancel_message()));
        }
        if self.active_elapsed() >= Duration::from_millis(self.inner.timeout_ms) {
            return Err(self.record_stop("timed_out", self.timed_out_message()));
        }
        Ok(())
    }

    fn interrupt_check(&self) -> bool {
        self.checkpoint().is_err()
    }

    fn poll_stop(&self) -> bool {
        self.checkpoint().is_err()
    }

    /// Non-blocking final observation used during cleanup.
    fn final_stop(&self) -> Option<StopInfo> {
        self.observe_pause();
        if self.external_cancelled() {
            return Some(self.record_stop("cancelled", self.cancel_message()));
        }
        if self.active_elapsed() >= Duration::from_millis(self.inner.timeout_ms) {
            return Some(self.record_stop("timed_out", self.timed_out_message()));
        }
        self.stop_error()
    }

    fn control_status(&self) -> String {
        match &self.inner.backend {
            GateBackend::Managed(cell) => {
                if cell.borrow().is_some() {
                    control::status()
                } else {
                    "not started".to_string()
                }
            }
            GateBackend::Isolated => "isolated".to_string(),
        }
    }

    fn finish(&self) {
        if let GateBackend::Managed(cell) = &self.inner.backend {
            let _ = cell.borrow_mut().take();
        }
    }

    fn record_action(&self, action: String) {
        if self.managed() {
            overlay::record_action(action);
        }
    }

    fn set_focus_region(&self, region: Option<jump_core::Rect>) {
        if self.managed() {
            overlay::set_focus_region(region);
        }
    }
}

struct BatchCleanupGuard {
    controller: Option<Arc<Controller>>,
    gate: Gate,
    finished: bool,
}

impl BatchCleanupGuard {
    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.gate.inner.inputs.release_all();
        if let Some(controller) = &self.controller {
            controller.finish_batch();
        }
        self.gate.finish();
    }
}

impl Drop for BatchCleanupGuard {
    fn drop(&mut self) {
        self.finish();
    }
}

fn sync_pause_state(state: &Rc<RefCell<HostState>>, gate: &Gate) {
    let epoch = gate.pause_epoch();
    let mut st = state.borrow_mut();
    if st.pause_epoch != epoch {
        st.pause_epoch = epoch;
        st.inputs.release_all();
        // Pre-pause captures and coordinate spaces are stale after user takeover.
        st.images.clear();
        st.image_bytes = 0;
        st.coord_space = None;
        st.marks.clear();
        st.uia_window = None;
    }
}

fn snapshot_state(state: &Rc<RefCell<HostState>>) -> (Vec<String>, Vec<ImageOut>, Option<(String, String)>, u32, f64, u32) {
    let mut st = state.borrow_mut();
    let logs = st.logs.clone();
    let images = st.images.clone();
    let last_error = st.last_error.clone();
    let screenshots = st.screenshots;
    let screenshots_ms = st.screenshots_ms;
    let host_calls = st.host_calls;
    // Release retained resources as soon as the result snapshot is taken.
    st.images.clear();
    st.image_bytes = 0;
    st.logs.clear();
    st.log_chars = 0;
    st.coord_space = None;
    st.marks.clear();
    st.uia_window = None;
    (logs, images, last_error, screenshots, screenshots_ms, host_calls)
}

/// Runs a CodeMode script synchronously on the current thread as a managed
/// execution batch with policy checks, control checkpoints, and cleanup.
/// Never panics due to script errors: it returns them in `RunOutput`.
pub fn run_script(controller: Arc<Controller>, code: String, opts: RunOptions) -> RunOutput {
    run_script_inner(Some(controller), code, opts)
}

/// Safe offline runner for unit tests and policy probes: it uses the same
/// sandbox, budgets, policy gating, and local timeouts, but never acquires a
/// desktop control batch, never calls the controller, and never touches the
/// overlay or other desktop hooks. Native host operations are rejected.
pub fn run_script_isolated(code: &str, opts: RunOptions) -> RunOutput {
    run_script_inner(None, code.to_string(), opts)
}

fn run_script_inner(controller: Option<Arc<Controller>>, code: String, opts: RunOptions) -> RunOutput {
    let id = new_run_id();
    let attempt_started = Instant::now();
    if code.len() > MAX_SCRIPT_BYTES {
        let msg = format!(
            "script is too large ({} bytes; maximum {} bytes)",
            code.len(),
            MAX_SCRIPT_BYTES
        );
        return preflight_output(id, RunState::Rejected, "script_too_large", msg, attempt_started);
    }
    let timeout_ms = opts.timeout_ms.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
    let max_images = opts.max_images.min(DEFAULT_MAX_IMAGES);
    let policy = Rc::new(policy::Policy::from_env());
    let inputs = InputOwnership::new();

    // The script execution timeout excludes paused time and time spent waiting
    // in the desktop control queue when a batch is lazily acquired.
    let started = Instant::now();

    let (gate, mut cleanup) = if let Some(controller) = controller {
        // Managed gates acquire their control batch lazily on the first
        // policy-permitted desktop operation, so startup/pure/denied scripts
        // never install input hooks or start overlay threads.
        let gate = Gate::new_managed(started, timeout_ms, inputs.clone());
        let cleanup = BatchCleanupGuard {
            controller: Some(controller),
            gate: gate.clone(),
            finished: false,
        };
        (gate, cleanup)
    } else {
        let gate = Gate::new_isolated(started, timeout_ms, inputs.clone());
        let cleanup = BatchCleanupGuard {
            controller: None,
            gate: gate.clone(),
            finished: false,
        };
        (gate, cleanup)
    };

    // Ends overlay activity only if a managed batch was actually acquired.
    struct OverlayActivityGuard {
        gate: Gate,
    }
    impl Drop for OverlayActivityGuard {
        fn drop(&mut self) {
            if self.gate.overlay_active() {
                overlay::end_activity();
            }
        }
    }
    let overlay_guard = OverlayActivityGuard { gate: gate.clone() };

    let state = Rc::new(RefCell::new(HostState::new(max_images, inputs.clone())));
    let rt = match Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            let msg = format!("failed to initialize QuickJS runtime: {e}");
            return early_failed_output(id, "runtime_error", msg, &state, &gate, &mut cleanup, started);
        }
    };
    rt.set_memory_limit(128 * 1024 * 1024);
    rt.set_max_stack_size(1024 * 1024);
    {
        let ih_gate = gate.clone();
        rt.set_interrupt_handler(Some(Box::new(move || ih_gate.interrupt_check())));
    }

    let ctx = match Context::full(&rt) {
        Ok(ctx) => ctx,
        Err(e) => {
            let msg = format!("failed to initialize QuickJS context: {e}");
            drop(rt);
            return early_failed_output(id, "runtime_error", msg, &state, &gate, &mut cleanup, started);
        }
    };

    let controller_for_run = cleanup.controller.clone();
    let run_result: Result<String, String> = ctx.with(|ctx| {
        run_in_context(ctx, controller_for_run, &code, &state, &gate, &policy)
    });
    // Drop JS context/runtime first so host closures release their gate reference.
    drop(ctx);
    drop(rt);

    let stop_info = gate.final_stop();
    sync_pause_state(&state, &gate);
    let paused_ms = gate.paused_duration().as_secs_f64() * 1000.0;
    let total_ms = started.elapsed().as_secs_f64() * 1000.0;
    let (logs, images, last_error, screenshots, screenshots_ms, host_calls) =
        snapshot_state(&state);
    // Release inputs, finish controller batch state, and drop the control batch on every exit.
    cleanup.finish();
    drop(overlay_guard);

    let timings = RunTimings {
        total_ms,
        paused_ms,
        screenshots,
        screenshots_ms,
        host_calls,
    };

    if let Some(stop) = stop_info {
        return failure_output(
            id,
            state_for_error_code(stop.code),
            stop.code,
            stop.message,
            logs,
            images,
            timings,
        );
    }

    match run_result {
        Ok(result_json) => {
            let parsed: Value = serde_json::from_str(&result_json).unwrap_or(Value::Null);
            let result_text = truncate(
                parsed
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                MAX_RESULT_CHARS,
            );
            let mut text_parts: Vec<String> = Vec::new();
            if !result_text.trim().is_empty() {
                text_parts.push(result_text.clone());
            }
            if !logs.is_empty() {
                text_parts.push(format!(
                    "[console]\n{}",
                    truncate(&logs.join("\n"), MAX_LOGS_OUTPUT_CHARS)
                ));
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
            let text = truncate(&text_parts.join("\n\n"), MAX_OUTPUT_CHARS);
            RunOutput {
                id,
                state: RunState::Completed,
                ok: true,
                text,
                result_text,
                logs,
                images,
                error: None,
                error_info: None,
                timings,
            }
        }
        Err(err) => {
            let (state, code, message) = classify_run_error(&err, &last_error);
            failure_output(id, state, &code, message, logs, images, timings)
        }
    }
}

fn early_failed_output(
    id: String,
    code: &str,
    message: String,
    state: &Rc<RefCell<HostState>>,
    gate: &Gate,
    cleanup: &mut BatchCleanupGuard,
    started: Instant,
) -> RunOutput {
    let stopped = gate.final_stop();
    sync_pause_state(state, gate);
    let paused_ms = gate.paused_duration().as_secs_f64() * 1000.0;
    let total_ms = started.elapsed().as_secs_f64() * 1000.0;
    let (logs, images, _last_error, screenshots, screenshots_ms, host_calls) =
        snapshot_state(state);
    cleanup.finish();
    let timings = RunTimings {
        total_ms,
        paused_ms,
        screenshots,
        screenshots_ms,
        host_calls,
    };
    if let Some(stop) = stopped {
        return failure_output(
            id,
            state_for_error_code(stop.code),
            stop.code,
            stop.message,
            logs,
            images,
            timings,
        );
    }
    failure_output(id, state_for_error_code(code), code, message, logs, images, timings)
}

fn classify_run_error(err: &str, last_error: &Option<(String, String)>) -> (RunState, String, String) {
    if let Some((code, message)) = last_error {
        if !message.is_empty() && err.contains(message) {
            return (state_for_error_code(code), code.clone(), err.to_string());
        }
    }
    (RunState::Failed, "runtime_error".to_string(), err.to_string())
}

fn preflight_output(id: String, state: RunState, code: &str, message: String, started: Instant) -> RunOutput {
    let timings = RunTimings {
        total_ms: started.elapsed().as_secs_f64() * 1000.0,
        ..Default::default()
    };
    failure_output(id, state, code, message, Vec::new(), Vec::new(), timings)
}

fn failure_output(
    id: String,
    state: RunState,
    code: &str,
    err: String,
    logs: Vec<String>,
    images: Vec<ImageOut>,
    timings: RunTimings,
) -> RunOutput {
    let err = truncate(&err, MAX_ERROR_CHARS);
    RunOutput {
        id,
        state,
        ok: false,
        text: error_text(&err, &logs),
        result_text: String::new(),
        logs,
        images,
        error: Some(err.clone()),
        error_info: Some(RunError::new(code, err)),
        timings,
    }
}

fn error_text(err: &str, logs: &[String]) -> String {
    let mut s = format!("ERROR: {}", truncate(err, MAX_ERROR_CHARS));
    if !logs.is_empty() {
        s.push_str("\n\n[console]\n");
        s.push_str(&truncate(&logs.join("\n"), MAX_LOGS_OUTPUT_CHARS));
    }
    truncate(&s, MAX_OUTPUT_CHARS)
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    const SUFFIX: &str = "\n...(truncated)";
    let suffix_len = SUFFIX.chars().count();
    if max_chars <= suffix_len {
        return s.chars().take(max_chars).collect();
    }
    let mut out: String = s.chars().take(max_chars - suffix_len).collect();
    out.push_str(SUFFIX);
    out
}

fn run_in_context(
    ctx: Ctx<'_>,
    controller: Option<Arc<Controller>>,
    code: &str,
    state: &Rc<RefCell<HostState>>,
    gate: &Gate,
    policy: &Rc<policy::Policy>,
) -> Result<String, String> {
    let host_fn = {
        let controller = controller;
        let state = state.clone();
        let gate = gate.clone();
        let policy = policy.clone();
        move |method: String, args_json: String| -> String {
            host_call(
                controller.as_ref(),
                &state,
                &gate,
                &policy,
                &method,
                &args_json,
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

fn host_error_json(code: &str, message: &str) -> String {
    json!({ "ok": false, "error": message, "code": code }).to_string()
}

fn classify_host_error(message: &str) -> &'static str {
    let lower = message.to_ascii_lowercase();
    if lower.contains("timed out") || lower.contains("timeout") {
        "timed_out"
    } else if lower.contains("cancelled") || lower.contains("canceled") || lower.contains("emergency") {
        "cancelled"
    } else if lower.contains("budget")
        || lower.contains("limit reached")
        || lower.contains("too many")
        || lower.contains("too large")
    {
        "budget_exceeded"
    } else if lower.contains("trust")
        || lower.contains("digest")
        || lower.contains("tamper")
        || lower.contains("approval")
        || lower.contains("reparse")
    {
        "flow_integrity"
    } else if lower.contains("disabled in isolated") {
        "desktop_unavailable"
    } else {
        "host_error"
    }
}

fn host_call(
    controller: Option<&Arc<Controller>>,
    state: &Rc<RefCell<HostState>>,
    gate: &Gate,
    policy: &policy::Policy,
    method: &str,
    args_json: &str,
) -> String {
    // Cooperative checkpoint before every host operation (including log/help).
    if let Err(stop) = gate.checkpoint() {
        sync_pause_state(state, gate);
        state.borrow_mut().remember_error(stop.code, &stop.message);
        return host_error_json(stop.code, &stop.message);
    }
    sync_pause_state(state, gate);

    let args: Value = if args_json.trim().is_empty() || args_json.trim() == "null" {
        Value::Null
    } else {
        match serde_json::from_str(args_json) {
            Ok(v) => v,
            Err(e) => {
                let msg = format!("invalid host arguments: {e}");
                state.borrow_mut().remember_error("invalid_arguments", &msg);
                return host_error_json("invalid_arguments", &msg);
            }
        }
    };

    // Gate every host operation, including logging, help, and nested flow code.
    if let Err(err) = policy.check(method, &args) {
        state.borrow_mut().remember_error("permission_denied", &err);
        return host_error_json("permission_denied", &err);
    }

    if method == "log" {
        let level = args.get("level").and_then(Value::as_str).unwrap_or("log");
        let message = args.get("message").and_then(Value::as_str).unwrap_or("");
        state.borrow_mut().push_log(level, message);
        return json!({ "ok": true, "value": null }).to_string();
    }

    // `help` is read-only text and needs no desktop control batch. Every other
    // policy-permitted host operation lazily acquires the managed control batch
    // (queues, installs/verifies input safety hooks, starts overlay/controls).
    if method != "help" {
        if let Err(stop) = gate.ensure_batch() {
            sync_pause_state(state, gate);
            state.borrow_mut().remember_error(stop.code, &stop.message);
            return host_error_json(stop.code, &stop.message);
        }
    }

    {
        let mut st = state.borrow_mut();
        st.host_calls = st.host_calls.saturating_add(1);
    }

    let result = dispatch(controller, state, gate, method, &args);

    // Check cancellation/timeout/pause again after any native call before returning to JS.
    if let Err(stop) = gate.checkpoint() {
        sync_pause_state(state, gate);
        state.borrow_mut().remember_error(stop.code, &stop.message);
        return host_error_json(stop.code, &stop.message);
    }
    sync_pause_state(state, gate);

    match result {
        Ok(value) => json!({ "ok": true, "value": value }).to_string(),
        Err(e) => {
            let msg = e.to_string();
            if let Some(stop) = gate.stop_error() {
                sync_pause_state(state, gate);
                state.borrow_mut().remember_error(stop.code, &stop.message);
                return host_error_json(stop.code, &stop.message);
            }
            let code = classify_host_error(&msg);
            state.borrow_mut().remember_error(code, &msg);
            host_error_json(code, &msg)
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

/// Response `value` for `uia.setValue`: protected/password fields never echo the supplied
/// value, whether the write used ValuePattern or the keyboard fallback.
fn uia_set_value_echo(protected: bool, value: &str) -> String {
    if protected {
        String::new()
    } else {
        value.to_string()
    }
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

fn clip_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        s.chars().take(max_chars.saturating_sub(1)).collect::<String>() + "…"
    }
}

fn flow_description(text: &str) -> String {
    let desc = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("// @description:").map(|s| s.trim().to_string()))
        .unwrap_or_default();
    let flat = desc.replace(['\r', '\n', '\t'], " ");
    clip_chars(flat.trim(), MAX_FLOW_DESCRIPTION_CHARS)
}

fn read_flow_preview(path: &std::path::Path) -> Option<String> {
    use std::io::Read as _;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.file_type().is_symlink() {
        return None;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return None;
        }
    }
    if meta.len() > MAX_FLOW_BYTES as u64 {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::with_capacity(meta.len().min(64 * 1024) as usize);
    let mut limited = file.take((MAX_FLOW_BYTES as u64) + 1);
    limited.read_to_end(&mut buf).ok()?;
    if buf.len() > MAX_FLOW_BYTES {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn flows_list() -> Vec<Value> {
    let mut names: Vec<String> = Vec::new();
    let Ok(rd) = std::fs::read_dir(flows_dir()) else {
        return Vec::new();
    };
    let mut inspected = 0usize;
    for entry in rd.flatten() {
        inspected += 1;
        if inspected > MAX_FLOW_SCAN_ENTRIES * 4 || names.len() >= MAX_FLOW_SCAN_ENTRIES {
            break;
        }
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
        if !valid_flow_name(stem) {
            continue;
        }
        names.push(stem.to_string());
    }
    names.sort();
    names.dedup();
    let mut out = Vec::new();
    for name in names.into_iter().take(MAX_FLOW_LIST_ENTRIES) {
        let Ok(path) = flow_path(&name) else {
            continue;
        };
        // Verified flows expose their description; unverified local files are still
        // listed by bounded metadata so caps are observable, but their untrusted
        // description content is never surfaced (and read/run still fail closed).
        if let Ok(text) = policy::read_flow(&path) {
            out.push(json!({
                "name": name,
                "description": flow_description(&text),
                "chars": text.chars().count(),
            }));
        } else if let Some(text) = read_flow_preview(&path) {
            out.push(json!({
                "name": name,
                "description": "",
                "chars": text.chars().count(),
            }));
        }
    }
    out
}

fn flows_read(name: &str) -> jump_core::Result<String> {
    let path = flow_path(name)?;
    policy::read_flow(&path).map_err(|e| jump_core::JumError::msg(e))
}

fn flows_save(name: &str, code: &str, description: &str) -> jump_core::Result<Value> {
    let path = flow_path(name)?;
    let desc = description.replace(['\r', '\n'], " ");
    let mut content = String::new();
    if !desc.trim().is_empty() {
        content.push_str(&format!("// @description: {}\n", desc.trim()));
    }
    content.push_str(code);
    if !content.ends_with('\n') {
        content.push('\n');
    }
    if content.len() > MAX_FLOW_BYTES {
        return Err(jump_core::JumError::msg(format!(
            "flow code too large ({} bytes; limit {} bytes)",
            content.len(),
            MAX_FLOW_BYTES
        )));
    }
    policy::save_flow(&path, &content).map_err(|e| jump_core::JumError::msg(e))?;
    Ok(json!({
        "name": name,
        "path": path.to_string_lossy(),
        "chars": code.chars().count(),
    }))
}

fn flows_remove(name: &str) -> jump_core::Result<bool> {
    let path = flow_path(name)?;
    let existed = std::fs::symlink_metadata(&path)
        .map(|m| m.file_type().is_file() && !m.file_type().is_symlink())
        .unwrap_or(false);
    policy::forget_flow(&path).map_err(|e| jump_core::JumError::msg(e))?;
    Ok(existed)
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

fn profile_for_display() -> String {
    let raw = std::env::var("JUMP_PROFILE").unwrap_or_default();
    let normalized = raw.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "observe" | "supervised" | "autonomous" => normalized,
        "" => "observe".to_string(),
        _ => "invalid (fail closed)".to_string(),
    }
}

fn help_text_for(gate: &Gate) -> String {
    let allowed = match std::env::var("JUMP_ALLOWED_OPS") {
        Ok(v) if !v.trim().is_empty() => clip_chars(v.trim(), 500),
        _ => "(profile default)".to_string(),
    };
    format!(
        "{HELP_TEXT}\n\n## Current execution grants\n- profile: {}\n- allowed ops: {}\n- control status: {}\n- isolated test mode: {}\n",
        profile_for_display(),
        allowed,
        gate.control_status(),
        if gate.managed() { "no" } else { "yes" }
    )
}

fn dispatch_flow(gate: &Gate, method: &str, args: &Value) -> Option<jump_core::Result<Value>> {
    match method {
        "flows.list" => Some(Ok(json!(flows_list()))),
        "flows.read" => {
            let name = args.get("name").and_then(Value::as_str).unwrap_or("");
            Some(flows_read(name).map(Value::String))
        }
        "flows.save" => {
            let name = args.get("name").and_then(Value::as_str).unwrap_or("");
            let code = args.get("code").and_then(Value::as_str).unwrap_or("");
            let description = args.get("description").and_then(Value::as_str).unwrap_or("");
            Some(flows_save(name, code, description).map(|saved| {
                gate.record_action(format!("Save flow \"{}\"", preview_text(name, 28)));
                saved
            }))
        }
        "flows.remove" => {
            let name = args.get("name").and_then(Value::as_str).unwrap_or("");
            Some(flows_remove(name).map(|removed| json!({ "removed": removed })))
        }
        _ => None,
    }
}

fn dispatch(
    controller: Option<&Arc<Controller>>,
    state: &Rc<RefCell<HostState>>,
    gate: &Gate,
    method: &str,
    args: &Value,
) -> jump_core::Result<Value> {
    let Some(controller_arc) = controller else {
        if method == "help" {
            return Ok(Value::String(help_text_for(gate)));
        }
        if let Some(flow_result) = dispatch_flow(gate, method, args) {
            return flow_result;
        }
        return Err(jump_core::JumError::msg(format!(
            "desktop operation {method:?} is disabled in isolated test mode"
        )));
    };
    let controller: &Controller = controller_arc.as_ref();
    if method == "help" {
        return Ok(Value::String(help_text_for(gate)));
    }
    if let Some(flow_result) = dispatch_flow(gate, method, args) {
        return flow_result;
    }
    let stop_check = {
        let gate = gate.clone();
        move || gate.poll_stop()
    };

    match method {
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
                let raw_len = shot.bytes.len();
                if raw_len > MAX_IMAGE_BYTES_PER_IMAGE {
                    return Err(jump_core::JumError::invalid(format!(
                        "image budget exceeded: capture is {raw_len} bytes; per-image limit is {MAX_IMAGE_BYTES_PER_IMAGE} bytes"
                    )));
                }
                if st.image_bytes.saturating_add(raw_len) > MAX_IMAGE_BYTES_TOTAL {
                    return Err(jump_core::JumError::invalid(format!(
                        "image budget exceeded: total attached images exceed {MAX_IMAGE_BYTES_TOTAL} bytes; use attach:false or split the work into another execute call"
                    )));
                }
                let data = B64.encode(&shot.bytes);
                st.images.push(ImageOut {
                    mime: "image/jpeg",
                    data,
                });
                st.image_bytes += raw_len;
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
            gate.set_focus_region(if region_capture {
                Some(shot.screen)
            } else {
                None
            });
            gate.record_action(if attach {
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
            gate.record_action(format!("{verb} {sx}, {sy}"));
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
            gate.record_action(format!("Move to {sx}, {sy}"));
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
            gate.record_action(format!("Drag ({fx}, {fy}) → ({tx}, {ty})"));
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
                gate.record_action(if dx == 0 {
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
            gate.record_action(format!("Key {combo}"));
            Ok(json!({ "combo": combo }))
        }
        "keyDown" => {
            let key = args
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| jump_core::JumError::invalid("keyDown: missing 'key'"))?;
            state.borrow().inputs.key_down(key)?;
            gate.record_action(format!("Hold {key}"));
            Ok(json!({ "key": key }))
        }
        "keyUp" => {
            let key = args
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| jump_core::JumError::invalid("keyUp: missing 'key'"))?;
            state.borrow().inputs.key_up(key)?;
            gate.record_action(format!("Release {key}"));
            Ok(json!({ "key": key }))
        }
        "type" => {
            let text = args.get("text").and_then(Value::as_str).unwrap_or("");
            let opts_val = args.get("opts").cloned().unwrap_or(Value::Null);
            let opts: TypeOpts = parse_args(&opts_val, "type options")?;
            controller.type_text(text, &opts)?;
            gate.record_action(type_overlay_label(text));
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
            gate.record_action(format!("Focus \"{}\"", preview_text(&info.title, 34)));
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
            gate.record_action(format!("Open \"{}\"", preview_text(&res.target, 30)));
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
            if let Some(stop) = gate.stop_error() {
                return Err(jump_core::JumError::msg(stop.message));
            }
            match &res.found {
                Some(w) => {
                    gate.record_action(format!("Window \"{}\"", preview_text(&w.title, 34)))
                }
                None => gate.record_action("Wait for window (timeout)".to_string()),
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
            gate.record_action(format!("UIA click \"{}\"", preview_text(&info.name, 30)));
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
                    gate.record_action(format!("UIA invoke \"{}\"", preview_text(&name, 30)));
                    return Ok(json!({ "name": name, "via": "invokePattern" }));
                }
            }
            let info = jump_core::uia::element_info(hwnd, id)?;
            let c = info.rect.center();
            controller.click(c.x, c.y, &ClickOpts::default())?;
            gate.record_action(format!("UIA click \"{}\"", preview_text(&info.name, 30)));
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
            let mut protected = false;
            if use_pattern {
                match jump_core::uia::set_value(hwnd, id, value)? {
                    jump_core::uia::SetValueOutcome::Set { name, value: echoed } => {
                        gate.record_action(format!(
                            "UIA type {} chars into \"{}\"",
                            value.chars().count(),
                            preview_text(&name, 24)
                        ));
                        return Ok(json!({ "name": name, "value": echoed, "via": "valuePattern" }));
                    }
                    jump_core::uia::SetValueOutcome::FallbackKeys {
                        protected: is_protected,
                        ..
                    } => {
                        protected = is_protected;
                    }
                }
            }
            let info = jump_core::uia::element_info(hwnd, id)?;
            protected = protected || info.protected;
            let c = info.rect.center();
            controller.click(c.x, c.y, &ClickOpts::default())?;
            controller.press("ctrl+a", &PressOpts::default())?;
            controller.press("backspace", &PressOpts::default())?;
            controller.type_text(value, &TypeOpts::default())?;
            gate.record_action(format!(
                "UIA type {} chars into \"{}\"",
                value.chars().count(),
                preview_text(&info.name, 24)
            ));
            let echoed = uia_set_value_echo(protected, value);
            Ok(json!({ "name": info.name, "value": echoed, "via": "keys", "x": c.x, "y": c.y }))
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
            if let Some(stop) = gate.stop_error() {
                return Err(jump_core::JumError::msg(stop.message));
            }
            if res.changed {
                gate.record_action("Change on screen".to_string());
            }
            Ok(json!(res))
        }
        "wait" => {
            let ms = args
                .get("ms")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .clamp(0.0, 600_000.0) as u64;
            // Wait duration is measured in active (non-paused) execution time.
            let started_active = gate.active_elapsed();
            let target = started_active + Duration::from_millis(ms);
            loop {
                if let Err(stop) = gate.checkpoint() {
                    return Err(jump_core::JumError::msg(stop.message));
                }
                let now = gate.active_elapsed();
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

    /// All tests use the isolated runner: no controller, control batch, overlay,
    /// or other desktop hook is touched.
    fn run(code: &str, timeout_ms: u64) -> RunOutput {
        run_script_isolated(
            code,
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
        assert_eq!(r.state, RunState::Completed);
        assert!(r.error_info.is_none());
    }

    #[test]
    fn js_error_is_captured_with_location() {
        let r = run("throw new Error('boom');", 5000);
        assert!(!r.ok);
        assert_eq!(r.state, RunState::Failed);
        assert_eq!(r.error_code(), Some("runtime_error"));
        let err = r.error.unwrap_or_default();
        assert!(err.contains("boom"), "err: {err}");
        assert!(err.contains("jump_code.js:1"), "err: {err}");
    }

    #[test]
    fn infinite_loop_times_out() {
        let r = run("while (true) {}", 250);
        assert!(!r.ok);
        assert_eq!(r.state, RunState::TimedOut);
        assert_eq!(r.error_code(), Some("timed_out"));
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
    fn structured_fields_and_unique_ids() {
        let a = run("return 1;", 5000);
        let b = run("return 2;", 5000);
        assert!(a.ok && b.ok);
        assert_ne!(a.id, b.id);
        let v = a.to_structured();
        assert_eq!(v["id"], a.id);
        assert_eq!(v["runId"], a.id);
        assert_eq!(v["state"], "completed");
        assert_eq!(v["ok"], true);
        assert!(v["error"].is_null());
    }

    #[test]
    fn script_size_limit_rejected_before_execution() {
        let code = " ".repeat(MAX_SCRIPT_BYTES + 1);
        let r = run(&code, 5000);
        assert!(!r.ok);
        assert_eq!(r.state, RunState::Rejected);
        assert_eq!(r.error_code(), Some("script_too_large"));
        assert!(r.images.is_empty());
        let structured = r.to_structured();
        assert_eq!(structured["error"]["code"], "script_too_large");
    }

    #[test]
    fn isolated_native_operations_are_gated_without_desktop_hooks() {
        let code = "try { await jump.click(10, 10, {screen:true}); return 'ran'; } catch (e) { return String(e.code || 'error'); }";
        let r = run(code, 5000);
        assert!(r.ok, "error: {:?}", r.error);
        assert!(
            r.result_text == "permission_denied" || r.result_text == "desktop_unavailable",
            "unexpected result: {}",
            r.result_text
        );
        assert!(r.images.is_empty());
    }

    #[test]
    fn saved_flows_are_sandboxed_js_only() {
        let r = run(
            "try { await jump.flows.read('../secret'); return 'bad'; } catch (e) { return 'rejected'; }",
            5000,
        );
        assert!(r.ok, "error: {:?}", r.error);
        assert_eq!(r.result_text, "rejected");
    }

    #[test]
    fn flow_names_and_descriptions_are_bounded() {
        assert!(valid_flow_name("save-note_1.v2"));
        assert!(!valid_flow_name("../secret"));
        assert!(!valid_flow_name(".hidden"));
        assert!(!valid_flow_name("a/b"));
        let huge = format!("// @description: {}\nreturn 1;", "x".repeat(500));
        let desc = flow_description(&huge);
        assert!(desc.chars().count() <= MAX_FLOW_DESCRIPTION_CHARS);
    }

    #[test]
    fn output_truncation_respects_budget() {
        let long = "a".repeat(500);
        let cut = truncate(&long, 50);
        assert!(cut.chars().count() <= 50);
        assert!(cut.contains("truncated"));
        assert_eq!(truncate("short", 50), "short");
    }

    #[test]
    fn type_overlay_label_redacts_payload() {
        let secret = "do not put this in an overlay";
        let label = type_overlay_label(secret);
        assert_eq!(label, "Type 29 chars");
        assert!(!label.contains(secret));
    }

    #[test]
    fn uia_set_value_echo_never_returns_protected_values() {
        let secret = "correct horse battery staple";
        assert_eq!(uia_set_value_echo(true, secret), "");
        assert!(!uia_set_value_echo(true, secret).contains(secret));
        assert_eq!(uia_set_value_echo(false, secret), secret);
    }

    #[test]
    fn flow_size_limit_matches_policy() {
        assert_eq!(MAX_FLOW_BYTES as u64, policy::MAX_FLOW_BYTES);
    }

    #[test]
    fn managed_gate_is_lazy_without_desktop_state() {
        let gate = Gate::new_managed(Instant::now(), 5000, InputOwnership::new());
        assert!(gate.managed());
        assert!(!gate.overlay_active());
        assert_eq!(gate.control_status(), "not started");
        assert_eq!(gate.paused_duration(), Duration::ZERO);
        assert!(gate.checkpoint().is_ok());
    }
}
