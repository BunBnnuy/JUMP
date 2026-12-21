//! Overlay visual de JUPM: indica en pantalla que una IA está controlando el PC.
//!
//! - Borde azul alrededor de todos los monitores.
//! - Etiqueta «<Aplicación de origen> está controlando tu PC» en cada monitor.
//! - Panel compacto con las últimas 3 acciones (en el monitor primario).
//! - Cursor celeste + ondas al enviar clicks.
//!
//! Implementación: ventana layered (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE |
//! WS_EX_TOOLWINDOW | WS_EX_TOPMOST`) que cubre el escritorio virtual, dibujada por software con
//! `tiny-skia` + `ab_glyph` y presentada con `UpdateLayeredWindow`. Se excluye de las capturas
//! (`WDA_EXCLUDEFROMCAPTURE`) para que las screenshots que ve el modelo no incluyan el overlay.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use ab_glyph::{Font, FontArc, GlyphId, PxScale, ScaleFont, point};
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, Stroke, Transform,
};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HDC,
    HGDIOBJ, ReleaseDC, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, HWND_TOPMOST, MSG, PM_REMOVE,
    PeekMessageW, RegisterClassExW, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_SHOWWINDOW, SetWindowDisplayAffinity, SetWindowPos, ShowWindow, ULW_ALPHA,
    UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use crate::display;
use crate::dpi::ensure_dpi_awareness;
use crate::types::Rect;

const MAX_LOG_ENTRIES: usize = 3;
const DEFAULT_GRACE_MS: u64 = 5000;
const CURSOR_VISIBLE_MS: f32 = 1200.0;
const CURSOR_FADE_START_MS: f32 = 750.0;
const RIPPLE_MS: f32 = 520.0;
const OVERLAY_TICK_MS: u64 = 33;

// ---------------------------------------------------------------------------
// API global (hilo-segura)
// ---------------------------------------------------------------------------

enum Cmd {
    Begin,
    End,
    Action(String),
    Cursor {
        x: i32,
        y: i32,
        pulse: bool,
    },
    /// Rectángulo físico de interés (captura de ventana/región); None = contorno de todos los monitores.
    FocusRegion(Option<Rect>),
    Source(String),
    Disable,
}

struct OverlayGlobal {
    enabled: AtomicBool,
    source: Mutex<String>,
    tx: Mutex<Option<Sender<Cmd>>>,
}

static OVERLAY: OnceLock<OverlayGlobal> = OnceLock::new();

fn global() -> &'static OverlayGlobal {
    OVERLAY.get_or_init(|| OverlayGlobal {
        enabled: AtomicBool::new(false),
        source: Mutex::new("JUMP".to_string()),
        tx: Mutex::new(None),
    })
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Convierte el nombre del cliente MCP (p. ej. `opencode`, `claude-ai`, `codex`) en una etiqueta amigable.
pub fn friendly_source_name(raw: &str) -> String {
    let r = raw.trim();
    if r.is_empty() {
        return "JUMP".to_string();
    }
    let l = r.to_lowercase();
    let mapped: &str = if l == "jump cli" {
        "JUMP CLI"
    } else if l == "jump agent" {
        "JUMP Agent"
    } else if l.contains("opencode") {
        "OpenCode"
    } else if l.contains("claude") {
        "Claude"
    } else if l.contains("codex") {
        "Codex"
    } else if l.contains("cursor") {
        "Cursor"
    } else if l.contains("antigravity") {
        "Antigravity"
    } else if l.contains("t3 code") || l.contains("t3code") || l == "t3" {
        "T3 Code"
    } else if l.contains("jump") {
        "JUMP"
    } else {
        r
    };
    mapped.chars().take(28).collect()
}

/// Activa el overlay indicando la aplicación de origen (p. ej. "OpenCode").
/// Respeta `JUMP_OVERLAY=0` para desactivarlo por completo.
pub fn enable(source: &str) {
    if let Ok(v) = std::env::var("JUMP_OVERLAY") {
        if matches!(
            v.trim().to_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ) {
            return;
        }
    }
    let g = global();
    *lock(&g.source) = friendly_source_name(source);
    g.enabled.store(true, Ordering::Relaxed);
}

pub fn disable() {
    let g = global();
    g.enabled.store(false, Ordering::Relaxed);
    let _ = send(Cmd::Disable);
}

pub fn is_enabled() -> bool {
    global().enabled.load(Ordering::Relaxed)
}

/// Cambia la etiqueta de origen (p. ej. al recibir `clientInfo` del cliente MCP).
pub fn set_source(source: &str) {
    let name = friendly_source_name(source);
    let g = global();
    {
        let mut cur = lock(&g.source);
        if *cur == name {
            return;
        }
        *cur = name.clone();
    }
    let started = lock(&g.tx).is_some();
    if started {
        let _ = send(Cmd::Source(name));
    }
}

