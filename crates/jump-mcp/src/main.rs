mod http;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use clap::{Parser, Subcommand};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::service::{MaybeSendFuture, NotificationContext, RequestContext};
use rmcp::{RoleServer, ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use serde::Deserialize;
use tokio::sync::Semaphore;

use jump_agent::{AgentConfig, list_models, run_task};
use jump_codemode::{
    HELP_TEXT, MAX_SCRIPT_BYTES, MAX_TIMEOUT_MS, MIN_TIMEOUT_MS, RunOptions, run_script,
};
use jump_core::{Controller, overlay};

/// Maximum number of in-flight `execute` calls accepted by this MCP server.
/// This only bounds pending tasks; CodeMode `run_script` owns execution serialization.
const MAX_IN_FLIGHT_EXECUTES: usize = 8;
/// Total bound for the reported client label shown on the overlay (matches overlay's 28-char cap).
const MAX_OVERLAY_SOURCE_CHARS: usize = 28;
/// Prefix that marks the label as client-reported, not verified or authoritative.
const REPORTED_CLIENT_PREFIX: &str = "Reported: ";
/// Client label characters allowed after the reporting prefix.
const MAX_REPORTED_CLIENT_CHARS: usize =
    MAX_OVERLAY_SOURCE_CHARS - REPORTED_CLIENT_PREFIX.len();

const EXECUTE_DESCRIPTION: &str = "Execute JavaScript in the JUMP CodeMode sandbox (QuickJS) with the global `jump` API to control a real Windows desktop: batch a whole flow (launch, wait, inspect, fill, click, verify) in one call, then return a concise string/JSON. Top-level `await` works. Prefer `jump.uia.tree({window, role?, name?, interactiveOnly?})` + `jump.uia.click/setValue/fill/clickText/find` to locate and act on fields/buttons without screenshots, and `jump.screenshot({window, region?})` to capture only the window/area you need. Wait on conditions instead of fixed sleeps: `jump.waitForElement`, `jump.waitForValue`, `jump.waitForWindow`, `jump.waitForWindowClosed`, `jump.waitForFocus`, `jump.actAndVerify`; `jump.launch(app, {waitForWindow})` combines launch+wait. Saved reusable flows live in `jump.flows.list/run/save`. Attached screenshots are returned as images in order. Coordinates for jump.click/move/drag/scroll are pixels of the last attached screenshot; pass {screen:true} for physical screen pixels. Call `help` for the complete API reference and the active server policy. For multi-call work, call `starting` before the first desktop call and `done` when finished or returning control; `starting` keeps the on-screen indicator and safety controls visible between calls while you think, and `done` releases the hold (optional: execute works unchanged without them). Limits: script up to 64 KiB, timeout 30 s by default (100..600000 ms), 8 attached screenshots per call. Permissions come only from the trusted process environment (JUMP_PROFILE=observe|supervised|autonomous, optional JUMP_ALLOWED_OPS); request metadata and clientInfo never grant permissions.";

const HELP_DESCRIPTION: &str = "Return the full JUMP CodeMode API reference for the global `jump` object (capture, mouse, keyboard, windows, apps, state, clipboard, UIA filters/helpers, conditional waits, saved flows, options and examples) plus the active MCP server policy, operation tiers, lifecycle tools (`starting`/`done`) and request limits.";

const STARTING_DESCRIPTION: &str = "Start an explicit JUMP activity hold. Keeps the on-screen indicator and the Pause/Continue/Emergency stop controls visible between execute calls (including while the model is thinking) until `done` is called or the session ends. Call before the first desktop action. Idempotent per session. Optional: `execute` works without it. Fails without latching while an emergency stop is active; emergency stop clears the hold.";

const DONE_DESCRIPTION: &str = "End the explicit JUMP activity hold started by `starting` and return control to the user. Releases the on-screen indicator promptly when no execute batch is still active. Call when the task finishes, fails, or is aborted; safe and idempotent even if `starting` was not called or emergency stop already cleared the hold.";

const SERVER_INSTRUCTIONS: &str = "JUMP (Just Use My PC) provides CodeMode computer use for Windows. Call `execute` with JavaScript that uses the global `jump` API to perform actions and capture screenshots; call `help` for the full API reference and active policy. For multi-call desktop work, call the `starting` tool before your first desktop operation and call `done` when you finish or return control to the user (including on failure/abort); `starting` keeps the on-screen indicator and Pause/Emergency stop controls visible between tool calls while you think, and `done` releases that hold. `starting`/`done` are optional lifecycle tools: `execute` still works without them, existing clients stay compatible, and emergency stop clears the hold until manual reactivation. Batch a complete flow per `execute` call. Prefer text over pixels: use `jump.uia.tree({window, role?, name?, interactiveOnly?})` / `jump.uia.find` + `jump.uia.click/setValue/fill/clickText` to locate and act on inputs/buttons without screenshots, and capture only the window or sub-region you need with `jump.screenshot({window, region?})`. Coordinates default to the pixel space of the last attached screenshot (use {screen:true} for physical pixels). Wait on conditions instead of fixed sleeps: `jump.waitForElement`, `jump.waitForValue`, `jump.waitForWindow`, `jump.waitForWindowClosed`, `jump.waitForFocus`, `jump.actAndVerify`, `jump.observe`; `jump.launch(app, {waitForWindow})` combines launch+wait. Keep output concise, attach only screenshots you must see, and reuse saved recipes with `jump.flows`. The desktop UI may be in Spanish. Permissions are controlled only by the trusted launcher environment (JUMP_PROFILE defaults to observe; JUMP_ALLOWED_OPS optionally narrows or grants operations as documented by `help`). MCP client metadata, clientInfo and tool arguments cannot change the profile, hide on-screen safety controls or grant permissions. Scripts are limited to 64 KiB and timeouts to 100..600000 ms. The recent-actions visual log is hidden by default; set JUMP_OVERLAY_SHOW_ACTIONS=1 in the trusted launcher environment to show it.";

#[derive(Parser, Debug)]
#[command(
    name = "jump",
    version,
    about = "JUMP — Just Use My PC: fast CodeMode computer-use MCP server for Windows"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Run the MCP server over stdio by default, or over Streamable HTTP with `--transport http`.
    Mcp(http::McpArgs),
    /// Run a computer-use task through the OpenCode OpenAI-compatible API (test harness).
    Agent {
        /// Task for the agent (quote it).
        #[arg(required = true)]
        task: Vec<String>,
        /// Model id (overrides JUMP_AGENT_MODEL / .env).
        #[arg(long)]
        model: Option<String>,
        /// Maximum number of LLM turns.
        #[arg(long, default_value_t = 15)]
        max_steps: u32,
        /// Default timeout per execute script in ms.
        #[arg(long)]
        timeout_ms: Option<u64>,
        /// How many latest screenshots to keep in the model history.
        #[arg(long, default_value_t = 2)]
        keep_images: usize,
        /// Optional max_tokens for chat completions.
        #[arg(long)]
        max_tokens: Option<u32>,
        /// Reasoning effort for the model (e.g. low, medium, high; overrides JUMP_AGENT_REASONING).
        #[arg(long)]
        reasoning: Option<String>,
    },
    /// Run generic performance benchmarks: capture, UIA, windows, apps, waits, flows, script overhead.
    Bench {
        /// Repetitions for timed loops.
        #[arg(long, default_value_t = 3)]
        runs: u32,
        /// Print only JSON.
        #[arg(long)]
        json: bool,
    },
    /// Execute JavaScript CodeMode directly (from stdin or interactively) for development.
    Repl,
    /// Check environment, capture, windows, apps and OpenCode API connectivity.
    Doctor,
    /// List chat models available at the configured OpenCode endpoint.
    Models,
    /// Search installed/running apps using the JUMP index.
    Apps {
        /// Optional substring query.
        query: Option<String>,
        /// Force rescan of the Start Menu index.
        #[arg(long)]
        refresh: bool,
    },
}

#[derive(Debug, Deserialize, rmcp::schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExecuteReq {
    /// JavaScript code to run. Use the global `jump` API, `await` freely, and end with `return <concise result>`.
    code: String,
    /// Optional timeout in milliseconds (default 30000, allowed range 100..600000).
    #[serde(default, alias = "timeout_ms")]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, rmcp::schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct HelpReq {}

#[derive(Debug, Deserialize, rmcp::schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct StartingReq {}

