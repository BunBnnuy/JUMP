use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use clap::{Parser, Subcommand};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::service::{MaybeSendFuture, NotificationContext, RequestContext};
use rmcp::{RoleServer, ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use serde::Deserialize;

use jump_agent::{AgentConfig, list_models, run_task};
use jump_codemode::{HELP_TEXT, RunOptions, run_script};
use jump_core::{Controller, overlay};

const EXECUTE_DESCRIPTION: &str = "Execute JavaScript in the JUPM CodeMode sandbox (QuickJS) with the global `jump` API to control a real Windows desktop: batch a whole flow (launch, wait, inspect, fill, click, verify) in one call, then return a concise string/JSON. Top-level `await` works. Prefer `jump.uia.tree({window, role?, name?, interactiveOnly?})` + `jump.uia.click/setValue/fill/clickText/find` to locate and act on fields/buttons without screenshots, and `jump.screenshot({window, region?})` to capture only the window/area you need. Wait on conditions instead of fixed sleeps: `jump.waitForElement`, `jump.waitForValue`, `jump.waitForWindow`, `jump.waitForWindowClosed`, `jump.waitForFocus`, `jump.actAndVerify`; `jump.launch(app, {waitForWindow})` combines launch+wait. Saved reusable flows live in `jump.flows.list/run/save`. Attached screenshots are returned as images in order. Coordinates for jump.click/move/drag/scroll are pixels of the last attached screenshot; pass {screen:true} for physical screen pixels. Call `help` for the complete API reference. Limits: 30 s timeout by default, 8 attached screenshots per call.";

const HELP_DESCRIPTION: &str = "Return the full JUPM CodeMode API reference for the global `jump` object: capture, mouse, keyboard, windows, apps, state, clipboard, UIA filters/helpers, conditional waits, saved flows, options and examples.";

const SERVER_INSTRUCTIONS: &str = "JUPM (Just Use My PC) provides CodeMode computer use for Windows. Call `execute` with JavaScript that uses the global `jump` API to perform actions and capture screenshots; call `help` for the full API reference. Batch a complete flow per `execute` call. Prefer text over pixels: use `jump.uia.tree({window, role?, name?, interactiveOnly?})` / `jump.uia.find` + `jump.uia.click/setValue/fill/clickText` to locate and act on inputs/buttons without screenshots, and capture only the window or sub-region you need with `jump.screenshot({window, region?})`. Coordinates default to the pixel space of the last attached screenshot (use {screen:true} for physical pixels). Wait on conditions instead of fixed sleeps: `jump.waitForElement`, `jump.waitForValue`, `jump.waitForWindow`, `jump.waitForWindowClosed`, `jump.waitForFocus`, `jump.actAndVerify`, `jump.observe`; `jump.launch(app, {waitForWindow})` combines launch+wait. Keep output concise, attach only screenshots you must see, and reuse saved recipes with `jump.flows`. The desktop UI may be in Spanish.";

#[derive(Parser, Debug)]
#[command(
    name = "jump",
    version,
    about = "JUPM — Just Use My PC: fast CodeMode computer-use MCP server for Windows"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Run the MCP server over stdio (for MCP clients). This is the main mode.
    Mcp,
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
    /// Search installed/running apps using the JUPM index.
    Apps {
        /// Optional substring query.
        query: Option<String>,
        /// Force rescan of the Start Menu index.
        #[arg(long)]
        refresh: bool,
    },
}

#[derive(Debug, Deserialize, rmcp::schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ExecuteReq {
    /// JavaScript code to run. Use the global `jump` API, `await` freely, and end with `return <concise result>`.
    code: String,
    /// Optional timeout in milliseconds (default 30000, max 600000).
    #[serde(default, alias = "timeout_ms")]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, rmcp::schemars::JsonSchema)]
struct HelpReq {}

#[derive(Clone)]
struct JumpServer {
    controller: Arc<Controller>,
}

impl JumpServer {
    fn new() -> anyhow::Result<Self> {
        let controller = Controller::new()?;
        Ok(Self {
            controller: Arc::new(controller),
        })
    }
}