fn send(cmd: Cmd) -> bool {
    let g = global();
    if !g.enabled.load(Ordering::Relaxed) {
        return false;
    }
    let mut guard = lock(&g.tx);
    if guard.is_none() {
        let (tx, rx) = channel::<Cmd>();
        let source = lock(&g.source).clone();
        let spawned = thread::Builder::new()
            .name("jump-overlay".to_string())
            .spawn(move || {
                if let Some(state) = OverlayState::new(source) {
                    state.run(rx);
                }
            });
        if spawned.is_err() {
            return false;
        }
        *guard = Some(tx);
    }
    guard
        .as_ref()
        .map(|tx| tx.send(cmd).is_ok())
        .unwrap_or(false)
}

/// Marca el inicio de una ejecución de `execute` (mantiene el overlay visible mientras dure).
pub fn begin_activity() {
    let _ = send(Cmd::Begin);
}

/// Marca el fin de una ejecución; el overlay permanece visible durante el periodo de gracia.
pub fn end_activity() {
    let _ = send(Cmd::End);
}

/// Registra una acción para el log en pantalla (se muestran las 3 últimas).
pub fn record_action(text: impl Into<String>) {
    let text: String = text.into();
    if text.trim().is_empty() {
        return;
    }
    let _ = send(Cmd::Action(text));
}

/// Muestra el cursor celeste en coordenadas físicas de pantalla; `pulse` dibuja una onda (clicks).
pub fn show_cursor(x: i32, y: i32, pulse: bool) {
    let _ = send(Cmd::Cursor { x, y, pulse });
}

/// Limita el contorno azul del overlay a una región física de pantalla (zona de interés capturada).
/// Con `None` se dibuja el contorno alrededor de todos los monitores.
pub fn set_focus_region(rect: Option<Rect>) {
    let _ = send(Cmd::FocusRegion(rect));
}

// ---------------------------------------------------------------------------
// Estado del hilo del overlay
// ---------------------------------------------------------------------------

struct MonTile {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    primary: bool,
    scale: f32,
}

struct OverlayWin {
    hwnd: HWND,
    mem_dc: HDC,
    dib: windows::Win32::Graphics::Gdi::HBITMAP,
    old_obj: HGDIOBJ,
    bits: *mut u8,
    width: u32,
    height: u32,
    origin: (i32, i32),
    monitors: Vec<MonTile>,
}

struct Fonts {
    regular: Option<FontArc>,
    bold: Option<FontArc>,
}

#[derive(Clone)]
struct LogEntry {
    text: String,
    time: String,
}

#[derive(Clone, Copy)]
struct CursorState {
    x: f32,
    y: f32,
    shown: Instant,
}

#[derive(Clone, Copy)]
struct Ripple {
    x: f32,
    y: f32,
    start: Instant,
}

/// Región de interés activa, relativa al origen del escritorio virtual.
#[derive(Clone, Copy)]
struct FocusRect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

struct OverlayState {
    win: OverlayWin,
    fonts: Fonts,
    pix: Pixmap,
    source: String,
    actions: VecDeque<LogEntry>,
    busy: u32,
    lease_until: Instant,
    grace: Duration,
    shown: bool,
    dirty: bool,
    disabled: bool,
    cursor: Option<CursorState>,
    ripples: Vec<Ripple>,
    /// Si es Some, el contorno azul y la etiqueta se dibujan solo alrededor de esta región.
    focus: Option<FocusRect>,
    last_topmost: Instant,
}