#[derive(Debug, Deserialize, rmcp::schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct DoneReq {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Profile {
    Observe,
    Supervised,
    Autonomous,
}

impl Profile {
    fn name(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::Supervised => "supervised",
            Self::Autonomous => "autonomous",
        }
    }
}

/// Operation names classified by the CodeMode policy (kept in sync with
/// `jump_codemode::policy` for help/status display; enforcement lives in CodeMode).
const OBSERVE_OPS: &[&str] = &[
    "help",
    "log",
    "screenshot",
    "windows",
    "state",
    "monitors",
    "apps",
    "wait",
    "waitForWindow",
    "mark",
    "waitForChange",
    "uia.tree",
    "uia.query",
    "uia.fill",
    "flows.list",
    "flows.read",
];
const INTERACTIVE_OPS: &[&str] = &[
    "click",
    "move",
    "drag",
    "scroll",
    "press",
    "keyDown",
    "keyUp",
    "type",
    "focus",
    "uia.click",
    "uia.invoke",
    "uia.setValue",
];
const HIGH_RISK_OPS: &[&str] = &[
    "launch",
    "clipboard.read",
    "clipboard.write",
    "flows.save",
    "flows.remove",
];

fn is_known_op(op: &str) -> bool {
    OBSERVE_OPS.contains(&op) || INTERACTIVE_OPS.contains(&op) || HIGH_RISK_OPS.contains(&op)
}

fn bounded_debug(raw: &str, max_chars: usize) -> String {
    let mut out: String = raw
        .chars()
        .take(max_chars)
        .flat_map(char::escape_default)
        .collect();
    if raw.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

/// Display-only snapshot of the trusted launcher policy. Enforcement is done by
/// CodeMode `run_script` from the same process environment; this is only used
/// for MCP instructions/help and diagnostics and never consults client metadata.
#[derive(Debug, Clone)]
struct PolicySummary {
    profile: Profile,
    allowed_ops: Option<Vec<String>>,
    config_error: Option<String>,
}

impl PolicySummary {
    fn from_env() -> Self {
        let profile_raw = match read_policy_env("JUMP_PROFILE") {
            Ok(value) => value,
            Err(err) => return Self::invalid(err),
        };
        let allowed_raw = match read_policy_env("JUMP_ALLOWED_OPS") {
            Ok(value) => value,
            Err(err) => return Self::invalid(err),
        };
        Self::from_parts(profile_raw.as_deref(), allowed_raw.as_deref())
    }

    fn invalid(err: String) -> Self {
        Self {
            profile: Profile::Observe,
            allowed_ops: None,
            config_error: Some(err),
        }
    }

    fn from_parts(profile_raw: Option<&str>, allowed_raw: Option<&str>) -> Self {
        let profile = parse_profile(profile_raw);
        let allowed = parse_allowed_ops(allowed_raw);
        match (profile, allowed) {
            (Ok(profile), Ok(allowed_ops)) => Self {
                profile,
                allowed_ops,
                config_error: None,
            },
            (profile, allowed) => {
                let mut errors = Vec::new();
                let profile = match profile {
                    Ok(value) => value,
                    Err(err) => {
                        errors.push(err);
                        Profile::Observe
                    }
                };
                let allowed_ops = match allowed {
                    Ok(value) => value,
                    Err(err) => {
                        errors.push(err);
                        None
                    }
                };
                Self {
                    profile,
                    allowed_ops,
                    config_error: Some(errors.join("; ")),
                }
            }
        }
    }

    fn config_error(&self) -> Option<&str> {
        self.config_error.as_deref()
    }

    fn allowed_display(&self) -> String {
        match &self.allowed_ops {
            None => "(not set)".to_string(),
            Some(ops) if ops.is_empty() => "(not set)".to_string(),
            Some(ops) => ops.join(", "),
        }
    }

    fn summary_line(&self) -> String {
        let mut line = format!(
            "profile={} allowed_ops={}",
            self.profile.name(),
            self.allowed_display()
        );
        if let Some(err) = self.config_error() {
            line.push_str(&format!(" configuration=FAIL_CLOSED ({err})"));
        }
        line
    }

    fn help_section(&self) -> String {
        let config = match self.config_error() {
            None => "valid".to_string(),
            Some(err) => format!("INVALID (all operations fail closed): {err}"),
        };
        format!(
            "## MCP server policy and request limits\n\n\
             The active policy is read only from the trusted process environment when the JUMP server starts. \
             MCP client metadata (`clientInfo`, `_meta`, tool arguments, window titles or screen content) is never \
             used to select, elevate or weaken permissions, and clients cannot hide the on-screen safety controls.\n\n\
             - Effective `JUMP_PROFILE`: `{}`\n\
             - Effective `JUMP_ALLOWED_OPS`: {}\n\
             - Configuration: {}\n\n\
             Profiles (enforced by CodeMode `run_script` before native dispatch):\n\
             - `observe` (default): only inspection/read operations: {}.\n\
             - `supervised`: observe operations plus interactive operations ({}). High-impact operations ({}) require an explicit trusted-launcher grant via `JUMP_ALLOWED_OPS`.\n\
             - `autonomous`: all operations unless `JUMP_ALLOWED_OPS` restricts them.\n\n\
             `JUMP_ALLOWED_OPS` is an optional comma/whitespace-separated list of exact operation names. \
             In `observe` it can only narrow the observe set (never grant actions); in `supervised` it becomes \
             the allowlist and grant channel (only listed operations are allowed); in `autonomous` only listed \
             operations are allowed. Empty means not set. Unknown entries or an invalid profile fail closed. \
             Every `flows.*` operation is also denied while JUMP runs elevated or elevation cannot be verified.\n\n\
             Request limits: script up to {} bytes (checked before queueing/dispatch); `timeoutMs` between {} and {} \
             (default {}); at most {} `execute` requests in flight at once (excess requests are rejected, not queued \
             here). CodeMode `run_script` owns execution queueing, checkpoints and per-batch cleanup; held inputs are \
             released when a script ends, is paused, or times out. A per-request cancellation (`notifications/cancelled`) \
             or stdio disconnect prevents a not-yet-started request from running, but does not use the global emergency \
             stop or cancel other jobs. A script already inside `run_script` is not cancelled mid-run by the MCP server \
             and may continue until completion or its timeout because CodeMode exposes no per-job mid-run cancellation \
             handle; a native call already in progress may also take time to return, and process termination cannot run \
             cleanup.\n",
            self.profile.name(),
            self.allowed_display(),
            config,
            OBSERVE_OPS.join(", "),
            INTERACTIVE_OPS.join(", "),
            HIGH_RISK_OPS.join(", "),
            MAX_SCRIPT_BYTES,
            MIN_TIMEOUT_MS,
            MAX_TIMEOUT_MS,
            jump_codemode::DEFAULT_TIMEOUT_MS,
            MAX_IN_FLIGHT_EXECUTES,
        )
    }
}

fn read_policy_env(name: &str) -> Result<Option<String>, String> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(format!("{name} is not valid Unicode; refusing to guess a policy"))
        }
    }
}

fn parse_profile(raw: Option<&str>) -> Result<Profile, String> {
    let value = raw.map(str::trim).filter(|s| !s.is_empty());
    match value {
        None => Ok(Profile::Observe),
        Some(v) if v.eq_ignore_ascii_case("observe") => Ok(Profile::Observe),
        Some(v) if v.eq_ignore_ascii_case("supervised") => Ok(Profile::Supervised),
        Some(v) if v.eq_ignore_ascii_case("autonomous") => Ok(Profile::Autonomous),
        Some(other) => Err(format!(
            "invalid JUMP_PROFILE value {:?}: expected observe, supervised, or autonomous",
            bounded_debug(other, 40)
        )),
    }
}

