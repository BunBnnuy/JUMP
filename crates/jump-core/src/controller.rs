use std::thread;
use std::time::{Duration, Instant};

use crate::apps;
use crate::capture;
use crate::clipboard;
use crate::display;
use crate::dpi;
use crate::encode;
use crate::error::{JumError, Result};
use crate::input;
use crate::state;
use crate::types::*;
use crate::util::round2;
use crate::windowing;

const GRID_W: usize = 128;
const GRID_H: usize = 72;

/// Controlador síncrono de JUPM: captura, input, ventanas, apps, estado y esperas.
/// Es barato de clonar y seguro de compartir entre hilos (`Send + Sync`).
#[derive(Debug, Clone, Default)]
pub struct Controller;

impl Controller {
    /// Activa Per-Monitor V2 DPI awareness (idempotente).
    pub fn new() -> Result<Self> {
        let _ = dpi::ensure_dpi_awareness();
        Ok(Self)
    }

    pub fn dpi_init(&self) -> dpi::DpiInit {
        dpi::ensure_dpi_awareness()
    }

    pub fn screenshot(&self, opts: &ScreenshotOpts) -> Result<Shot> {
        let t0 = Instant::now();
        let monitors = display::list_monitors()?;
        let (region, monitor, window) = if let Some(selector) = &opts.window {
            let vs = display::virtual_screen();
            let win = windowing::list_windows()?
                .into_iter()
                .find(|w| selector.matches(w))
                .ok_or_else(|| {
                    JumError::NotFound(format!(
                        "window matching {} (for screenshot)",
                        selector.describe()
                    ))
                })?;
            if win.minimized {
                return Err(JumError::invalid(format!(
                    "window \"{}\" is minimized; focus/restore it before capturing",
                    win.title
                )));
            }
            let base = win.rect;
            let target = if let Some(rel) = opts.region {
                Rect {
                    x: base.x.saturating_add(rel.x),
                    y: base.y.saturating_add(rel.y),
                    width: rel.width,
                    height: rel.height,
                }
            } else {
                base
            };
            let clipped = target.intersect(&base).ok_or_else(|| {
                JumError::invalid("screenshot region does not intersect the window bounds")
            })?;
            let clipped = clipped.intersect(&vs).ok_or_else(|| {
                JumError::invalid("window is outside the visible virtual desktop")
            })?;
            (clipped, win.monitor, Some(win.id))
        } else {
            let (region, monitor) = display::resolve_capture_region(opts, &monitors)?;
            (region, monitor, None)
        };
        let (frame, backend) = capture::capture_frame(region, opts.include_cursor.unwrap_or(true))?;
        let t1 = Instant::now();
        let quality = opts.quality.unwrap_or(78).clamp(1, 100);
        let max_width = opts.max_width.unwrap_or(1280);
        let enc = encode::encode_jpeg(&frame, quality, max_width)?;
        let t2 = Instant::now();
        let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let capture_ms = (t1 - t0).as_secs_f64() * 1000.0;
        let after_capture_ms = (t2 - t1).as_secs_f64() * 1000.0;
        let encode_ms = (after_capture_ms - enc.resize_ms).max(0.0);
        Ok(Shot {
            width: enc.width,
            height: enc.height,
            screen: region,
            monitor,
            window,
            backend,
            mime: "image/jpeg",
            jpeg_bytes: enc.jpeg.len(),
            capture_ms: round2(capture_ms),
            resize_ms: round2(enc.resize_ms),
            encode_ms: round2(encode_ms),
            total_ms: round2(total_ms),
            bytes: enc.jpeg,
        })
    }

    pub fn cursor_pos(&self) -> Result<(i32, i32)> {
        capture::cursor_pos()
    }

    // --- Ratón ---
    pub fn click(&self, x: i32, y: i32, opts: &ClickOpts) -> Result<()> {
        // Indicador visual: cursor celeste + onda en el punto del click.
        crate::overlay::show_cursor(x, y, true);
        input::click(x, y, opts)
    }

    pub fn move_mouse(&self, x: i32, y: i32, opts: &MoveOpts) -> Result<()> {
        input::move_mouse(x, y, opts)
    }