impl OverlayState {
    fn new(source: String) -> Option<Self> {
        ensure_dpi_awareness();
        let win = create_overlay_win()?;
        let pix = Pixmap::new(win.width, win.height)?;
        let grace_ms = std::env::var("JUMP_OVERLAY_GRACE_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(DEFAULT_GRACE_MS)
            .clamp(500, 60_000);
        Some(Self {
            win,
            fonts: Fonts::load(),
            pix,
            source,
            actions: VecDeque::with_capacity(MAX_LOG_ENTRIES),
            busy: 0,
            lease_until: Instant::now(),
            grace: Duration::from_millis(grace_ms),
            shown: false,
            dirty: true,
            disabled: false,
            cursor: None,
            ripples: Vec::new(),
            focus: None,
            last_topmost: Instant::now(),
        })
    }

    fn touch(&mut self, now: Instant) {
        self.lease_until = now + self.grace;
        self.dirty = true;
    }

    fn handle(&mut self, cmd: Cmd, now: Instant) {
        match cmd {
            Cmd::Begin => {
                self.busy = self.busy.saturating_add(1);
                // Cada execute arranca con el contorno en todos los monitores; una captura de
                // ventana/región lo reduce a esa zona de interés.
                self.focus = None;
                self.touch(now);
            }
            Cmd::End => {
                self.busy = self.busy.saturating_sub(1);
                self.lease_until = now + self.grace;
                self.dirty = true;
            }
            Cmd::Action(text) => {
                let clean = sanitize_one_line(&text, 140);
                if !clean.is_empty() {
                    self.actions.push_back(LogEntry {
                        text: clean,
                        time: local_hms(),
                    });
                    while self.actions.len() > MAX_LOG_ENTRIES {
                        self.actions.pop_front();
                    }
                }
                self.touch(now);
            }
            Cmd::Cursor { x, y, pulse } => {
                let rx = (x - self.win.origin.0) as f32;
                let ry = (y - self.win.origin.1) as f32;
                self.cursor = Some(CursorState {
                    x: rx,
                    y: ry,
                    shown: now,
                });
                if pulse {
                    self.ripples.push(Ripple {
                        x: rx,
                        y: ry,
                        start: now,
                    });
                    if self.ripples.len() > 6 {
                        self.ripples.remove(0);
                    }
                }
                self.touch(now);
            }
            Cmd::FocusRegion(rect) => {
                self.focus = rect.and_then(|r| {
                    let rel = Rect {
                        x: r.x - self.win.origin.0,
                        y: r.y - self.win.origin.1,
                        width: r.width,
                        height: r.height,
                    };
                    let vs = Rect {
                        x: 0,
                        y: 0,
                        width: self.win.width as i32,
                        height: self.win.height as i32,
                    };
                    rel.intersect(&vs).map(|c| FocusRect {
                        x: c.x as f32,
                        y: c.y as f32,
                        w: c.width as f32,
                        h: c.height as f32,
                    })
                });
                self.touch(now);
            }
            Cmd::Source(name) => {
                if self.source != name {
                    self.source = name;
                    self.dirty = true;
                }
            }
            Cmd::Disable => {
                self.disabled = true;
                self.busy = 0;
                self.lease_until = now;
                self.cursor = None;
                self.ripples.clear();
                self.focus = None;
                self.dirty = true;
            }
        }
    }

    fn run(mut self, rx: Receiver<Cmd>) {
        loop {
            let now = Instant::now();
            let visible = self.visible(now);
            let wait = if self.shown && self.animating(now) {
                Duration::from_millis(OVERLAY_TICK_MS)
            } else if self.shown || visible {
                Duration::from_millis(60)
            } else {
                Duration::from_millis(400)
            };

            match rx.recv_timeout(wait) {
                Ok(cmd) => self.handle(cmd, now),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            while let Ok(cmd) = rx.try_recv() {
                self.handle(cmd, now);
            }

            self.prune_animation(Instant::now());
            self.sync_visibility(Instant::now());
            pump_messages();
        }
    }

    fn visible(&self, now: Instant) -> bool {
        !self.disabled && (self.busy > 0 || now < self.lease_until)
    }

    fn animating(&self, now: Instant) -> bool {
        let cursor_anim = self
            .cursor
            .map(|c| {
                now.saturating_duration_since(c.shown).as_secs_f32() * 1000.0 < CURSOR_VISIBLE_MS
            })
            .unwrap_or(false);
        cursor_anim || !self.ripples.is_empty()
    }

    fn prune_animation(&mut self, now: Instant) {
        if let Some(c) = self.cursor {
            if now.saturating_duration_since(c.shown).as_secs_f32() * 1000.0 >= CURSOR_VISIBLE_MS {
                self.cursor = None;
                self.dirty = true;
            }
        }
        let before = self.ripples.len();
        self.ripples
            .retain(|r| now.saturating_duration_since(r.start).as_secs_f32() * 1000.0 < RIPPLE_MS);
        if self.ripples.len() != before {
            self.dirty = true;
        }
    }

    fn sync_visibility(&mut self, now: Instant) {
        let visible = self.visible(now);
        if visible {
            if !self.shown {
                self.render(now);
                self.win.show();
                self.shown = true;
                self.dirty = false;
                self.last_topmost = now;
            } else {
                let anim = self.animating(now);
                if self.dirty || anim {
                    self.render(now);
                    self.dirty = false;
                }
                if now.saturating_duration_since(self.last_topmost) > Duration::from_millis(1500) {
                    self.win.assert_topmost();
                    self.last_topmost = now;
                }
            }
        } else if self.shown {
            self.win.hide();
            self.shown = false;
            self.dirty = true;
        }
    }

    fn render(&mut self, now: Instant) {
        render_overlay(
            &mut self.pix,
            &self.win,
            &self.fonts,
            &self.source,
            &self.actions,
            self.focus,
            self.cursor,
            &self.ripples,
            now,
        );
        self.win.present(&self.pix);
    }
}

// ---------------------------------------------------------------------------
// Ventana Win32 layered
// ---------------------------------------------------------------------------

unsafe extern "system" fn overlay_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn pump_messages() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = DispatchMessageW(&msg);
        }
    }
}