fn parse_allowed_ops(raw: Option<&str>) -> Result<Option<Vec<String>>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let mut set = std::collections::BTreeSet::new();
    for token in raw.split(|c: char| c == ',' || c.is_ascii_whitespace()) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        if !is_known_op(token) {
            return Err(format!(
                "invalid JUMP_ALLOWED_OPS entry {:?}: unknown operation",
                bounded_debug(token, 40)
            ));
        }
        set.insert(token.to_string());
    }
    if set.is_empty() {
        Ok(None)
    } else {
        Ok(Some(set.into_iter().collect()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ValidatedExecute {
    timeout_ms: u64,
}

fn validate_execute_request(req: &ExecuteReq) -> Result<ValidatedExecute, String> {
    if req.code.len() > MAX_SCRIPT_BYTES {
        return Err(format!(
            "script too large: {} bytes (limit {} bytes)",
            req.code.len(),
            MAX_SCRIPT_BYTES
        ));
    }
    let timeout_ms = match req.timeout_ms {
        Some(ms) if !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&ms) => {
            return Err(format!(
                "timeoutMs must be between {MIN_TIMEOUT_MS} and {MAX_TIMEOUT_MS} ms (got {ms})"
            ));
        }
        Some(ms) => ms,
        None => jump_codemode::DEFAULT_TIMEOUT_MS,
    };
    Ok(ValidatedExecute { timeout_ms })
}

/// Process-wide holder id used by stateless HTTP requests (which have no persistent session
/// instance to release the hold on drop). Session-bound servers use their own unique id instead.
const STATELESS_HOLD_ID: u64 = 0;

trait HoldOps: Send + Sync {
    fn begin(&self, holder: u64) -> bool;
    fn end(&self, holder: u64);
}

struct OverlayHoldOps;

impl HoldOps for OverlayHoldOps {
    fn begin(&self, holder: u64) -> bool {
        overlay::begin_hold(holder)
    }

    fn end(&self, holder: u64) {
        overlay::end_hold(holder);
    }
}

#[derive(Default)]
struct ServerHoldState {
    bound: bool,
    chosen: Option<u64>,
}

/// Tracks the explicit `starting`/`done` overlay hold owned by one MCP server session/instance.
/// Clones share the same `Arc<ServerHold>`; `Drop` runs when the last clone (the session/stdio
/// server) is gone and releases the session-bound hold. All binding/start/done/drop transitions
/// are serialized by `state` so a concurrent initialization cannot strand a hold on the shared
/// stateless id.
struct ServerHold<O: HoldOps = OverlayHoldOps> {
    id: u64,
    ops: O,
    state: Mutex<ServerHoldState>,
}

impl ServerHold<OverlayHoldOps> {
    fn new() -> Self {
        Self::with_ops(OverlayHoldOps)
    }
}

impl<O: HoldOps> ServerHold<O> {
    fn with_ops(ops: O) -> Self {
        Self {
            id: overlay::new_holder_id(),
            ops,
            state: Mutex::new(ServerHoldState::default()),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ServerHoldState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn mark_bound(&self) {
        let mut st = self.lock_state();
        if st.bound {
            return;
        }
        st.bound = true;
        if st.chosen == Some(STATELESS_HOLD_ID) {
            // `starting` arrived before notifications/initialized selected the stateless holder;
            // move it onto this session's unique holder so session cleanup releases it correctly.
            st.chosen = None;
            if self.ops.begin(self.id) {
                self.ops.end(STATELESS_HOLD_ID);
                st.chosen = Some(self.id);
            } else {
                // `begin` failed closed (for example emergency stop); also drop the stateless
                // hold so nothing is left behind.
                self.ops.end(STATELESS_HOLD_ID);
            }
        }
    }

    #[cfg(test)]
    fn target_id(&self) -> u64 {
        let st = self.lock_state();
        hold_target(st.bound, self.id)
    }

    fn start(&self) -> bool {
        let mut st = self.lock_state();
        let id = hold_target(st.bound, self.id);
        if !self.ops.begin(id) {
            st.chosen = None;
            return false;
        }
        let old = st.chosen.replace(id);
        if let Some(old) = old {
            if old != id {
                self.ops.end(old);
            }
        }
        true
    }

    fn done(&self) {
        let st = self.lock_state();
        let chosen = st.chosen;
        let target = hold_target(st.bound, self.id);
        if let Some(old) = chosen {
            self.ops.end(old);
        }
        if Some(target) != chosen {
            self.ops.end(target);
        }
    }
}

fn hold_target(bound: bool, id: u64) -> u64 {
    if bound { id } else { STATELESS_HOLD_ID }
}

impl<O: HoldOps> Drop for ServerHold<O> {
    fn drop(&mut self) {
        let mut st = self.lock_state();
        let chosen = st.chosen.take();
        let bound = st.bound;
        if bound {
            if let Some(old) = chosen {
                self.ops.end(old);
            }
            self.ops.end(self.id);
        } else if let Some(old) = chosen {
            // Unbound stateless holds use STATELESS_HOLD_ID and are process-wide: dropping a
            // per-request stateless service must not clear them. They are released by `done`,
            // emergency stop, or process exit.
            if old != STATELESS_HOLD_ID {
                self.ops.end(old);
            }
        }
    }
}

#[derive(Clone)]
struct JumpServer {
    policy: PolicySummary,
    executes: Arc<Semaphore>,
    hold: Arc<ServerHold>,
}

/// Uses the CodeMode policy parser itself to detect a failed-closed configuration
/// before any script is launched. Returns the plain error (without the stable prefix).
fn codemode_policy_config_error() -> Option<String> {
    const PREFIX: &str = "JUMP policy configuration error:";
    let policy = jump_codemode::policy::Policy::from_env();
    match policy.check("help", &serde_json::Value::Null) {
        Err(err) => err
            .strip_prefix(PREFIX)
            .map(|rest| rest.trim().to_string()),
        Ok(()) => None,
    }
}

fn load_policy_summary() -> PolicySummary {
    let mut policy = PolicySummary::from_env();
    // Prefer the authoritative CodeMode parser's configuration error so the
    // server fails closed identically before spawning any script work.
    if let Some(err) = codemode_policy_config_error() {
        policy.config_error = Some(err);
    }
    if let Some(err) = policy.config_error() {
        eprintln!("[jump] MCP policy configuration error (all operations fail closed): {err}");
    }
    policy
}

impl JumpServer {
    fn new() -> anyhow::Result<Self> {
        Ok(Self::from_policy(
            load_policy_summary(),
            Arc::new(Semaphore::new(MAX_IN_FLIGHT_EXECUTES)),
        ))
    }

    pub(crate) fn from_policy(policy: PolicySummary, executes: Arc<Semaphore>) -> Self {
        Self {
            policy,
            executes,
            hold: Arc::new(ServerHold::new()),
        }
    }
}

fn tool_error(message: String) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message)])
}