    pub fn drag(&self, from: (i32, i32), to: (i32, i32), opts: &DragOpts) -> Result<()> {
        input::drag(from, to, opts)
    }

    pub fn scroll(&self, x: Option<i32>, y: Option<i32>, dy: i32, dx: i32) -> Result<()> {
        input::scroll(x, y, dy, dx)
    }

    // --- Teclado ---
    pub fn press(&self, combo: &str, opts: &PressOpts) -> Result<()> {
        input::press(combo, opts)
    }

    pub fn key_down(&self, key: &str) -> Result<()> {
        input::key_down(key)
    }

    pub fn key_up(&self, key: &str) -> Result<()> {
        input::key_up(key)
    }

    pub fn type_text(&self, text: &str, opts: &TypeOpts) -> Result<()> {
        input::type_text(text, opts)
    }

    // --- Ventanas / apps ---
    pub fn windows(&self) -> Result<Vec<WindowInfo>> {
        windowing::list_windows()
    }

    pub fn focus(&self, selector: &WindowSelector) -> Result<WindowInfo> {
        windowing::focus_window(selector)
    }

    pub fn wait_for_window(
        &self,
        selector: &WindowSelector,
        timeout_ms: u64,
        poll_ms: u64,
        stop: Option<&dyn Fn() -> bool>,
    ) -> Result<WaitWindowResult> {
        windowing::wait_for_window(selector, timeout_ms, poll_ms, stop)
    }

    pub fn launch(&self, opts: &LaunchOpts) -> Result<LaunchResult> {
        let resolved = apps::resolve_launch_target(&opts.app, opts.args.as_deref());
        let pid = windowing::shell_execute(
            &resolved.resolved,
            resolved.args.as_deref(),
            opts.cwd.as_deref(),
        )?;
        Ok(LaunchResult {
            target: opts.app.clone(),
            resolved: resolved.resolved,
            pid,
        })
    }

    pub fn state(&self) -> Result<SystemState> {
        state::system_state()
    }

    pub fn monitors(&self) -> Result<Vec<MonitorInfo>> {
        display::list_monitors()
    }

    pub fn apps(&self, query: Option<&str>, refresh: bool) -> Result<AppsResult> {
        apps::list_apps(query, refresh)
    }

    // --- Portapapeles ---
    pub fn clipboard_read(&self) -> Result<String> {
        clipboard::read_text()
    }

    pub fn clipboard_write(&self, text: &str) -> Result<()> {
        clipboard::write_text(text)
    }

    // --- Esperas ---
    fn resolve_watch_region(opts: &WaitChangeOpts) -> Result<Rect> {
        let monitors = display::list_monitors()?;
        let so = ScreenshotOpts {
            monitor: opts.monitor.clone(),
            region: opts.region,
            ..Default::default()
        };
        let (region, _) = display::resolve_capture_region(&so, &monitors)?;
        Ok(region)
    }

    /// Guarda una muestra de pantalla (rejilla 128x72) para comparar cambios posteriores con
    /// `wait_for_change_since`. Útil para capturar la línea base antes de una acción.
    pub fn mark(&self, opts: &WaitChangeOpts) -> Result<ScreenMark> {
        let region = Self::resolve_watch_region(opts)?;
        let grid = sample_grid(region)?;
        Ok(ScreenMark { region, grid })
    }