fn create_overlay_win() -> Option<OverlayWin> {
    let vs = display::virtual_screen();
    let mons = display::list_monitors().ok()?;
    let width = vs.width.max(1);
    let height = vs.height.max(1);

    // Garantiza que el borde no quede fuera del escritorio virtual.
    let tiles: Vec<MonTile> = mons
        .iter()
        .map(|m| MonTile {
            x: m.x - vs.x,
            y: m.y - vs.y,
            w: m.width,
            h: m.height,
            primary: m.primary,
            scale: (m.scale as f32).clamp(1.0, 2.5),
        })
        .collect();
    let has_primary = tiles.iter().any(|t| t.primary);
    let mut tiles = tiles;
    if !has_primary {
        if let Some(first) = tiles.first_mut() {
            first.primary = true;
        }
    }

    unsafe {
        let hinst = GetModuleHandleW(None).ok()?;
        let hinst = HINSTANCE(hinst.0);
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: Default::default(),
            lpfnWndProc: Some(overlay_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: Default::default(),
            hCursor: Default::default(),
            hbrBackground: Default::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("JumpOverlayWindow"),
            hIconSm: Default::default(),
        };
        // Si la clase ya existe (reintento), RegisterClassExW falla y se ignora.
        let _ = RegisterClassExW(&wc);

        let ex_style =
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST;
        let hwnd = match CreateWindowExW(
            ex_style,
            w!("JumpOverlayWindow"),
            w!("JUMP overlay"),
            WS_POPUP,
            vs.x,
            vs.y,
            width,
            height,
            None,
            None,
            Some(hinst),
            None,
        ) {
            Ok(h) if !h.0.is_null() => h,
            _ => return None,
        };
        // Excluir el overlay de las capturas de pantalla (incluidas las de JUPM).
        // JUMP_OVERLAY_SHOW_IN_CAPTURE=1 lo desactiva solo para depuración visual.
        let visible_in_capture = matches!(
            std::env::var("JUMP_OVERLAY_SHOW_IN_CAPTURE")
                .ok()
                .as_deref(),
            Some("1" | "true" | "TRUE" | "yes")
        );
        if !visible_in_capture {
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        }

        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let mut bi = BITMAPINFO::default();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        let mut bits_ptr: *mut c_void = std::ptr::null_mut();
        let dib = match CreateDIBSection(Some(mem_dc), &bi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
        {
            Ok(dib) if !bits_ptr.is_null() => dib,
            _ => {
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(None, screen_dc);
                let _ = DestroyWindow(hwnd);
                return None;
            }
        };
        let old_obj = SelectObject(mem_dc, HGDIOBJ(dib.0));
        let _ = ReleaseDC(None, screen_dc);

        Some(OverlayWin {
            hwnd,
            mem_dc,
            dib,
            old_obj,
            bits: bits_ptr as *mut u8,
            width: width as u32,
            height: height as u32,
            origin: (vs.x, vs.y),
            monitors: tiles,
        })
    }
}

impl OverlayWin {
    fn present(&self, pix: &Pixmap) {
        let n = (self.width as usize) * (self.height as usize) * 4;
        let src = pix.data();
        let len = n.min(src.len());
        // tiny-skia entrega RGBA premultiplicado; UpdateLayeredWindow espera BGRA premultiplicado.
        let dst = unsafe { std::slice::from_raw_parts_mut(self.bits, n) };
        let mut i = 0;
        while i + 3 < len {
            dst[i] = src[i + 2];
            dst[i + 1] = src[i + 1];
            dst[i + 2] = src[i];
            dst[i + 3] = src[i + 3];
            i += 4;
        }
        unsafe {
            let size = SIZE {
                cx: self.width as i32,
                cy: self.height as i32,
            };
            let src_pt = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                self.hwnd,
                None,
                None,
                Some(&size),
                Some(self.mem_dc),
                Some(&src_pt),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    }

    fn show(&self) {
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }

    fn hide(&self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }

    fn assert_topmost(&self) {
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
}

impl Drop for OverlayWin {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.mem_dc, self.old_obj);
            let _ = DeleteObject(HGDIOBJ(self.dib.0));
            let _ = DeleteDC(self.mem_dc);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

// ---------------------------------------------------------------------------
// Fuentes y texto (ab_glyph)
// ---------------------------------------------------------------------------

impl Fonts {
    fn load() -> Self {
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_string());
        let fdir = format!("{windir}\\Fonts");
        let regular = load_font(&[
            &format!("{fdir}\\segoeui.ttf"),
            &format!("{fdir}\\arial.ttf"),
        ]);
        let bold = load_font(&[
            &format!("{fdir}\\segoeuib.ttf"),
            &format!("{fdir}\\arialbd.ttf"),
            &format!("{fdir}\\segoeui.ttf"),
        ]);
        Self { regular, bold }
    }
}

fn load_font(paths: &[&str]) -> Option<FontArc> {
    for p in paths {
        if let Ok(bytes) = std::fs::read(p) {
            if let Ok(font) = FontArc::try_from_vec(bytes) {
                return Some(font);
            }
        }
    }
    None
}

fn text_width(font: &FontArc, size: f32, text: &str) -> f32 {
    let scaled = font.as_scaled(PxScale::from(size));
    let mut w = 0.0f32;
    let mut prev: Option<GlyphId> = None;
    for ch in text.chars() {
        let id = scaled.glyph_id(ch);
        if let Some(p) = prev {
            w += scaled.kern(p, id);
        }
        w += scaled.h_advance(id);
        prev = Some(id);
    }
    w
}

fn text_baseline(font: &FontArc, size: f32, center_y: f32) -> f32 {
    let scaled = font.as_scaled(PxScale::from(size));
    center_y + (scaled.ascent() - scaled.descent()) / 2.0
}

fn fit_text(font: &FontArc, size: f32, text: &str, max_w: f32) -> String {
    if max_w <= 0.0 {
        return String::new();
    }
    if text_width(font, size, text) <= max_w {
        return text.to_string();
    }
    let scaled = font.as_scaled(PxScale::from(size));
    let ell_w = scaled.h_advance(scaled.glyph_id('…'));
    let mut out = String::new();
    let mut w = 0.0f32;
    let mut prev: Option<GlyphId> = None;
    for ch in text.chars() {
        let id = scaled.glyph_id(ch);
        let k = prev.map(|p| scaled.kern(p, id)).unwrap_or(0.0);
        let adv = scaled.h_advance(id);
        if w + k + adv + ell_w > max_w {
            break;
        }
        out.push(ch);
        w += k + adv;
        prev = Some(id);
    }
    out.push('…');
    out
}

/// Dibuja texto antialiasing directamente sobre el pixmap premultiplicado RGBA.
fn draw_text(
    pix: &mut Pixmap,
    font: &FontArc,
    size: f32,
    x: f32,
    baseline: f32,
    rgba: [u8; 4],
    text: &str,
) {
    let scale = PxScale::from(size);
    let scaled = font.as_scaled(scale);
    let w = pix.width() as i32;
    let h = pix.height() as i32;
    let data = pix.data_mut();
    let (sr, sg, sb) = (rgba[0] as f32, rgba[1] as f32, rgba[2] as f32);
    let sa = rgba[3] as f32 / 255.0;
    let mut caret = x;
    let mut prev: Option<GlyphId> = None;
    for ch in text.chars() {
        if ch == '\n' || ch == '\r' {
            continue;
        }
        let id = scaled.glyph_id(ch);
        if let Some(p) = prev {
            caret += scaled.kern(p, id);
        }
        let glyph = id.with_scale_and_position(scale, point(caret, baseline));
        if let Some(outlined) = font.outline_glyph(glyph) {
            let b = outlined.px_bounds();
            outlined.draw(|gx, gy, cov| {
                let px = b.min.x as i32 + gx as i32;
                let py = b.min.y as i32 + gy as i32;
                if px < 0 || py < 0 || px >= w || py >= h {
                    return;
                }
                let a = cov.clamp(0.0, 1.0) * sa;
                if a <= 0.0 {
                    return;
                }
                let idx = ((py as usize * w as usize + px as usize) * 4) as usize;
                let inv = 1.0 - a;
                data[idx] = (data[idx] as f32 * inv + sr * a).round().min(255.0) as u8;
                data[idx + 1] = (data[idx + 1] as f32 * inv + sg * a).round().min(255.0) as u8;
                data[idx + 2] = (data[idx + 2] as f32 * inv + sb * a).round().min(255.0) as u8;
                data[idx + 3] = (data[idx + 3] as f32 * inv + 255.0 * a).round().min(255.0) as u8;
            });
        }
        caret += scaled.h_advance(id);
        prev = Some(id);
    }
}

// ---------------------------------------------------------------------------
// Dibujo (tiny-skia)
// ---------------------------------------------------------------------------

fn col(r: u8, g: u8, b: u8, a: u8) -> Color {
    Color::from_rgba8(r, g, b, a)
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius.min(w / 2.0).min(h / 2.0).max(0.0);
    let k = r * 0.552_284_8;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn make_paint(color: Color) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    paint
}

fn fill_path(pix: &mut Pixmap, path: &Path, color: Color) {
    let paint = make_paint(color);
    pix.fill_path(path, &paint, FillRule::Winding, Transform::identity(), None);
}

fn stroke_path(pix: &mut Pixmap, path: &Path, color: Color, width: f32) {
    let paint = make_paint(color);
    let stroke = Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };
    pix.stroke_path(path, &paint, &stroke, Transform::identity(), None);
}

fn fill_rounded(pix: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, color: Color) {
    if let Some(path) = rounded_rect_path(x, y, w, h, r) {
        fill_path(pix, &path, color);
    }
}

fn stroke_rounded(
    pix: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    color: Color,
    width: f32,
) {
    if let Some(path) = rounded_rect_path(x, y, w, h, r) {
        stroke_path(pix, &path, color, width);
    }
}

fn fill_circle(pix: &mut Pixmap, cx: f32, cy: f32, r: f32, color: Color) {
    let mut pb = PathBuilder::new();
    pb.push_circle(cx, cy, r.max(0.0));
    if let Some(path) = pb.finish() {
        fill_path(pix, &path, color);
    }
}

fn stroke_circle(pix: &mut Pixmap, cx: f32, cy: f32, r: f32, color: Color, width: f32) {
    let mut pb = PathBuilder::new();
    pb.push_circle(cx, cy, r.max(0.0));
    if let Some(path) = pb.finish() {
        stroke_path(pix, &path, color, width);
    }
}

fn cursor_path(tip_x: f32, tip_y: f32, s: f32) -> Option<Path> {
    // Flecha clásica apuntando arriba-izquierda; la punta cae exactamente en (tip_x, tip_y).
    const PTS: [(f32, f32); 7] = [
        (0.0, 0.0),
        (0.0, 21.0),
        (5.3, 16.2),
        (8.9, 24.5),
        (12.3, 22.9),
        (8.7, 14.8),
        (15.7, 14.8),
    ];
    let mut pb = PathBuilder::new();
    pb.move_to(tip_x + PTS[0].0 * s, tip_y + PTS[0].1 * s);
    for (px, py) in &PTS[1..] {
        pb.line_to(tip_x + px * s, tip_y + py * s);
    }
    pb.close();
    pb.finish()
}

fn monitor_scale_at(win: &OverlayWin, x: f32, y: f32) -> f32 {
    for m in &win.monitors {
        if x >= m.x as f32 && x < (m.x + m.w) as f32 && y >= m.y as f32 && y < (m.y + m.h) as f32 {
            return m.scale;
        }
    }
    win.monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| win.monitors.first())
        .map(|m| m.scale)
        .unwrap_or(1.0)
}