#[tool_router]
impl JumpServer {
    #[tool(name = "execute", description = EXECUTE_DESCRIPTION)]
    async fn execute(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(req): Parameters<ExecuteReq>,
    ) -> CallToolResult {
        // Refresca la etiqueta del overlay con el nombre del cliente MCP en cada llamada
        // (funciona con cualquier versión de protocolo, incluso si no llega notifications/initialized).
        apply_source_from_client_info(context.client_info());
        let opts = RunOptions::with_timeout_ms(req.timeout_ms);
        let controller = self.controller.clone();
        let joined =
            tokio::task::spawn_blocking(move || run_script(controller, req.code, opts)).await;
        match joined {
            Ok(run) => {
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
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!(
                "ERROR: internal execution failure: {e}"
            ))]),
        }
    }

    #[tool(name = "help", description = HELP_DESCRIPTION)]
    async fn help(&self, Parameters(_req): Parameters<HelpReq>) -> CallToolResult {
        CallToolResult::success(vec![ContentBlock::text(HELP_TEXT.to_string())])
    }
}

#[tool_handler]
impl ServerHandler for JumpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new("jump", env!("CARGO_PKG_VERSION"))
                    .with_title("JUPM — Just Use My PC")
                    .with_description("CodeMode computer-use MCP server for Windows"),
            )
            .with_instructions(SERVER_INSTRUCTIONS)
    }

    fn on_initialized(
        &self,
        context: NotificationContext<RoleServer>,
    ) -> impl std::future::Future<Output = ()> + MaybeSendFuture + '_ {
        async move {
            // La etiqueta del overlay muestra el nombre del cliente MCP (p. ej. «OpenCode»).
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

/// Nombre de app de origen por defecto (JUMP_SOURCE_APP tiene prioridad).
fn initial_source(default: &str) -> String {
    env_source_override().unwrap_or_else(|| default.to_string())
}

/// Actualiza la etiqueta del overlay con el `clientInfo` del cliente MCP (p. ej. «OpenCode»).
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
    let raw = raw.trim();
    if raw.is_empty() {
        return;
    }
    eprintln!("[jump] MCP client info: name={raw:?}");
    overlay::set_source(raw);
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Cmd::Mcp) => cmd_mcp().await,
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

async fn cmd_mcp() -> anyhow::Result<()> {
    // Overlay indicador en pantalla (borde azul + etiqueta + cursor celeste + últimas 3 acciones).
    // Se desactiva con JUMP_OVERLAY=0. La etiqueta se actualiza al recibir clientInfo en initialize.
    overlay::enable(&initial_source("JUMP"));
    // Precalienta en segundo plano el índice del Menú Inicio (caché en disco/memoria) para que
    // el primer jump.launch() no pague el escaneo COM/PowerShell.
    std::thread::spawn(jump_core::apps::prewarm);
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
    std::thread::spawn(jump_core::apps::prewarm);
    let controller = Arc::new(Controller::new()?);
    if std::io::stdin().is_terminal() {
        println!("JUPM REPL — JavaScript con `jump.*` (una línea por script; `exit` para salir).");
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
    std::thread::spawn(jump_core::apps::prewarm);
    let controller = Arc::new(Controller::new()?);
    println!(
        "JUPM agent | model={} | maxSteps={} | keepImages={} | reasoning={}",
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
    println!("JUPM doctor {}", env!("CARGO_PKG_VERSION"));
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
        println!("  última captura guardada en {}", path.display());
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

    // Conectividad OpenCode (si hay .env / variables)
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

/// Benchmarks genéricos (sin apps concretas): mide captura, UIA, ventanas, índice de apps,
/// esperas por condición, flujos y sobrecarga del sandbox. Guarda `.jump/bench/latest.json`.
fn cmd_bench(runs: u32, json_only: bool) -> anyhow::Result<()> {
    use jump_core::{Rect, ScreenshotOpts, UiaFilter, WindowSelector};
    let runs = runs.clamp(1, 50);
    let c = Arc::new(Controller::new()?);
    let mut lines: Vec<String> = Vec::new();
    let mut report = serde_json::Map::new();
    lines.push(format!("JUPM bench (runs={runs})"));

    // 1) Sobrecarga del sandbox QuickJS + puente host (script trivial).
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

    // 2) state() y windows().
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

    // 3) Índice de apps (memoria/disco; la primera llamada de la sesión puede escanear).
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

    // 4) Captura: pantalla completa (monitor primario), región pequeña y ventana en primer plano.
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

    // 5) UIA: árbol del foreground, lookup cacheado por id, waitForElement, waitForWindow.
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

    // 6) Flujos guardados (list).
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

    // Guardar reporte JSON.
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