    /// Espera cambios de pantalla comparando contra una marca previa.
    pub fn wait_for_change_since(
        &self,
        mark: &ScreenMark,
        opts: &WaitChangeOpts,
        stop: Option<&dyn Fn() -> bool>,
    ) -> Result<WaitChangeResult> {
        let timeout = Duration::from_millis(opts.timeout_ms.unwrap_or(5000).clamp(1, 600_000));
        let interval_ms = opts.interval_ms.unwrap_or(50).clamp(15, 2_000);
        // 0.0004 ≈ 4 celdas de la rejilla 128x72: ignora parpadeo del caret (1-2 celdas) y detecta
        // cambios de texto/controles pequeños. Para cambios de una sola celda usar 0.0001.
        let threshold = opts.threshold.unwrap_or(0.0004).clamp(0.0, 1.0);
        let pixel_delta = opts.pixel_delta.unwrap_or(16).min(255) as i32;
        let region = mark.region;

        let start = Instant::now();
        loop {
            if stop.map(|f| f()).unwrap_or(false) {
                return Err(JumError::msg("interrupted while waiting for screen change"));
            }
            let cur = sample_grid(region)?;
            let ratio = changed_ratio(&mark.grid, &cur, pixel_delta);
            if ratio > 0.0 && ratio >= threshold {
                return Ok(WaitChangeResult {
                    changed: true,
                    elapsed_ms: round2(start.elapsed().as_secs_f64() * 1000.0),
                    changed_ratio: (ratio * 100_000.0).round() / 100_000.0,
                });
            }
            let elapsed = start.elapsed();
            if elapsed >= timeout {
                return Ok(WaitChangeResult {
                    changed: false,
                    elapsed_ms: round2(elapsed.as_secs_f64() * 1000.0),
                    changed_ratio: 0.0,
                });
            }
            let sleep_for = Duration::from_millis(interval_ms).min(timeout.saturating_sub(elapsed));
            thread::sleep(sleep_for);
        }
    }

    /// Toma la línea base ahora y espera hasta que la pantalla cambie respecto a ella.
    pub fn wait_for_change(
        &self,
        opts: &WaitChangeOpts,
        stop: Option<&dyn Fn() -> bool>,
    ) -> Result<WaitChangeResult> {
        let mark = self.mark(opts)?;
        self.wait_for_change_since(&mark, opts, stop)
    }
}

/// Muestra de pantalla guardada por `Controller::mark`.
#[derive(Debug, Clone)]
pub struct ScreenMark {
    pub region: Rect,
    pub grid: Vec<[u8; 3]>,
}

fn changed_ratio(base: &[[u8; 3]], cur: &[[u8; 3]], pixel_delta: i32) -> f64 {
    let mut changed = 0usize;
    for (a, b) in base.iter().zip(cur.iter()) {
        if (a[0] as i32 - b[0] as i32).abs() > pixel_delta
            || (a[1] as i32 - b[1] as i32).abs() > pixel_delta
            || (a[2] as i32 - b[2] as i32).abs() > pixel_delta
        {
            changed += 1;
        }
    }
    if base.is_empty() {
        0.0
    } else {
        changed as f64 / base.len() as f64
    }
}

/// Muestrea la región en una rejilla fija 128x72 promediando todos los píxeles RGB de cada celda.
/// El promedio por celda pequeña (~12 px) detecta cambios de texto/scroll que un muestreo disperso pierde.
fn sample_grid(region: Rect) -> Result<Vec<[u8; 3]>> {
    let (frame, _) = capture::capture_frame(region, false)?;
    let fw = frame.width as usize;
    let fh = frame.height as usize;
    if fw == 0 || fh == 0 {
        return Err(JumError::msg("empty capture region while sampling screen"));
    }
    let mut out = Vec::with_capacity(GRID_W * GRID_H);
    for gy in 0..GRID_H {
        let y0 = gy * fh / GRID_H;
        let y1 = (((gy + 1) * fh / GRID_H).max(y0 + 1)).min(fh);
        for gx in 0..GRID_W {
            let x0 = gx * fw / GRID_W;
            let x1 = (((gx + 1) * fw / GRID_W).max(x0 + 1)).min(fw);
            let mut r = 0u64;
            let mut g = 0u64;
            let mut b = 0u64;
            let mut n = 0u64;
            let mut y = y0;
            while y < y1 {
                let row = y * fw * 4;
                let mut x = x0;
                while x < x1 {
                    let idx = row + x * 4;
                    b += frame.bgra[idx] as u64;
                    g += frame.bgra[idx + 1] as u64;
                    r += frame.bgra[idx + 2] as u64;
                    n += 1;
                    x += 1;
                }
                y += 1;
            }
            let n = n.max(1);
            out.push([(r / n) as u8, (g / n) as u8, (b / n) as u8]);
        }
    }
    Ok(out)
}