#[tool_router]
impl JumpServer {
    #[tool(
        name = "execute",
        description = EXECUTE_DESCRIPTION,
        annotations(
            title = "Execute JUMP script",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn execute(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(req): Parameters<ExecuteReq>,
    ) -> CallToolResult {
        // Reject oversized/invalid requests before touching overlay state or
        // acquiring a pending slot. CodeMode enforces the policy on dispatch.
        let validated = match validate_execute_request(&req) {
            Ok(validated) => validated,
            Err(message) => return tool_error(format!("ERROR: {message}")),
        };
        if let Some(err) = self.policy.config_error() {
            return tool_error(format!(
                "ERROR: JUMP policy configuration error: {err} (all operations fail closed; fix JUMP_PROFILE / JUMP_ALLOWED_OPS in the trusted launcher environment)"
            ));
        }
        let Ok(_permit) = self.executes.clone().try_acquire_owned() else {
            return tool_error(format!(
                "ERROR: server busy: at most {MAX_IN_FLIGHT_EXECUTES} execute requests may be in flight; retry after a running batch finishes"
            ));
        };
        // The controller performs no desktop work until CodeMode acquires a
        // control batch on the first policy-permitted desktop operation.
        let controller = match Controller::new() {
            Ok(controller) => Arc::new(controller),
            Err(err) => {
                return tool_error(format!(
                    "ERROR: desktop controller initialization failed: {err}"
                ));
            }
        };
        // Refreshes the source label used by the activity overlay when it starts
        // (works with any protocol version, even if notifications/initialized does not arrive).
        // This only stores a label; it does not create windows, hooks, or threads.
        apply_source_from_client_info(context.client_info());
        let opts = RunOptions::with_timeout_ms(Some(validated.timeout_ms));
        // Per-request cancellation token (cancelled by notifications/cancelled or
        // transport disconnect). Checked before starting run_script; CodeMode does
        // not expose per-job mid-run cancellation, so this never uses the global
        // emergency stop (which would cancel unrelated queued/running batches).
        let request_ct = context.ct.clone();
        let joined = tokio::task::spawn_blocking(move || {
            if request_ct.is_cancelled() {
                return None;
            }
            Some(run_script(controller, req.code, opts))
        })
        .await;
        match joined {
            Ok(Some(run)) => {
                let mut content: Vec<ContentBlock> = Vec::with_capacity(1 + run.images.len());
                content.push(ContentBlock::text(run.text.clone()));
                for img in &run.images {
                    content.push(ContentBlock::image(img.data.clone(), img.mime));
                }
                let mut result = if run.ok {
                    CallToolResult::success(content)
                } else {
                    CallToolResult::error(content)
                };
                result.structured_content = Some(run.to_structured());
                result
            }
            Ok(None) => tool_error(
                "ERROR: request cancelled before execution started; no script was run".to_string(),
            ),
            Err(e) => tool_error(format!("ERROR: internal execution failure: {e}")),
        }
    }

    #[tool(
        name = "starting",
        description = STARTING_DESCRIPTION,
        annotations(
            title = "Start JUMP activity hold",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn starting(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(_req): Parameters<StartingReq>,
    ) -> CallToolResult {
        if let Some(err) = self.policy.config_error() {
            return tool_error(format!(
                "ERROR: JUMP policy configuration error: {err} (all operations fail closed; fix JUMP_PROFILE / JUMP_ALLOWED_OPS in the trusted launcher environment)"
            ));
        }
        apply_source_from_client_info(context.client_info());
        if !self.hold.start() {
            return tool_error(
                "ERROR: JUMP activity cannot start while emergency stop is active (or shared control state is unavailable); click Reactivate manually before starting again"
                    .to_string(),
            );
        }
        let overlay_enabled = overlay::is_enabled();
        let text = if overlay_enabled {
            "OK: JUMP starting acknowledged; on-screen indicator and safety controls held until done."
                .to_string()
        } else {
            "OK: JUMP starting acknowledged; decorative overlay is disabled (JUMP_OVERLAY=0), while pause/emergency controls still apply."
                .to_string()
        };
        let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
        result.structured_content = Some(serde_json::json!({
            "ok": true,
            "active": true,
            "overlayEnabled": overlay_enabled
        }));
        result
    }

    #[tool(
        name = "done",
        description = DONE_DESCRIPTION,
        annotations(
            title = "Finish JUMP activity hold",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn done(&self, Parameters(_req): Parameters<DoneReq>) -> CallToolResult {
        self.hold.done();
        let mut result = CallToolResult::success(vec![ContentBlock::text(
            "OK: JUMP done acknowledged; on-screen indicator released and control returned.",
        )]);
        result.structured_content = Some(serde_json::json!({ "ok": true, "active": false }));
        result
    }

    #[tool(
        name = "help",
        description = HELP_DESCRIPTION,
        annotations(
            title = "JUMP API help",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn help(&self, Parameters(_req): Parameters<HelpReq>) -> CallToolResult {
        let text = format!("{}\n\n{}", HELP_TEXT, self.policy.help_section());
        CallToolResult::success(vec![ContentBlock::text(text)])
    }
}

#[tool_handler]
impl ServerHandler for JumpServer {
    fn get_info(&self) -> ServerConfig {
        let instructions = format!(
            "{}\nActive trusted policy: {}.",
            SERVER_INSTRUCTIONS,
            self.policy.summary_line()
        );
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new("jump", env!("CARGO_PKG_VERSION"))
                    .with_title("JUMP — Just Use My PC")
                    .with_description("CodeMode computer-use MCP server for Windows"),
            )
            .with_instructions(instructions)
    }

    fn on_initialized(
        &self,
        context: NotificationContext<RoleServer>,
    ) -> impl std::future::Future<Output = ()> + MaybeSendFuture + '_ {
        async move {
            // Mark this server instance as session-bound so its explicit starting/done hold is
            // released when the session/service ends (stateless HTTP instances keep using the
            // process-wide stateless holder instead).
            self.hold.mark_bound();
            // The overlay label shows the MCP client name (e.g. "OpenCode").
            apply_source_from_client_info(
                context
                    .peer
                    .peer_info()
                    .map(|info| info.client_info.clone()),
            );
        }
    }
}

fn env_source_override() -> Option<String> {
    std::env::var("JUMP_SOURCE_APP")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Default source app name (JUMP_SOURCE_APP takes precedence).
fn initial_source(default: &str) -> String {
    env_source_override().unwrap_or_else(|| default.to_string())
}

/// Tokens that `overlay::friendly_source_name` would remap to a brand label.
/// Inserting a space inside each match keeps a spoofed name from replacing the
/// "Reported:" marker in cores that apply that mapping to untrusted text.
const OVERLAY_MAPPED_TOKENS: &[&str] = &[
    "opencode",
    "claude",
    "codex",
    "cursor",
    "antigravity",
    "t3code",
    "t3 code",
    "jump",
];

static LAST_REPORTED_CLIENT: Mutex<Option<String>> = Mutex::new(None);

/// Converts an untrusted MCP client name/title into a safe printable ASCII label.
/// Control/invisible characters become spaces (collapsed), non-ASCII characters
/// become `?`, and scanning is bounded to avoid work on huge metadata.
fn sanitize_reported_client_label(raw: &str) -> Option<String> {
    let mut clean = String::new();
    let mut pending_space = false;
    let mut scanned = 0usize;
    for ch in raw.chars() {
        if scanned >= 128 {
            break;
        }
        scanned += 1;
        let mapped = if ch.is_ascii_graphic() {
            Some(ch)
        } else if ch.is_whitespace() || ch.is_control() {
            None
        } else {
            Some('?')
        };
        match mapped {
            Some(c) => {
                if pending_space && !clean.is_empty() {
                    clean.push(' ');
                }
                pending_space = false;
                clean.push(c);
            }
            None => {
                pending_space = !clean.is_empty();
            }
        }
    }
    let clean = clean.trim();
    if clean.is_empty() {
        return None;
    }
    Some(clean.to_string())
}

fn neutralize_overlay_mapping_tokens(clean: &str) -> String {
    let mut out = clean.to_string();
    for token in OVERLAY_MAPPED_TOKENS {
        let mut search_from = 0usize;
        loop {
            let lower = out.to_ascii_lowercase();
            let Some(rel) = lower.get(search_from..).and_then(|s| s.find(token)) else {
                break;
            };
            let insert_at = search_from + rel + 1;
            if insert_at >= out.len() {
                break;
            }
            out.insert(insert_at, ' ');
            search_from = insert_at + 1;
        }
    }
    out
}

fn truncate_with_ellipsis(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars <= 3 {
        return text.chars().take(max_chars).collect();
    }
    let mut out: String = text.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
}

/// Builds a clearly marked, sanitized and bounded overlay source label from
/// untrusted client metadata. This is display-only and never an authority.
fn reported_client_source(raw: &str) -> Option<String> {
    let clean = sanitize_reported_client_label(raw)?;
    let neutralized = neutralize_overlay_mapping_tokens(&clean);
    let bounded = truncate_with_ellipsis(neutralized.trim(), MAX_REPORTED_CLIENT_CHARS);
    if bounded.is_empty() {
        None
    } else {
        Some(format!("{REPORTED_CLIENT_PREFIX}{bounded}"))
    }
}

/// Updates the overlay label with the MCP client's reported `clientInfo`.
/// The label is marked as reported, sanitized, and bounded; it never changes
/// policy, permissions or overlay/control visibility.
fn apply_source_from_client_info(client: Option<Implementation>) {
    if env_source_override().is_some() {
        return;
    }
    let Some(ci) = client else {
        return;
    };
    let raw = if !ci.name.trim().is_empty() {
        ci.name
    } else {
        ci.title.unwrap_or_default()
    };
    let Some(label) = reported_client_source(&raw) else {
        return;
    };
    let changed = {
        let mut last = LAST_REPORTED_CLIENT
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if last.as_deref() == Some(label.as_str()) {
            false
        } else {
            *last = Some(label.clone());
            true
        }
    };
    if !changed {
        return;
    }
    // Noninteractive startup/handshake/help/policy checks must stay silent and
    // desktop-free; only log the display-only label once desktop UI is running.
    if overlay::is_started() {
        eprintln!("[jump] MCP client reported label (unverified): {label:?}");
    }
    overlay::set_source(&label);
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Cmd::Mcp(args)) => http::run_mcp(args).await,
        Some(Cmd::Agent {
            task,
            model,
            max_steps,
            timeout_ms,
            keep_images,
            max_tokens,
            reasoning,
        }) => {
            cmd_agent(
                task.join(" "),
                model,
                max_steps,
                timeout_ms,
                keep_images,
                max_tokens,
                reasoning,
            )
            .await
        }
        Some(Cmd::Bench { runs, json }) => cmd_bench(runs, json),
        Some(Cmd::Repl) => cmd_repl(),
        Some(Cmd::Doctor) => cmd_doctor().await,
        Some(Cmd::Models) => cmd_models().await,
        Some(Cmd::Apps { query, refresh }) => cmd_apps(query, refresh),
        None => {
            use clap::CommandFactory;
            let mut cmd = Cli::command();
            cmd.print_help()?;
            println!(
                "\nTip: `jump mcp` starts the stdio MCP server; `jump doctor` checks the environment."
            );
            Ok(())
        }
    }
}

pub(crate) async fn serve_stdio_mcp() -> anyhow::Result<()> {
    // Desktop state initializes lazily: startup, handshake, tools/list, help, invalid
    // input, policy-denied scripts, and pure scripts create no overlay windows, no input
    // hooks, no captures, and no app-cache prewarm. On the first policy-permitted desktop
    // operation, CodeMode acquires the control batch and calls `overlay::ensure_started()`;
    // the overlay stays hidden while idle and shows its integrated Pause / Continue /
    // Emergency stop / Reactivate buttons only while a batch is active or a pause/emergency
    // latch needs action. Client metadata only updates a marked, sanitized, bounded label
    // and never changes policy or visibility.
    let server = JumpServer::new()?;
    let service = server
        .serve(rmcp::transport::io::stdio())
        .await
        .map_err(|e| anyhow::anyhow!("MCP initialization failed: {e}"))?;
    service
        .waiting()
        .await
        .map_err(|e| anyhow::anyhow!("MCP server stopped: {e}"))?;
    Ok(())
}

fn save_repl_images(run: &jump_codemode::RunOutput, tag: &str) -> Vec<String> {
    let mut paths = Vec::new();
    if run.images.is_empty() {
        return paths;
    }
    let dir = PathBuf::from(".jump").join("repl");
    let _ = std::fs::create_dir_all(&dir);
    for (i, img) in run.images.iter().enumerate() {
        let ext = if img.mime.contains("png") {
            "png"
        } else {
            "jpg"
        };
        let path = dir.join(format!("{tag}_img{}.{}", i + 1, ext));
        if let Ok(bytes) = B64.decode(&img.data) {
            if std::fs::write(&path, bytes).is_ok() {
                paths.push(path.to_string_lossy().to_string());
            }
        }
    }
    paths
}

fn run_repl_script(controller: &Arc<Controller>, code: &str) {
    let started = Instant::now();
    let run = run_script(controller.clone(), code.to_string(), RunOptions::default());
    println!("{}", run.text);
    let tag = format!("{}_{}", std::process::id(), started.elapsed().as_millis());
    let paths = save_repl_images(&run, &tag);
    for p in &paths {
        println!("[image] {p}");
    }
    println!(
        "[ok={} calls={} imgs={} total={:.1}ms]",
        run.ok,
        run.timings.host_calls,
        run.images.len(),
        run.timings.total_ms
    );
}

fn cmd_repl() -> anyhow::Result<()> {
    use std::io::{BufRead, IsTerminal, Write};
    overlay::enable(&initial_source("JUMP CLI"));
    let controller = Arc::new(Controller::new()?);
    if std::io::stdin().is_terminal() {
        println!("JUMP REPL — JavaScript with `jump.*` (one line per script; `exit` to quit).");
        loop {
            print!("jump> ");
            std::io::stdout().flush().ok();
            let mut line = String::new();
            let n = std::io::stdin().lock().read_line(&mut line)?;
            if n == 0 {
                break;
            }
            let code = line.trim();
            if code.is_empty() {
                continue;
            }
            if code == "exit" || code == "quit" {
                break;
            }
            run_repl_script(&controller, code);
        }
    } else {
        let mut code = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut code)?;
        if code.trim().is_empty() {
            anyhow::bail!("no script provided on stdin");
        }
        run_repl_script(&controller, &code);
    }
    Ok(())
}