fn sanitize_one_line(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_space = false;
    for ch in text.chars() {
        let mapped = match ch {
            '\n' | '\r' | '\t' => ' ',
            c if c.is_control() => ' ',
            c => c,
        };
        if mapped == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        out.push(mapped);
    }
    let trimmed = out.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let mut s: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

fn local_hms() -> String {
    let st = unsafe { GetLocalTime() };
    format!("{:02}:{:02}:{:02}", st.wHour, st.wMinute, st.wSecond)
}

fn pill_info(bold: Option<&FontArc>, source: &str, s: f32) -> (f32, f32, f32, f32, f32, f32) {
    let label = format!("{source} está controlando tu PC");
    let label_size = 16.0 * s;
    let label_w = bold
        .map(|f| text_width(f, label_size, &label))
        .unwrap_or(0.0);
    let pad_x = 16.0 * s;
    let dot_r = 4.6 * s;
    let gap = 10.0 * s;
    let pill_h = 38.0 * s;
    let pill_w = pad_x * 2.0 + dot_r * 2.0 + gap + label_w;
    (pill_w, pill_h, pad_x, dot_r, gap, label_size)
}

fn draw_outline(pix: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, s: f32) {
    let glow_w = 10.0 * s;
    let core_w = 3.6 * s;
    let inset = glow_w / 2.0 + 2.0 * s;
    let bw = w - inset * 2.0;
    let bh = h - inset * 2.0;
    if bw <= 4.0 || bh <= 4.0 {
        return;
    }
    let radius = (15.0 * s).min(bw / 2.0).min(bh / 2.0).max(2.0);
    if let Some(path) = rounded_rect_path(x + inset, y + inset, bw, bh, radius) {
        stroke_path(pix, &path, col(56, 132, 255, 46), glow_w);
        stroke_path(pix, &path, col(47, 128, 255, 238), core_w);
    }
}

fn draw_pill(
    pix: &mut Pixmap,
    bold: Option<&FontArc>,
    source: &str,
    pill_x: f32,
    pill_y: f32,
    s: f32,
) {
    let label = format!("{source} está controlando tu PC");
    let (pill_w, pill_h, pad_x, dot_r, gap, label_size) = pill_info(bold, source, s);

    fill_rounded(
        pix,
        pill_x,
        pill_y + 3.0 * s,
        pill_w,
        pill_h,
        pill_h / 2.0,
        col(0, 0, 0, 72),
    );
    fill_rounded(
        pix,
        pill_x,
        pill_y,
        pill_w,
        pill_h,
        pill_h / 2.0,
        col(8, 13, 25, 224),
    );
    stroke_rounded(
        pix,
        pill_x + 0.7 * s,
        pill_y + 0.7 * s,
        pill_w - 1.4 * s,
        pill_h - 1.4 * s,
        (pill_h - 1.4 * s) / 2.0,
        col(59, 130, 246, 185),
        1.25 * s,
    );
    let cx = pill_x + pad_x + dot_r;
    let cy = pill_y + pill_h / 2.0;
    fill_circle(pix, cx, cy, dot_r + 4.0 * s, col(56, 189, 248, 52));
    fill_circle(pix, cx, cy, dot_r, col(56, 189, 248, 255));
    if let Some(f) = bold {
        let tx = cx + dot_r + gap;
        let baseline = text_baseline(f, label_size, cy);
        draw_text(
            pix,
            f,
            label_size,
            tx,
            baseline,
            [248, 250, 252, 255],
            &label,
        );
    }
}

fn log_panel_height(actions: &VecDeque<LogEntry>, s: f32) -> f32 {
    let pad = 14.0 * s;
    let title_h = 15.0 * s;
    let row_h = 21.5 * s;
    let rows = actions.len().max(1) as f32;
    pad + title_h + 4.0 * s + rows * row_h + pad - 5.0 * s
}

fn render_overlay(
    pix: &mut Pixmap,
    win: &OverlayWin,
    fonts: &Fonts,
    source: &str,
    actions: &VecDeque<LogEntry>,
    focus: Option<FocusRect>,
    cursor: Option<CursorState>,
    ripples: &[Ripple],
    now: Instant,
) {
    pix.fill(Color::TRANSPARENT);

    let bold = fonts.bold.as_ref().or(fonts.regular.as_ref());
    let regular = fonts.regular.as_ref().or(fonts.bold.as_ref());

    if let Some(r) = focus {
        // --- Zona de interés: el contorno azul y la etiqueta rodean SOLO la región capturada ---
        let s = monitor_scale_at(win, r.x + r.w / 2.0, r.y + r.h / 2.0);
        draw_outline(pix, r.x, r.y, r.w, r.h, s);
        let (pill_w, pill_h, ..) = pill_info(bold, source, s);
        let vw = win.width as f32;
        let vh = win.height as f32;
        let pill_x = (r.x + (r.w - pill_w) / 2.0).clamp(6.0, (vw - pill_w - 6.0).max(6.0));
        // Etiqueta dentro de la región, pegada al borde superior (como en los monitores).
        // Si la región es demasiado pequeña, se coloca encima o debajo de ella.
        let mut pill_y = r.y + 12.0 * s;
        if r.h < pill_h + 24.0 * s {
            let above = r.y - pill_h - 8.0 * s;
            pill_y = if above >= 6.0 {
                above
            } else {
                (r.y + r.h + 8.0 * s).min(vh - pill_h - 6.0).max(6.0)
            };
        }
        draw_pill(pix, bold, source, pill_x, pill_y, s);
    } else {
        // --- Sin zona de interés: contorno y etiqueta en todos los monitores ---
        for m in &win.monitors {
            let s = m.scale;
            draw_outline(pix, m.x as f32, m.y as f32, m.w as f32, m.h as f32, s);
            let (pill_w, ..) = pill_info(bold, source, s);
            let pill_x = m.x as f32 + (m.w as f32 - pill_w) / 2.0;
            let pill_y = m.y as f32 + 14.0 * s;
            draw_pill(pix, bold, source, pill_x, pill_y, s);
        }
    }

    // --- Panel de últimas acciones: monitor primario arriba al centro; si la zona de interés
    // lo taparía, se mueve abajo al centro. ---
    if let Some(pm) = win
        .monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| win.monitors.first())
    {
        let s = pm.scale;
        let (_, pill_h, ..) = pill_info(bold, source, s);
        let panel_h = log_panel_height(actions, s);
        let panel_w = 460.0 * s;
        let panel_x = pm.x as f32 + (pm.w as f32 - panel_w) / 2.0;
        let top_y = pm.y as f32 + 14.0 * s + pill_h + 9.0 * s;
        let would_overlap = focus
            .map(|r| {
                r.x < panel_x + panel_w
                    && r.x + r.w > panel_x
                    && r.y < top_y + panel_h
                    && r.y + r.h > top_y
            })
            .unwrap_or(false);
        let log_y = if would_overlap {
            (pm.y + pm.h) as f32 - panel_h - 14.0 * s
        } else {
            top_y
        };
        draw_log_panel(pix, bold, regular, pm, s, log_y, actions);
    }

    // --- Ondas de click ---
    for rp in ripples {
        let elapsed_ms = now.saturating_duration_since(rp.start).as_secs_f32() * 1000.0;
        let t = (elapsed_ms / RIPPLE_MS).clamp(0.0, 1.0);
        let s = monitor_scale_at(win, rp.x, rp.y);
        for k in 0..2 {
            let tk = t - 0.16 * k as f32;
            if tk <= 0.0 || tk >= 1.0 {
                continue;
            }
            let ease = 1.0 - (1.0 - tk).powi(3);
            let radius = (9.0 + 33.0 * ease) * s;
            let alpha = ((1.0 - tk).powi(2) * 215.0) as u8;
            let width = (3.0 - 1.1 * tk).max(1.3) * s;
            stroke_circle(pix, rp.x, rp.y, radius, col(56, 189, 248, alpha), width);
        }
    }

    // --- Cursor celeste ---
    if let Some(c) = cursor {
        let elapsed_ms = now.saturating_duration_since(c.shown).as_secs_f32() * 1000.0;
        let alpha = if elapsed_ms <= CURSOR_FADE_START_MS {
            1.0
        } else {
            ((CURSOR_VISIBLE_MS - elapsed_ms) / (CURSOR_VISIBLE_MS - CURSOR_FADE_START_MS))
                .clamp(0.0, 1.0)
        };
        if alpha > 0.0 {
            let s = monitor_scale_at(win, c.x, c.y) * 1.15;
            if let Some(path) = cursor_path(c.x + 2.0 * s, c.y + 2.6 * s, s) {
                fill_path(pix, &path, col(0, 0, 0, (95.0 * alpha) as u8));
            }
            if let Some(path) = cursor_path(c.x, c.y, s) {
                fill_path(pix, &path, col(56, 189, 248, (255.0 * alpha) as u8));
                stroke_path(
                    pix,
                    &path,
                    col(255, 255, 255, (242.0 * alpha) as u8),
                    1.5 * s,
                );
            }
        }
    }
}