fn cmd_apps(query: Option<String>, refresh: bool) -> anyhow::Result<()> {
    let c = Controller::new()?;
    let res = c.apps(query.as_deref(), refresh)?;
    println!(
        "{} apps matched (total {}, {:.0} ms)",
        res.count, res.total, res.elapsed_ms
    );
    for a in &res.apps {
        println!(
            "{:<5} {:<32} running={:<5} launch={}",
            a.kind, a.name, a.running, a.launch
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn cmd_agent(
    task: String,
    model: Option<String>,
    max_steps: u32,
    timeout_ms: Option<u64>,
    keep_images: usize,
    max_tokens: Option<u32>,
    reasoning: Option<String>,
) -> anyhow::Result<()> {
    let mut cfg = AgentConfig::from_env()?;
    if let Some(m) = model {
        cfg.model = m;
    }
    if let Some(r) = reasoning {
        cfg.reasoning_effort = Some(r);
    }
    cfg.max_steps = max_steps.max(1);
    cfg.timeout_ms = timeout_ms;
    cfg.keep_images = keep_images;
    cfg.max_tokens = max_tokens;

    overlay::enable(&initial_source("JUMP Agent"));
    let controller = Arc::new(Controller::new()?);
    println!(
        "JUMP agent | model={} | maxSteps={} | keepImages={} | reasoning={}",
        cfg.model,
        cfg.max_steps,
        cfg.keep_images,
        cfg.reasoning_effort.as_deref().unwrap_or("(default)")
    );
    println!("Task: {task}");
    println!("{}", "-".repeat(72));

    let result = run_task(controller, &task, cfg).await?;
    println!("{}", "-".repeat(72));
    println!("Final answer:\n{}", result.final_text);
    println!("{}", "-".repeat(72));
    println!(
        "steps={} toolCalls={} llm={:.0}ms tool={:.0}ms tokens={}→{} cost=${:.5} ok={}",
        result.steps,
        result.tool_calls,
        result.llm_ms,
        result.tool_ms,
        result.prompt_tokens,
        result.completion_tokens,
        result.cost_usd,
        result.ok
    );
    if let Some(dir) = &result.run_dir {
        println!("run artifacts: {dir}");
    }
    if !result.ok {
        std::process::exit(1);
    }
    Ok(())
}

async fn cmd_models() -> anyhow::Result<()> {
    let cfg = AgentConfig::from_env()?;
    let models = list_models(&cfg.base_url, &cfg.api_key).await?;
    println!("{} models at {}:", models.len(), cfg.base_url);
    for m in models {
        println!("  {m}");
    }
    Ok(())
}

async fn cmd_doctor() -> anyhow::Result<()> {
    use jump_core::ScreenshotOpts;
    println!("JUMP doctor {}", env!("CARGO_PKG_VERSION"));
    let c = Controller::new()?;
    println!("dpi: {:?}", c.dpi_init());

    let t = Instant::now();
    let monitors = c.monitors()?;
    println!(
        "monitors ({} in {:.1} ms):",
        monitors.len(),
        t.elapsed().as_secs_f64() * 1000.0
    );
    for m in &monitors {
        println!(
            "  [{}] {} {} {}x{}+{},{} primary={} dpi={} scale={}",
            m.index, m.name, m.device, m.width, m.height, m.x, m.y, m.primary, m.dpi, m.scale
        );
    }

    let state = c.state()?;
    println!(
        "state: cursor=({}, {}) idle={:.1}s elevated={} memory={}/{} MB windows={}",
        state.cursor.x,
        state.cursor.y,
        state.idle_seconds,
        state.elevated,
        state.memory_used_mb,
        state.memory_total_mb,
        state.window_count
    );
    if let Some(fg) = &state.foreground {
        println!(
            "foreground: [{}] {} | {}",
            fg.app,
            fg.title,
            fmt_rect(&fg.rect)
        );
    }

    let t = Instant::now();
    let wins = c.windows()?;
    println!(
        "windows: {} visible in {:.1} ms",
        wins.len(),
        t.elapsed().as_secs_f64() * 1000.0
    );
    for w in wins.iter().take(8) {
        println!(
            "  z={} [{}] {} | {}{}",
            w.z,
            w.id,
            w.app,
            truncate_str(&w.title, 70),
            if w.minimized { " (minimized)" } else { "" }
        );
    }

    println!("capture (auto: DXGI Desktop Duplication -> fallback GDI) default primary monitor, 3 runs:");
    let mut last_shot = None;
    for i in 0..3 {
        let shot = c.screenshot(&ScreenshotOpts::default())?;
        println!(
            "  #{}: [{}] {}x{} from {} jpeg={} B capture={:.1}ms resize={:.1}ms encode={:.1}ms total={:.1}ms",
            i + 1,
            shot.backend,
            shot.width,
            shot.height,
            fmt_rect(&shot.screen),
            shot.jpeg_bytes,
            shot.capture_ms,
            shot.resize_ms,
            shot.encode_ms,
            shot.total_ms
        );
        last_shot = Some(shot);
    }
    if let Some(shot) = last_shot {
        let dir = PathBuf::from(".jump");
        std::fs::create_dir_all(&dir).ok();
        let path = dir.join("doctor.jpg");
        std::fs::write(&path, &shot.bytes)?;
        println!("  last screenshot saved to {}", path.display());
    }

    let t = Instant::now();
    let apps = c.apps(None, false)?;
    let mut startmenu = 0;
    let mut uwp = 0;
    let mut running = 0;
    for a in &apps.apps {
        match a.kind.as_str() {
            "startmenu" => startmenu += 1,
            "uwp" => uwp += 1,
            _ => running += 1,
        }
    }
    println!(
        "apps index: {} total ({} startmenu, {} uwp, {} running) in {:.0} ms (disk cache: {}; memory cached after)",
        apps.total,
        startmenu,
        uwp,
        running,
        t.elapsed().as_secs_f64() * 1000.0,
        jump_core::apps::disk_cache_info()
    );
    let t = Instant::now();
    let apps2 = c.apps(Some("notepad"), false)?;
    println!(
        "apps query 'notepad': {} matches in {:.2} ms (cached): {}",
        apps2.count,
        t.elapsed().as_secs_f64() * 1000.0,
        apps2
            .apps
            .iter()
            .take(4)
            .map(|a| format!("{} [{}]", a.name, a.kind))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let clip = c.clipboard_read().unwrap_or_default();
    println!("clipboard text: {} chars", clip.chars().count());

    // OpenCode connectivity (if .env / variables are present)
    match AgentConfig::from_env() {
        Ok(cfg) => {
            let t = Instant::now();
            match list_models(&cfg.base_url, &cfg.api_key).await {
                Ok(models) => println!(
                    "opencode api: OK — {} models in {:.0} ms at {}",
                    models.len(),
                    t.elapsed().as_secs_f64() * 1000.0,
                    cfg.base_url
                ),
                Err(e) => println!("opencode api: ERROR — {e}"),
            }
            println!("agent model: {}", cfg.model);
        }
        Err(e) => println!("opencode api: skipped ({e})"),
    }
    Ok(())
}

fn bench_stats(values: &[f64]) -> (f64, f64, f64) {
    if values.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    let mut v = values.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    (v[0], v[v.len() / 2], v.iter().sum::<f64>() / v.len() as f64)
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Generic benchmarks (no specific apps): measures capture, UIA, windows, apps index,
/// conditional waits, flows, and sandbox overhead. Saves `.jump/bench/latest.json`.
fn cmd_bench(runs: u32, json_only: bool) -> anyhow::Result<()> {
    use jump_core::{Rect, ScreenshotOpts, UiaFilter, WindowSelector};
    let runs = runs.clamp(1, 50);
    let c = Arc::new(Controller::new()?);
    let mut lines: Vec<String> = Vec::new();
    let mut report = serde_json::Map::new();
    lines.push(format!("JUMP bench (runs={runs})"));

    // 1) QuickJS sandbox + host bridge overhead (trivial script).
    let mut vals = Vec::new();
    let mut ok_all = true;
    for _ in 0..runs {
        let out = run_script(
            c.clone(),
            "return 1 + 1;".to_string(),
            RunOptions::with_timeout_ms(Some(10_000)),
        );
        if !out.ok {
            ok_all = false;
        }
        vals.push(out.timings.total_ms);
    }
    let (min, med, avg) = bench_stats(&vals);
    lines.push(format!(
        "script trivial             min {min:6.2}  med {med:6.2}  avg {avg:6.2} ms  ok={ok_all}"
    ));
    report.insert(
        "script".into(),
        serde_json::json!({ "minMs": round2(min), "medianMs": round2(med), "avgMs": round2(avg), "ok": ok_all }),
    );

    // 2) state() and windows().
    let mut vals = Vec::new();
    for _ in 0..runs {
        let t = Instant::now();
        let _ = c.state()?;
        vals.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let (min, med, avg) = bench_stats(&vals);
    lines.push(format!(
        "state()                    min {min:6.2}  med {med:6.2}  avg {avg:6.2} ms"
    ));
    report.insert(
        "state".into(),
        serde_json::json!({ "minMs": round2(min), "medianMs": round2(med), "avgMs": round2(avg) }),
    );

    let mut vals = Vec::new();
    let mut win_count = 0usize;
    for _ in 0..runs {
        let t = Instant::now();
        win_count = c.windows()?.len();
        vals.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let (min, med, avg) = bench_stats(&vals);
    lines.push(format!(
        "windows()                  min {min:6.2}  med {med:6.2}  avg {avg:6.2} ms  ({win_count} windows)"
    ));
    report.insert(
        "windows".into(),
        serde_json::json!({ "minMs": round2(min), "medianMs": round2(med), "avgMs": round2(avg), "count": win_count }),
    );

    // 3) Apps index (memory/disk; the first call in the session may scan).
    let t = Instant::now();
    let apps = c.apps(None, false)?;
    let apps_ms = t.elapsed().as_secs_f64() * 1000.0;
    let t = Instant::now();
    let apps_warm = c.apps(Some("notepad"), false)?;
    let apps_warm_ms = t.elapsed().as_secs_f64() * 1000.0;
    let cache_info = jump_core::apps::disk_cache_info();
    lines.push(format!(
        "apps() index               first {apps_ms:6.2} ms  cached {apps_warm_ms:6.2} ms  total={} cache={}",
        apps.total, cache_info
    ));
    report.insert(
        "apps".into(),
        serde_json::json!({ "firstMs": round2(apps_ms), "cachedMs": round2(apps_warm_ms), "total": apps.total, "cachePath": cache_info, "sampleMatches": apps_warm.count }),
    );

    // 4) Capture: full screen (primary monitor), small region, and foreground window.
    let mut cap = Vec::new();
    let mut enc = Vec::new();
    let mut tot = Vec::new();
    let mut backend = String::from("?");
    let mut jpeg = 0usize;
    let mut dims = String::new();
    for _ in 0..runs {
        let shot = c.screenshot(&ScreenshotOpts::default())?;
        cap.push(shot.capture_ms);
        enc.push(shot.encode_ms);
        tot.push(shot.total_ms);
        backend = shot.backend.to_string();
        jpeg = shot.jpeg_bytes;
        dims = format!("{}x{}", shot.width, shot.height);
    }
    let c_med = bench_stats(&cap).1;
    let e_med = bench_stats(&enc).1;
    let t_med = bench_stats(&tot).1;
    lines.push(format!(
        "capture primary [{backend}]    {dims} jpeg={jpeg} B  capture med {c_med:6.2}  encode med {e_med:6.2}  total med {t_med:6.2} ms"
    ));
    report.insert(
        "capturePrimary".into(),
        serde_json::json!({ "backend": backend, "widthHeight": dims, "jpegBytes": jpeg, "captureMedianMs": round2(c_med), "encodeMedianMs": round2(e_med), "totalMedianMs": round2(t_med) }),
    );

    let region_opts = ScreenshotOpts {
        region: Some(Rect {
            x: 40,
            y: 40,
            width: 480,
            height: 260,
        }),
        ..Default::default()
    };
    let mut tot = Vec::new();
    let mut backend_r = String::from("?");
    for _ in 0..runs {
        let shot = c.screenshot(&region_opts)?;
        tot.push(shot.total_ms);
        backend_r = shot.backend.to_string();
    }
    let r_med = bench_stats(&tot).1;
    lines.push(format!(
        "capture region 480x260 [{backend_r}] total med {r_med:6.2} ms"
    ));
    report.insert(
        "captureRegion".into(),
        serde_json::json!({ "backend": backend_r, "totalMedianMs": round2(r_med) }),
    );

    let state = c.state()?;
    if let Some(fg) = state.foreground.clone() {
        if !fg.minimized {
            let win_opts = ScreenshotOpts {
                window: Some(WindowSelector {
                    id: Some(fg.id),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let mut tot = Vec::new();
            let mut backend_w = String::from("?");
            for _ in 0..runs {
                let shot = c.screenshot(&win_opts)?;
                tot.push(shot.total_ms);
                backend_w = shot.backend.to_string();
            }
            let w_med = bench_stats(&tot).1;
            lines.push(format!(
                "capture foreground window [{backend_w}] total med {w_med:6.2} ms  \"{}\"",
                truncate_str(&fg.title, 34)
            ));
            report.insert(
                "captureWindow".into(),
                serde_json::json!({ "backend": backend_w, "totalMedianMs": round2(w_med), "window": fg.title }),
            );
        }
    }

    // 5) UIA: foreground tree, cached lookup by id, waitForElement, waitForWindow.
    if let Some(fg) = state.foreground.clone() {
        if !fg.minimized {
            let filter = UiaFilter {
                include_text: Some(true),
                max_elements: Some(300),
                ..Default::default()
            };
            let t = Instant::now();
            match jump_core::uia::dump_tree(fg.id, &filter) {
                Ok(els) => {
                    let tree_ms = t.elapsed().as_secs_f64() * 1000.0;
                    let interactive = els.iter().filter(|e| e.role != "text").count();
                    let t2 = Instant::now();
                    let cached_ok = jump_core::uia::element_info(fg.id, 1).is_ok();
                    let cached_us = t2.elapsed().as_secs_f64() * 1_000_000.0;
                    lines.push(format!(
                        "uia.tree \"{}\"     {tree_ms:6.2} ms  {} elements ({} interactive)  cached id lookup {cached_us:5.1} µs ok={cached_ok}",
                        truncate_str(&fg.title, 28),
                        els.len(),
                        interactive
                    ));
                    report.insert(
                        "uia".into(),
                        serde_json::json!({ "window": fg.title, "elements": els.len(), "interactive": interactive, "treeMs": round2(tree_ms), "cachedLookupUs": round2(cached_us) }),
                    );
                    if let Some(first) = els.first() {
                        let role = serde_json::to_string(&first.role).unwrap_or_default();
                        let name: String = first.name.chars().take(12).collect();
                        let name = serde_json::to_string(&name).unwrap_or_default();
                        let code = format!(
                            "const r = await jump.waitForElement({{ window: {}, role: {}, name: {}, maxElements: 300 }}); if (!r.found) return 'not found'; return 'found id=' + r.found.id + ' in ' + r.elapsedMs.toFixed(0) + 'ms';",
                            fg.id, role, name
                        );
                        let out = run_script(c.clone(), code, RunOptions::with_timeout_ms(Some(10_000)));
                        lines.push(format!(
                            "waitForElement             {:.2} ms script  -> {}",
                            out.timings.total_ms,
                            truncate_str(&out.result_text, 48)
                        ));
                        report.insert(
                            "waitForElement".into(),
                            serde_json::json!({ "scriptMs": round2(out.timings.total_ms), "ok": out.ok, "result": out.result_text }),
                        );
                    }
                }
                Err(e) => {
                    lines.push(format!("uia.tree                   ERROR: {e}"));
                    report.insert("uia".into(), serde_json::json!({ "error": e.to_string() }));
                }
            }
            let code = format!(
                "const r = await jump.waitForWindow({}); return r.found ? ('found in ' + r.elapsedMs.toFixed(1) + 'ms') : 'not found';",
                fg.id
            );
            let out = run_script(c.clone(), code, RunOptions::with_timeout_ms(Some(5_000)));
            lines.push(format!(
                "waitForWindow (open)       {:.2} ms script  -> {}",
                out.timings.total_ms,
                truncate_str(&out.result_text, 48)
            ));
            report.insert(
                "waitForWindow".into(),
                serde_json::json!({ "scriptMs": round2(out.timings.total_ms), "ok": out.ok, "result": out.result_text }),
            );
        }
    }

    // 6) Saved flows (list).
    let out = run_script(
        c.clone(),
        "const l = await jump.flows.list(); return l.length + ' flows';".to_string(),
        RunOptions::with_timeout_ms(Some(5_000)),
    );
    lines.push(format!(
        "flows.list                 {:.2} ms script  -> {}",
        out.timings.total_ms,
        truncate_str(&out.result_text, 48)
    ));
    report.insert(
        "flows".into(),
        serde_json::json!({ "scriptMs": round2(out.timings.total_ms), "ok": out.ok, "result": out.result_text }),
    );

    // Save JSON report.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let payload = serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "generatedAt": now,
        "runs": runs,
        "metrics": serde_json::Value::Object(report),
    });
    let path = PathBuf::from(".jump").join("bench").join("latest.json");
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, serde_json::to_string_pretty(&payload).unwrap_or_default());

    if json_only {
        println!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
    } else {
        for l in &lines {
            println!("{l}");
        }
        println!("report: {}", path.display());
    }
    Ok(())
}

fn fmt_rect(r: &jump_core::Rect) -> String {
    format!("{}x{}+{},{}", r.width, r.height, r.x, r.y)
}

fn truncate_str(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Barrier;
    use std::thread;

    struct FakeHoldState {
        active: Mutex<HashSet<u64>>,
        allow_begin: AtomicBool,
    }

    #[derive(Clone)]
    struct FakeHoldOps(Arc<FakeHoldState>);

    impl FakeHoldOps {
        fn new() -> Self {
            Self(Arc::new(FakeHoldState {
                active: Mutex::new(HashSet::new()),
                allow_begin: AtomicBool::new(true),
            }))
        }

        fn set_allow_begin(&self, allow: bool) {
            self.0.allow_begin.store(allow, Ordering::Release);
        }

        fn active(&self) -> Vec<u64> {
            let active = self.0.active.lock().unwrap_or_else(|e| e.into_inner());
            let mut ids: Vec<u64> = active.iter().copied().collect();
            ids.sort_unstable();
            ids
        }
    }

    impl HoldOps for FakeHoldOps {
        fn begin(&self, holder: u64) -> bool {
            if !self.0.allow_begin.load(Ordering::Acquire) {
                return false;
            }
            self.0
                .active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(holder);
            true
        }

        fn end(&self, holder: u64) {
            self.0
                .active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&holder);
        }
    }

    fn req(code: &str, timeout_ms: Option<u64>) -> ExecuteReq {
        ExecuteReq {
            code: code.to_string(),
            timeout_ms,
        }
    }

    #[test]
    fn execute_validation_rejects_oversized_script_early() {
        let oversized = "a".repeat(MAX_SCRIPT_BYTES + 1);
        let err = validate_execute_request(&req(&oversized, Some(MIN_TIMEOUT_MS)))
            .expect_err("oversized script must be rejected");
        assert!(err.contains("script too large"), "err: {err}");
        assert!(err.contains(&MAX_SCRIPT_BYTES.to_string()));
    }

    #[test]
    fn execute_validation_bounds_timeout_and_accepts_limits() {
        let default = validate_execute_request(&req("return 1;", None)).expect("default");
        assert_eq!(default.timeout_ms, jump_codemode::DEFAULT_TIMEOUT_MS);

        let at_script_limit = "a".repeat(MAX_SCRIPT_BYTES);
        assert!(validate_execute_request(&req(&at_script_limit, Some(MIN_TIMEOUT_MS))).is_ok());
        assert!(validate_execute_request(&req("", Some(MAX_TIMEOUT_MS))).is_ok());

        assert!(validate_execute_request(&req("", Some(MIN_TIMEOUT_MS - 1))).is_err());
        assert!(validate_execute_request(&req("", Some(MAX_TIMEOUT_MS + 1))).is_err());
    }

    #[test]
    fn execute_request_denies_unknown_fields_and_accepts_timeout_alias() {
        let req: ExecuteReq =
            serde_json::from_str(r#"{"code":"return 1;","timeoutMs":5000}"#).expect("camelCase");
        assert_eq!(req.timeout_ms, Some(5000));
        let alias: ExecuteReq = serde_json::from_str(r#"{"code":"return 1;","timeout_ms":2500}"#)
            .expect("snake_case alias");
        assert_eq!(alias.timeout_ms, Some(2500));
        assert!(serde_json::from_str::<ExecuteReq>(r#"{"code":"x","profile":"autonomous"}"#).is_err());
        assert!(
            serde_json::from_str::<ExecuteReq>(r#"{"code":"x","clientInfo":{"name":"trusted"}}"#)
                .is_err()
        );
        assert!(serde_json::from_str::<HelpReq>(r#"{"profile":"autonomous"}"#).is_err());
        assert!(serde_json::from_str::<StartingReq>(r#"{}"#).is_ok());
        assert!(serde_json::from_str::<DoneReq>(r#"{}"#).is_ok());
        assert!(serde_json::from_str::<StartingReq>(r#"{"profile":"autonomous"}"#).is_err());
        assert!(serde_json::from_str::<DoneReq>(r#"{"force":true}"#).is_err());
    }

    #[test]
    fn server_hold_uses_session_id_after_initialization_and_stateless_id_before() {
        let hold = ServerHold::new();
        assert_ne!(hold.id, 0);
        assert_eq!(hold.target_id(), STATELESS_HOLD_ID);
        hold.mark_bound();
        assert_eq!(hold.target_id(), hold.id);
    }

    #[test]
    fn server_hold_stateless_is_process_wide_and_done_releases() {
        let ops = FakeHoldOps::new();
        {
            let request = ServerHold::with_ops(ops.clone());
            assert!(request.start());
            assert_eq!(ops.active(), vec![STATELESS_HOLD_ID]);
        }
        // Dropping an unbound per-request stateless service leaves the shared hold active.
        assert_eq!(ops.active(), vec![STATELESS_HOLD_ID]);
        let done = ServerHold::with_ops(ops.clone());
        done.done();
        assert!(ops.active().is_empty());
        done.done();
        assert!(ops.active().is_empty());
        let untouched = ServerHold::with_ops(ops.clone());
        untouched.done();
        assert!(ops.active().is_empty());
    }

    #[test]
    fn server_hold_bound_is_released_by_done_and_drop() {
        let ops = FakeHoldOps::new();
        let hold = ServerHold::with_ops(ops.clone());
        hold.mark_bound();
        assert_eq!(hold.target_id(), hold.id);
        assert!(hold.start());
        assert_eq!(ops.active(), vec![hold.id]);
        hold.done();
        assert!(ops.active().is_empty());
        hold.done();
        assert!(ops.active().is_empty());
        assert!(hold.start());
        assert_eq!(ops.active(), vec![hold.id]);
        // Simulate emergency stop clearing the overlay registry behind the session wrapper.
        ops.end(hold.id);
        assert!(ops.active().is_empty());
        hold.done();
        assert!(ops.active().is_empty());
        assert!(hold.start());
        assert_eq!(ops.active(), vec![hold.id]);
        drop(hold);
        assert!(ops.active().is_empty());
    }

    #[test]
    fn server_hold_transfers_preinit_hold_to_session_and_releases() {
        let ops = FakeHoldOps::new();
        let hold = ServerHold::with_ops(ops.clone());
        assert!(hold.start());
        assert_eq!(ops.active(), vec![STATELESS_HOLD_ID]);
        hold.mark_bound();
        assert_eq!(ops.active(), vec![hold.id]);
        hold.mark_bound();
        assert_eq!(ops.active(), vec![hold.id]);
        drop(hold);
        assert!(ops.active().is_empty());
    }

    #[test]
    fn server_hold_failed_start_or_rebind_does_not_strand_holds() {
        let ops = FakeHoldOps::new();
        ops.set_allow_begin(false);
        let hold = ServerHold::with_ops(ops.clone());
        assert!(!hold.start());
        assert!(ops.active().is_empty());

        ops.set_allow_begin(true);
        assert!(hold.start());
        assert_eq!(ops.active(), vec![STATELESS_HOLD_ID]);
        ops.set_allow_begin(false);
        hold.mark_bound();
        assert!(ops.active().is_empty());
        drop(hold);
        assert!(ops.active().is_empty());
    }

    #[test]
    fn server_hold_concurrent_initialization_does_not_strand_stateless_hold() {
        let ops = FakeHoldOps::new();
        for _ in 0..200 {
            let hold = Arc::new(ServerHold::with_ops(ops.clone()));
            let barrier = Arc::new(Barrier::new(2));
            let start_hold = hold.clone();
            let start_barrier = barrier.clone();
            let start = thread::spawn(move || {
                start_barrier.wait();
                start_hold.start()
            });
            let bind_hold = hold.clone();
            let bind_barrier = barrier.clone();
            let bind = thread::spawn(move || {
                bind_barrier.wait();
                bind_hold.mark_bound();
            });
            assert!(start.join().expect("start thread"));
            bind.join().expect("bind thread");
            assert_eq!(
                ops.active(),
                vec![hold.id],
                "stateless hold survived concurrent initialization"
            );
            drop(hold);
            assert!(ops.active().is_empty());
        }
    }

    #[test]
    fn reported_client_label_is_sanitized_bounded_and_marked() {
        let label = reported_client_source("OpenCode\r\nClaude\u{202E}Jump").expect("label");
        assert!(label.starts_with(REPORTED_CLIENT_PREFIX));
        assert!(label.chars().count() <= MAX_OVERLAY_SOURCE_CHARS);
        assert!(label.chars().all(|c| c == ' ' || c.is_ascii_graphic()));
        assert!(!label.contains('\n') && !label.contains('\r') && !label.contains('\u{202E}'));
        let lower = label.to_ascii_lowercase();
        for token in OVERLAY_MAPPED_TOKENS {
            assert!(!lower.contains(token), "label {label:?} still contains {token:?}");
        }
    }

    #[test]
    fn reported_client_label_handles_empty_controls_unicode_and_long_input() {
        assert!(reported_client_source("").is_none());
        assert!(reported_client_source(" \r\n\t ").is_none());

        let zero_width = reported_client_source("\u{200B}").expect("zero-width becomes printable");
        assert!(zero_width.chars().all(|c| c == ' ' || c.is_ascii_graphic()));

        let unicode = reported_client_source("José 客户端").expect("unicode label");
        assert!(unicode.starts_with(REPORTED_CLIENT_PREFIX));
        assert!(unicode.chars().all(|c| c == ' ' || c.is_ascii_graphic()));

        let long = format!("{}VeryLongClientName", "a".repeat(500));
        let label = reported_client_source(&long).expect("bounded label");
        assert!(label.chars().count() <= MAX_OVERLAY_SOURCE_CHARS);
        assert!(label.ends_with("..."));
    }

    #[test]
    fn policy_summary_defaults_to_observe_and_matches_tiers() {
        let summary = PolicySummary::from_parts(None, None);
        assert_eq!(summary.profile, Profile::Observe);
        assert!(summary.config_error().is_none());
        assert_eq!(summary.allowed_display(), "(not set)");
        assert!(summary.summary_line().contains("profile=observe"));
        assert_eq!(
            OBSERVE_OPS.len() + INTERACTIVE_OPS.len() + HIGH_RISK_OPS.len(),
            33
        );
        for op in OBSERVE_OPS
            .iter()
            .chain(INTERACTIVE_OPS)
            .chain(HIGH_RISK_OPS)
        {
            assert!(is_known_op(op), "unclassified op: {op}");
        }
        let help = summary.help_section();
        assert!(help.contains("observe"));
        assert!(help.contains(&MAX_SCRIPT_BYTES.to_string()));
        assert!(help.contains("clientInfo"));
    }

    #[test]
    fn policy_summary_parses_profiles_and_allowlists() {
        let supervised = PolicySummary::from_parts(Some("  SUPERVISED "), None);
        assert_eq!(supervised.profile, Profile::Supervised);
        assert!(supervised.config_error().is_none());

        let allowed = PolicySummary::from_parts(Some("autonomous"), Some("click, help click"));
        assert_eq!(
            allowed.allowed_ops,
            Some(vec!["click".to_string(), "help".to_string()])
        );
        assert!(allowed.config_error().is_none());

        let empty = PolicySummary::from_parts(Some("observe"), Some(" , \t "));
        assert_eq!(empty.allowed_ops, None);
        assert!(empty.config_error().is_none());
    }

    #[test]
    fn policy_summary_invalid_values_fail_closed() {
        let bad_profile = PolicySummary::from_parts(Some("admin"), None);
        assert!(bad_profile.config_error().is_some());
        assert!(bad_profile.summary_line().contains("FAIL_CLOSED"));

        let bad_op = PolicySummary::from_parts(Some("observe"), Some("click,not_an_op"));
        assert!(bad_op
            .config_error()
            .expect("error")
            .contains("unknown operation"));

        let both = PolicySummary::from_parts(Some("x"), Some("y"));
        assert!(both.config_error().expect("error").contains(';'));
    }
}