fn draw_log_panel(
    pix: &mut Pixmap,
    bold: Option<&FontArc>,
    regular: Option<&FontArc>,
    m: &MonTile,
    s: f32,
    panel_y: f32,
    actions: &VecDeque<LogEntry>,
) {
    let title = "ÚLTIMAS ACCIONES";
    let title_size = 10.5 * s;
    let row_size = 12.8 * s;
    let time_size = 11.0 * s;
    let pad = 14.0 * s;
    let row_h = 21.5 * s;
    let title_h = 15.0 * s;
    let bullet = 3.1 * s;
    let gap = 10.0 * s;

    let panel_w = 460.0 * s;
    let rows = actions.len().max(1) as f32;
    let panel_h = pad + title_h + 4.0 * s + rows * row_h + pad - 5.0 * s;
    let panel_x = m.x as f32 + (m.w as f32 - panel_w) / 2.0;

    fill_rounded(
        pix,
        panel_x,
        panel_y + 2.5 * s,
        panel_w,
        panel_h,
        12.0 * s,
        col(0, 0, 0, 68),
    );
    fill_rounded(
        pix,
        panel_x,
        panel_y,
        panel_w,
        panel_h,
        12.0 * s,
        col(8, 13, 25, 208),
    );
    stroke_rounded(
        pix,
        panel_x + 0.5 * s,
        panel_y + 0.5 * s,
        panel_w - 1.0 * s,
        panel_h - 1.0 * s,
        12.0 * s,
        col(59, 130, 246, 98),
        1.0 * s,
    );

    if let Some(f) = bold {
        draw_text(
            pix,
            f,
            title_size,
            panel_x + pad,
            panel_y + pad + title_size * 0.92,
            [125, 211, 252, 235],
            title,
        );
    }

    let mut row_y = panel_y + pad + title_h + 4.0 * s;
    if actions.is_empty() {
        if let Some(f) = regular {
            draw_text(
                pix,
                f,
                row_size,
                panel_x + pad,
                text_baseline(f, row_size, row_y + row_h / 2.0),
                [148, 163, 184, 225],
                "Sin acciones todavía",
            );
        }
        return;
    }

    for a in actions {
        let cy = row_y + row_h / 2.0;
        fill_circle(
            pix,
            panel_x + pad + bullet,
            cy,
            bullet,
            col(56, 189, 248, 255),
        );
        if let Some(f) = regular {
            let time_w = text_width(f, time_size, &a.time);
            let text_x = panel_x + pad + bullet * 2.0 + gap;
            let max_text_w = (panel_x + panel_w - pad - time_w - 10.0 * s) - text_x;
            let fitted = fit_text(f, row_size, &a.text, max_text_w);
            draw_text(
                pix,
                f,
                row_size,
                text_x,
                text_baseline(f, row_size, cy),
                [226, 232, 240, 245],
                &fitted,
            );
            draw_text(
                pix,
                f,
                time_size,
                panel_x + panel_w - pad - time_w,
                text_baseline(f, time_size, cy),
                [148, 163, 184, 225],
                &a.time,
            );
        }
        row_y += row_h;
    }
}
