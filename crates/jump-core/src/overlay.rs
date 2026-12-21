//! Visual overlay for JUMP: indicates on screen that an AI is controlling the PC.
//!
//! - Blue border around all monitors.
//! - Label “<Source app> is controlling your PC (reported by client, not verified)”.
//! - Compact panel with the last 3 actions (on the primary monitor), with input values redacted.
//! - Sky-blue cursor + ripples when sending clicks.
//! - Persistent native Windows control panel (Pause, Continue, Emergency stop, Reactivate manually)
//!   showing shared control status, elevation, the effective JUMP_PROFILE, and client identity.
//!   The control panel is independent of the activity overlay and cannot be hidden by
//!   `JUMP_OVERLAY=0` or `overlay::disable()`.
//!
//! Implementation: the decorative layer is a layered window (`WS_EX_LAYERED | WS_EX_TRANSPARENT |
//! WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST`) covering the virtual desktop, drawn in
//! software with `tiny-skia` + `ab_glyph` and presented with `UpdateLayeredWindow`. It is excluded
//! from captures (`WDA_EXCLUDEFROMCAPTURE`) so the screenshots the model sees do not include the
//! overlay. The control panel is a separate native topmost tool window with real Win32 buttons,
//! owned by its own thread, also excluded from captures (`WDA_EXCLUDEFROMCAPTURE`).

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
use windows::Win32::Foundation::{
    COLORREF, CloseHandle, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, COLOR_BTNFACE,
    CreateCompatibleDC, CreateDIBSection, DEFAULT_GUI_FONT, DIB_RGB_COLORS, DeleteDC, DeleteObject,
    GetDC, GetStockObject, GetSysColorBrush, HDC, HGDIOBJ, ReleaseDC, SelectObject, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows::Win32::Security::{
    GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    BN_CLICKED, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, HMENU, HWND_TOPMOST, IDC_ARROW, LoadCursorW, MA_NOACTIVATE, MSG, PM_REMOVE,
    PeekMessageW, RegisterClassExW, SC_CLOSE, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SendMessageW, SetWindowDisplayAffinity, SetWindowPos,
    SetWindowTextW, ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CTLCOLORSTATIC, WM_MOUSEACTIVATE,
    WM_SETFONT, WM_SYSCOMMAND, WNDCLASSEXW, WS_BORDER, WS_CHILD, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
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
// Global API (thread-safe)
// ---------------------------------------------------------------------------

enum Cmd {
    Enable,
    Begin,
    End,
    Action(String),
    Cursor {
        x: i32,
        y: i32,
        pulse: bool,
    },
    /// Physical rectangle of interest (window/region capture); None = outline of all monitors.
    FocusRegion(Option<Rect>),
    Source(String),
    Disable,
}

struct OverlayGlobal {
    /// Whether the decorative activity overlay is allowed (JUMP_OVERLAY). Safety controls ignore it.
    enabled: AtomicBool,
    source: Mutex<String>,
    tx: Mutex<Option<Sender<Cmd>>>,
    controls_started: AtomicBool,
    runtime_started: AtomicBool,
}

static OVERLAY: OnceLock<OverlayGlobal> = OnceLock::new();

fn global() -> &'static OverlayGlobal {
    OVERLAY.get_or_init(|| OverlayGlobal {
        enabled: AtomicBool::new(false),
        source: Mutex::new("JUMP".to_string()),
        tx: Mutex::new(None),
        controls_started: AtomicBool::new(false),
        runtime_started: AtomicBool::new(false),
    })
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Converts the MCP client name (e.g. `opencode`, `claude-ai`, `codex`) into a friendly label.
/// This is a client-reported hint only; the UI always labels it as reported, not verified.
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
    let clean = sanitize_one_line(mapped, 28);
    if clean.is_empty() {
        "JUMP".to_string()
    } else {
        clean
    }
}

fn env_disables_overlay() -> bool {
    matches!(
        std::env::var("JUMP_OVERLAY")
            .ok()
            .map(|v| v.trim().to_lowercase())
            .as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

/// Enables the activity overlay indicating the source application (e.g. "OpenCode") and starts
/// the safety control panel. `JUMP_OVERLAY=0` hides only the decorative activity overlay; native
/// Pause / Continue / Emergency stop / Reactivate manually controls are always started.
pub fn enable(source: &str) {
    let g = global();
    *lock(&g.source) = friendly_source_name(source);
    start_runtime();
}

/// Starts the decorative overlay (unless disabled by `JUMP_OVERLAY`) and the native safety
/// control panel lazily on first use, preserving the current source label and without spawning
/// any desktop threads if they were never started. Safe to call repeatedly.
pub fn ensure_started() {
    let g = global();
    if g.runtime_started
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        start_runtime_inner();
    }
}

fn start_runtime() {
    global().runtime_started.store(true, Ordering::Release);
    start_runtime_inner();
}

fn start_runtime_inner() {
    let overlay_off = env_disables_overlay();
    let g = global();
    g.enabled.store(!overlay_off, Ordering::Relaxed);
    // Safety controls are independent from the decorative overlay and ignore JUMP_OVERLAY.
    ensure_control_thread();
    if !overlay_off {
        let _ = send_raw(Cmd::Enable);
    }
}

/// Hides only the decorative activity overlay (borders, labels, action log and cursor).
/// The native safety control panel can never be hidden through this API.
pub fn disable() {
    let g = global();
    g.enabled.store(false, Ordering::Relaxed);
    let _ = send_existing(Cmd::Disable);
}

pub fn is_enabled() -> bool {
    global().enabled.load(Ordering::Relaxed)
}

/// True once `enable` or `ensure_started` has started the overlay/control runtime.
pub fn is_started() -> bool {
    global().runtime_started.load(Ordering::Acquire)
}

/// Changes the source label (e.g. when receiving `clientInfo` from the MCP client).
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
    if started && g.enabled.load(Ordering::Relaxed) {
        let _ = send_existing(Cmd::Source(name));
    }
    // The control panel thread polls the shared source and updates its own label.
}

fn send(cmd: Cmd) -> bool {
    let g = global();
    if !g.enabled.load(Ordering::Relaxed) {
        return false;
    }
    send_raw(cmd)
}

fn send_existing(cmd: Cmd) -> bool {
    let g = global();
    let guard = lock(&g.tx);
    guard
        .as_ref()
        .map(|tx| tx.send(cmd).is_ok())
        .unwrap_or(false)
}

fn send_raw(cmd: Cmd) -> bool {
    let g = global();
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

/// Marks the start of an `execute` run (keeps the overlay visible while it lasts).
pub fn begin_activity() {
    let _ = send(Cmd::Begin);
}

/// Marks the end of a run; the overlay stays visible during the grace period.
pub fn end_activity() {
    let _ = send(Cmd::End);
}

/// Records an action for the on-screen log (the last 3 are shown).
/// Action text is sanitized and redacted here too, so sensitive input values are never logged.
pub fn record_action(text: impl Into<String>) {
    let raw: String = text.into();
    let text = redact_action_text(&raw);
    if text.trim().is_empty() {
        return;
    }
    let _ = send(Cmd::Action(text));
}

/// Shows the sky-blue cursor in physical screen coordinates; `pulse` draws a ripple (clicks).
pub fn show_cursor(x: i32, y: i32, pulse: bool) {
    let _ = send(Cmd::Cursor { x, y, pulse });
}

/// Limits the overlay's blue outline to a physical screen region (captured area of interest).
/// With `None`, the outline is drawn around all monitors.
pub fn set_focus_region(rect: Option<Rect>) {
    let _ = send(Cmd::FocusRegion(rect));
}

// ---------------------------------------------------------------------------
// Overlay thread state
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

/// Active region of interest, relative to the virtual desktop origin.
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
    /// If Some, the blue outline and label are drawn only around this region.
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
            Cmd::Enable => {
                self.disabled = false;
                self.dirty = true;
            }
            Cmd::Begin => {
                self.busy = self.busy.saturating_add(1);
                // Each execute starts with the outline on all monitors; a window/region capture
                // reduces it to that area of interest.
                self.focus = None;
                self.touch(now);
            }
            Cmd::End => {
                self.busy = self.busy.saturating_sub(1);
                self.lease_until = now + self.grace;
                self.dirty = true;
            }
            Cmd::Action(text) => {
                let clean = redact_action_text(&text);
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

    // Ensures the border does not fall outside the virtual desktop.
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
        // If the class already exists (retry), RegisterClassExW fails and is ignored.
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
        // Exclude the overlay from screen captures (including those from JUMP).
        // JUMP_OVERLAY_SHOW_IN_CAPTURE=1 disables this only for visual debugging.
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
        // tiny-skia delivers premultiplied RGBA; UpdateLayeredWindow expects premultiplied BGRA.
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
// Policy, status, and redaction helpers
// ---------------------------------------------------------------------------

const CONSERVATIVE_PROFILE: &str = "observe";
const REPORTED_CLIENT_NOTE: &str = "reported by client, not verified";

fn reported_identity_label(source: &str) -> String {
    let clean = sanitize_one_line(source, 40);
    let name = if clean.is_empty() { "JUMP" } else { clean.as_str() };
    format!("{name} is controlling your PC ({REPORTED_CLIENT_NOTE})")
}

fn reported_client_line(source: &str) -> String {
    let clean = sanitize_one_line(source, 48);
    let name = if clean.is_empty() { "JUMP" } else { clean.as_str() };
    format!("Client ({REPORTED_CLIENT_NOTE}): {name}")
}

/// Effective `JUMP_PROFILE` shown on screen, matching the trusted launcher policy names:
/// `observe`, `supervised`, `autonomous`. Missing, empty, unknown, or malformed values fall back
/// to the conservative `observe` profile so the UI never overstates permissions.
fn effective_profile_from(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return CONSERVATIVE_PROFILE.to_string();
    };
    let normalized = raw.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "supervised" => "supervised".to_string(),
        "autonomous" => "autonomous".to_string(),
        "observe" => CONSERVATIVE_PROFILE.to_string(),
        _ => CONSERVATIVE_PROFILE.to_string(),
    }
}

fn effective_profile() -> String {
    let raw = std::env::var("JUMP_PROFILE").ok();
    effective_profile_from(raw.as_deref())
}

fn elevation_text(elevated: bool) -> &'static str {
    if elevated {
        "Administrator (elevated)"
    } else {
        "Standard user (not elevated)"
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn contains_word(haystack_lower: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut start = 0usize;
    while let Some(pos) = haystack_lower[start..].find(needle) {
        let i = start + pos;
        let before_ok = haystack_lower[..i]
            .chars()
            .next_back()
            .map_or(true, |c| !c.is_ascii_alphanumeric());
        let after = i + needle.len();
        let after_ok = haystack_lower[after..]
            .chars()
            .next()
            .map_or(true, |c| !c.is_ascii_alphanumeric());
        if before_ok && after_ok {
            return true;
        }
        start = i + 1;
    }
    false
}

/// True only for the safe structured shapes emitted by the host, such as `Type 12 chars` or
/// `UIA type 7 chars into "Password"`; any quoted payload, assignment, or extra token is rejected.
fn safe_volume_description(clean: &str, lower: &str) -> bool {
    let mut prefix = clean;
    let mut suffix = "";
    if let Some(idx) = lower.find(" into ") {
        prefix = &clean[..idx];
        suffix = clean[idx + " into ".len()..].trim();
    } else if lower.contains(" into") || lower.contains(':') || lower.contains('=') {
        return false;
    }
    if prefix.is_empty()
        || prefix.contains('"')
        || prefix.contains('\'')
        || prefix.contains('`')
        || prefix.contains('=')
        || prefix.contains(':')
    {
        return false;
    }
    let tokens: Vec<&str> = prefix.split_whitespace().collect();
    if tokens.len() < 3 {
        return false;
    }
    let unit = tokens[tokens.len() - 1].to_ascii_lowercase();
    if !matches!(unit.as_str(), "char" | "chars" | "character" | "characters") {
        return false;
    }
    let count = tokens[tokens.len() - 2];
    if count.is_empty() || !count.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let verb_tokens: Vec<String> = tokens[..tokens.len() - 2]
        .iter()
        .map(|t| t.to_ascii_lowercase())
        .collect();
    const ALLOWED_VERBS: &[&str] = &[
        "uia", "jump", "clipboard", "type", "typed", "paste", "pasted", "value", "text",
        "input", "read",
    ];
    if !verb_tokens
        .iter()
        .all(|token| ALLOWED_VERBS.contains(&token.as_str()))
    {
        return false;
    }
    if !verb_tokens.iter().any(|token| {
        matches!(
            token.as_str(),
            "type" | "typed" | "paste" | "pasted" | "value" | "text" | "input" | "read"
        )
    }) {
        return false;
    }
    if suffix.is_empty() {
        return true;
    }
    let suffix_chars: Vec<char> = suffix.chars().collect();
    if !(3..=64).contains(&suffix_chars.len()) {
        return false;
    }
    if suffix_chars.first() != Some(&'"') || suffix_chars.last() != Some(&'"') {
        return false;
    }
    let inner: String = suffix_chars[1..suffix_chars.len() - 1].iter().collect();
    !inner.is_empty() && !inner.contains('"') && !inner.contains('=') && !inner.contains(':')
}

/// Defense-in-depth redaction for overlay log lines. Sensitive-looking actions without an
/// explicit safe character-count shape are replaced entirely so values are never displayed.
fn redact_action_text(text: &str) -> String {
    let clean = sanitize_one_line(text, 140);
    if clean.is_empty() {
        return clean;
    }
    let lower = clean.to_ascii_lowercase();
    let sensitive_words = [
        "type",
        "typed",
        "typing",
        "setvalue",
        "set",
        "paste",
        "pasted",
        "clipboard",
        "keyboard",
        "password",
        "passcode",
        "passwd",
        "secret",
        "token",
        "credential",
        "entered",
        "wrote",
        "write",
        "value",
        "input",
        "filled",
        "fill",
        "keystroke",
    ];
    let mentions_sensitive = sensitive_words
        .iter()
        .any(|word| contains_word(&lower, word));
    if mentions_sensitive && !safe_volume_description(&clean, &lower) {
        return "Sensitive input redacted".to_string();
    }
    clean
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlStatusClass {
    Running,
    Paused,
    Emergency,
    Unknown,
}

/// Classifies the shared control status string conservatively for button availability.
fn classify_status(status: &str, cancelled: bool) -> ControlStatusClass {
    if cancelled {
        return ControlStatusClass::Emergency;
    }
    let lower = status.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return ControlStatusClass::Unknown;
    }
    const EMERGENCY_WORDS: &[&str] = &[
        "emergency",
        "e-stop",
        "estop",
        "stop",
        "stopped",
        "stopping",
        "halt",
        "halted",
        "cancel",
        "cancelled",
        "canceled",
        "rearm",
        "reactivate",
        "reactivation",
        "shutdown",
    ];
    if EMERGENCY_WORDS
        .iter()
        .any(|word| contains_word(&lower, word))
    {
        return ControlStatusClass::Emergency;
    }
    const PAUSED_WORDS: &[&str] = &[
        "pause",
        "paused",
        "takeover",
        "suspend",
        "suspended",
        "holding",
        "hold",
        "blocked",
        "awaiting-continue",
        "waiting-for-continue",
        "awaiting continue",
        "waiting for continue",
    ];
    if PAUSED_WORDS.iter().any(|word| contains_word(&lower, word)) {
        return ControlStatusClass::Paused;
    }
    const RUNNING_WORDS: &[&str] = &[
        "running",
        "active",
        "idle",
        "ready",
        "normal",
        "armed",
        "executing",
        "resumed",
        "reactivated",
        "enabled",
        "ok",
        "clear",
    ];
    if RUNNING_WORDS
        .iter()
        .any(|word| contains_word(&lower, word))
    {
        return ControlStatusClass::Running;
    }
    ControlStatusClass::Unknown
}

fn status_display_text(status: &str, class: ControlStatusClass) -> String {
    let clean = sanitize_one_line(status, 140);
    let base = if clean.is_empty() {
        "Status: (none reported)".to_string()
    } else {
        format!("Status: {clean}")
    };
    let full = match class {
        ControlStatusClass::Emergency => {
            format!("EMERGENCY STOP — automation suspended; click Reactivate manually. {base}")
        }
        ControlStatusClass::Paused => {
            format!("PAUSED — automation blocked; click Continue to resume. {base}")
        }
        ControlStatusClass::Running | ControlStatusClass::Unknown => base,
    };
    truncate_chars(&full, 88)
}

// ---------------------------------------------------------------------------
// Native Windows on-screen controls
// ---------------------------------------------------------------------------

const CLIENT_LABEL_ID: u32 = 101;
const STATUS_LABEL_ID: u32 = 102;
const META_LABEL_ID: u32 = 103;
const BTN_PAUSE_ID: u32 = 201;
const BTN_CONTINUE_ID: u32 = 202;
const BTN_EMERGENCY_ID: u32 = 203;
const BTN_REARM_ID: u32 = 204;

static PENDING_CLICKS: OnceLock<Mutex<VecDeque<u32>>> = OnceLock::new();

fn pending_clicks() -> &'static Mutex<VecDeque<u32>> {
    PENDING_CLICKS.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn ensure_control_thread() {
    let g = global();
    if g.controls_started
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let spawned = thread::Builder::new()
        .name("jump-controls".to_string())
        .spawn(control_thread_main);
    if spawned.is_err() {
        g.controls_started.store(false, Ordering::Release);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ControlLayout {
    width: i32,
    height: i32,
    pad: i32,
    label_x: i32,
    label_w: i32,
    label_h: i32,
    client_y: i32,
    status_y: i32,
    meta_y: i32,
    buttons_y: i32,
    button_h: i32,
    button_x: [i32; 4],
    button_w: [i32; 4],
}

fn control_layout(scale: f32) -> ControlLayout {
    let s = if scale.is_finite() {
        scale.clamp(1.0, 2.5)
    } else {
        1.0
    };
    let px = |v: f32| -> i32 { (v * s).round() as i32 };
    let width = px(600.0).max(1);
    let pad = px(12.0);
    let label_x = pad;
    let label_w = (width - pad * 2).max(1);
    let label_h = px(20.0);
    let client_y = pad;
    let status_y = client_y + label_h;
    let meta_y = status_y + label_h;
    let buttons_y = meta_y + label_h + px(8.0);
    let button_h = px(36.0);
    let height = buttons_y + button_h + pad;
    let gap = px(8.0);
    let widths = [px(96.0), px(96.0), px(148.0), px(200.0)];
    let total_buttons = widths[0] + widths[1] + widths[2] + widths[3] + gap * 3;
    let mut x = pad + ((label_w - total_buttons).max(0) / 2);
    let mut button_x = [0i32; 4];
    let mut button_w = [0i32; 4];
    for i in 0..4 {
        button_x[i] = x;
        button_w[i] = widths[i].max(1);
        x += button_w[i] + gap;
    }
    ControlLayout {
        width,
        height,
        pad,
        label_x,
        label_w,
        label_h,
        client_y,
        status_y,
        meta_y,
        buttons_y,
        button_h,
        button_x,
        button_w,
    }
}

fn panel_position(
    work_x: i32,
    work_y: i32,
    work_w: i32,
    work_h: i32,
    panel_w: i32,
    panel_h: i32,
    margin: i32,
) -> (i32, i32) {
    let max_x = work_x + work_w - panel_w - margin;
    let max_y = work_y + work_h - panel_h - margin;
    let x = max_x.max(work_x + margin);
    let y = max_y.max(work_y + margin);
    (x, y)
}

fn control_button_states(class: ControlStatusClass) -> [bool; 4] {
    match class {
        ControlStatusClass::Running => [true, false, true, false],
        ControlStatusClass::Paused => [false, true, true, false],
        ControlStatusClass::Emergency => [false, false, true, true],
        ControlStatusClass::Unknown => [true, true, true, true],
    }
}

unsafe extern "system" fn control_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as u32;
            let code = ((wparam.0 >> 16) & 0xFFFF) as u32;
            if code == BN_CLICKED
                && (BTN_PAUSE_ID..=BTN_REARM_ID).contains(&id)
            {
                lock(pending_clicks()).push_back(id);
            }
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_CLOSE => LRESULT(0),
        WM_SYSCOMMAND => {
            if (wparam.0 as u32 & 0xFFF0) == SC_CLOSE {
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_CTLCOLORSTATIC => {
            let hdc = HDC(wparam.0 as *mut c_void);
            unsafe {
                let _ = SetBkMode(hdc, TRANSPARENT);
                let _ = SetTextColor(hdc, COLORREF(0x0020_2020));
            }
            let brush = unsafe { GetSysColorBrush(COLOR_BTNFACE) };
            LRESULT(brush.0 as isize)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn create_control_child(
    parent: HWND,
    class: PCWSTR,
    text: PCWSTR,
    style: WINDOW_STYLE,
    id: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    hinst: HINSTANCE,
    font: HGDIOBJ,
) -> Option<HWND> {
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            text,
            style,
            x,
            y,
            w,
            h,
            Some(parent),
            Some(HMENU(id as usize as *mut c_void)),
            Some(hinst),
            None,
        )
    }
    .ok()?;
    if hwnd.0.is_null() {
        return None;
    }
    unsafe {
        let _ = SendMessageW(
            hwnd,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
    }
    Some(hwnd)
}

fn wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn set_label_text(hwnd: HWND, cache: &mut Option<String>, text: &str) {
    if cache.as_deref() == Some(text) {
        return;
    }
    let wide = wide_null(text);
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(wide.as_ptr()));
    }
    *cache = Some(text.to_string());
}

fn is_process_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut TOKEN_ELEVATION as *mut c_void),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

struct ControlPanel {
    hwnd: HWND,
    client_label: HWND,
    status_label: HWND,
    meta_label: HWND,
    buttons: [HWND; 4],
    cached_client: Option<String>,
    cached_status: Option<String>,
    cached_meta: Option<String>,
    cached_enabled: [Option<bool>; 4],
    elevated: bool,
    last_topmost: Instant,
}

impl ControlPanel {
    fn create() -> Option<Self> {
        ensure_dpi_awareness();
        let monitors = display::list_monitors().unwrap_or_default();
        let (work, scale) = match display::primary_monitor(&monitors) {
            Some(monitor) => (
                monitor.work,
                (monitor.scale as f32).clamp(1.0, 2.5),
            ),
            None => (display::virtual_screen(), 1.0f32),
        };
        let layout = control_layout(scale);
        let margin = (12.0 * scale).round() as i32;
        let (x, y) = panel_position(
            work.x,
            work.y,
            work.width,
            work.height,
            layout.width,
            layout.height,
            margin,
        );

        unsafe {
            let module = GetModuleHandleW(None).ok()?;
            let hinst = HINSTANCE(module.0);
            let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: Default::default(),
                lpfnWndProc: Some(control_wndproc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: Default::default(),
                hCursor: cursor,
                hbrBackground: GetSysColorBrush(COLOR_BTNFACE),
                lpszMenuName: PCWSTR::null(),
                lpszClassName: w!("JumpControlWindow"),
                hIconSm: Default::default(),
            };
            let _ = RegisterClassExW(&wc);

            let ex_style = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST;
            let hwnd = match CreateWindowExW(
                ex_style,
                w!("JumpControlWindow"),
                w!("JUMP controls"),
                WS_POPUP | WS_BORDER,
                x,
                y,
                layout.width,
                layout.height,
                None,
                None,
                Some(hinst),
                None,
            ) {
                Ok(hwnd) if !hwnd.0.is_null() => hwnd,
                _ => return None,
            };

            // The safety controls must never leak into DXGI/GDI screenshot captures.
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);

            let font = GetStockObject(DEFAULT_GUI_FONT);
            let label_style = WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0);
            let push_style =
                WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | BS_PUSHBUTTON as u32);
            let emergency_style =
                WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | BS_DEFPUSHBUTTON as u32);

            let children = (|| -> Option<(HWND, HWND, HWND, [HWND; 4])> {
                let client_label = create_control_child(
                    hwnd,
                    w!("STATIC"),
                    w!(""),
                    label_style,
                    CLIENT_LABEL_ID,
                    layout.label_x,
                    layout.client_y,
                    layout.label_w,
                    layout.label_h,
                    hinst,
                    font,
                )?;
                let status_label = create_control_child(
                    hwnd,
                    w!("STATIC"),
                    w!(""),
                    label_style,
                    STATUS_LABEL_ID,
                    layout.label_x,
                    layout.status_y,
                    layout.label_w,
                    layout.label_h,
                    hinst,
                    font,
                )?;
                let meta_label = create_control_child(
                    hwnd,
                    w!("STATIC"),
                    w!(""),
                    label_style,
                    META_LABEL_ID,
                    layout.label_x,
                    layout.meta_y,
                    layout.label_w,
                    layout.label_h,
                    hinst,
                    font,
                )?;
                let buttons = [
                    create_control_child(
                        hwnd,
                        w!("BUTTON"),
                        w!("Pause"),
                        push_style,
                        BTN_PAUSE_ID,
                        layout.button_x[0],
                        layout.buttons_y,
                        layout.button_w[0],
                        layout.button_h,
                        hinst,
                        font,
                    )?,
                    create_control_child(
                        hwnd,
                        w!("BUTTON"),
                        w!("Continue"),
                        push_style,
                        BTN_CONTINUE_ID,
                        layout.button_x[1],
                        layout.buttons_y,
                        layout.button_w[1],
                        layout.button_h,
                        hinst,
                        font,
                    )?,
                    create_control_child(
                        hwnd,
                        w!("BUTTON"),
                        w!("Emergency stop"),
                        emergency_style,
                        BTN_EMERGENCY_ID,
                        layout.button_x[2],
                        layout.buttons_y,
                        layout.button_w[2],
                        layout.button_h,
                        hinst,
                        font,
                    )?,
                    create_control_child(
                        hwnd,
                        w!("BUTTON"),
                        w!("Reactivate manually"),
                        push_style,
                        BTN_REARM_ID,
                        layout.button_x[3],
                        layout.buttons_y,
                        layout.button_w[3],
                        layout.button_h,
                        hinst,
                        font,
                    )?,
                ];
                Some((client_label, status_label, meta_label, buttons))
            })();

            let Some((client_label, status_label, meta_label, buttons)) = children else {
                let _ = DestroyWindow(hwnd);
                return None;
            };

            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );

            let mut panel = Self {
                hwnd,
                client_label,
                status_label,
                meta_label,
                buttons,
                cached_client: None,
                cached_status: None,
                cached_meta: None,
                cached_enabled: [None; 4],
                elevated: is_process_elevated(),
                last_topmost: Instant::now(),
            };
            panel.refresh();
            Some(panel)
        }
    }

    fn refresh(&mut self) {
        let source = lock(&global().source).clone();
        let status_raw = crate::control::status();
        let cancelled = crate::control::cancelled();
        let class = classify_status(&status_raw, cancelled);

        let client_text = truncate_chars(&reported_client_line(&source), 86);
        let status_text = status_display_text(&status_raw, class);
        let meta_text = truncate_chars(
            &format!(
                "Elevation: {}   |   Profile (JUMP_PROFILE): {}",
                elevation_text(self.elevated),
                effective_profile()
            ),
            86,
        );

        unsafe {
            set_label_text(self.client_label, &mut self.cached_client, &client_text);
            set_label_text(self.status_label, &mut self.cached_status, &status_text);
            set_label_text(self.meta_label, &mut self.cached_meta, &meta_text);
        }

        let states = control_button_states(class);
        for (i, state) in states.into_iter().enumerate() {
            if self.cached_enabled[i] != Some(state) {
                unsafe {
                    let _ = EnableWindow(self.buttons[i], state);
                }
                self.cached_enabled[i] = Some(state);
            }
        }

        let now = Instant::now();
        if now.saturating_duration_since(self.last_topmost) >= Duration::from_millis(1000) {
            self.assert_topmost();
            self.last_topmost = now;
        }
    }

    fn assert_topmost(&self) {
        unsafe {
            let _ = SetWindowDisplayAffinity(self.hwnd, WDA_EXCLUDEFROMCAPTURE);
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
}

impl Drop for ControlPanel {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

fn apply_control_click(id: u32) {
    match id {
        BTN_PAUSE_ID => crate::control::pause(),
        BTN_CONTINUE_ID => crate::control::resume(),
        BTN_EMERGENCY_ID => crate::control::emergency(),
        BTN_REARM_ID => crate::control::rearm(),
        _ => {}
    }
}

fn control_thread_main() {
    let mut panel: Option<ControlPanel> = None;
    let mut last_poll = Instant::now();
    let mut force_poll = true;
    loop {
        pump_messages();
        let clicks: Vec<u32> = {
            let mut queued = lock(pending_clicks());
            queued.drain(..).collect()
        };
        if !clicks.is_empty() {
            if clicks.contains(&BTN_EMERGENCY_ID) {
                // Emergency stop always wins over any other click in the same batch.
                crate::control::emergency();
            } else {
                for id in clicks {
                    apply_control_click(id);
                }
            }
            force_poll = true;
        }

        if panel.is_none() {
            panel = ControlPanel::create();
            if panel.is_none() {
                thread::sleep(Duration::from_millis(500));
                continue;
            }
            force_poll = true;
        }

        let now = Instant::now();
        if force_poll || now.saturating_duration_since(last_poll) >= Duration::from_millis(80) {
            if let Some(panel) = panel.as_mut() {
                panel.refresh();
            }
            last_poll = now;
            force_poll = false;
        }
        pump_messages();
        thread::sleep(Duration::from_millis(25));
    }
}

// ---------------------------------------------------------------------------
// Fonts and text (ab_glyph)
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

/// Draws antialiased text directly onto the premultiplied RGBA pixmap.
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
// Drawing (tiny-skia)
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
    // Classic arrow pointing up-left; the tip lands exactly at (tip_x, tip_y).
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
    let label = reported_identity_label(source);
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
    let label = reported_identity_label(source);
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
        // --- Area of interest: the blue outline and label surround ONLY the captured region ---
        let s = monitor_scale_at(win, r.x + r.w / 2.0, r.y + r.h / 2.0);
        draw_outline(pix, r.x, r.y, r.w, r.h, s);
        let (pill_w, pill_h, ..) = pill_info(bold, source, s);
        let vw = win.width as f32;
        let vh = win.height as f32;
        let pill_x = (r.x + (r.w - pill_w) / 2.0).clamp(6.0, (vw - pill_w - 6.0).max(6.0));
        // Label inside the region, hugging the top edge (as on monitors).
        // If the region is too small, it is placed above or below it.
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
        // --- No area of interest: outline and label on all monitors ---
        for m in &win.monitors {
            let s = m.scale;
            draw_outline(pix, m.x as f32, m.y as f32, m.w as f32, m.h as f32, s);
            let (pill_w, ..) = pill_info(bold, source, s);
            let pill_x = m.x as f32 + (m.w as f32 - pill_w) / 2.0;
            let pill_y = m.y as f32 + 14.0 * s;
            draw_pill(pix, bold, source, pill_x, pill_y, s);
        }
    }

    // --- Recent actions panel: primary monitor top-center; if the area of interest
    // would cover it, it moves to bottom-center. ---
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

    // --- Click ripples ---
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

    // --- Sky-blue cursor ---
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
    let title = "RECENT ACTIONS";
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
                "No actions yet",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reported_client_identity_is_labeled_unverified() {
        let label = reported_identity_label("OpenCode");
        assert!(label.contains("OpenCode"));
        assert!(label.contains("reported by client"));
        assert!(label.contains("not verified"));

        let panel_line = reported_client_line("OpenCode");
        assert!(panel_line.contains("OpenCode"));
        assert!(panel_line.contains("reported by client"));
        assert!(panel_line.contains("not verified"));
    }

    #[test]
    fn friendly_source_sanitizes_client_input() {
        assert_eq!(friendly_source_name("opencode"), "OpenCode");
        assert_eq!(friendly_source_name("  "), "JUMP");
        let odd = friendly_source_name("Evil\nClient\tName");
        assert!(!odd.contains('\n'));
        assert!(!odd.contains('\t'));
        assert_eq!(friendly_source_name(&"x".repeat(100)).chars().count(), 28);
        assert_eq!(reported_identity_label("Evil\r\nName").matches('\n').count(), 0);
    }

    #[test]
    fn profile_falls_back_to_conservative_observe() {
        assert_eq!(effective_profile_from(None), "observe");
        assert_eq!(effective_profile_from(Some("")), "observe");
        assert_eq!(effective_profile_from(Some("   ")), "observe");
        assert_eq!(effective_profile_from(Some("bogus-profile")), "observe");
        assert_eq!(effective_profile_from(Some("trusted")), "observe");
        assert_eq!(effective_profile_from(Some("  OBSERVE ")), "observe");
        assert_eq!(effective_profile_from(Some("Supervised")), "supervised");
        assert_eq!(effective_profile_from(Some("autonomous")), "autonomous");
    }

    #[test]
    fn action_log_redacts_values_and_keeps_safe_shapes() {
        let redacted = redact_action_text("Type \"hunter2\" into the password field");
        assert_eq!(redacted, "Sensitive input redacted");
        assert!(!redacted.contains("hunter2"));

        assert_eq!(
            redact_action_text("uia.setValue(\"Password\", \"s3cret\")"),
            "Sensitive input redacted"
        );
        assert_eq!(
            redact_action_text("password=hunter2"),
            "Sensitive input redacted"
        );
        assert_eq!(
            redact_action_text("Clipboard content: secret"),
            "Sensitive input redacted"
        );
        assert_eq!(
            redact_action_text("Type\nsecret\t5 chars"),
            "Sensitive input redacted"
        );
        assert!(!redact_action_text("Type hunter2 5 chars").contains("hunter2"));

        assert_eq!(redact_action_text("Type 12 chars"), "Type 12 chars");
        assert_eq!(
            redact_action_text("UIA type 7 chars into \"Password\""),
            "UIA type 7 chars into \"Password\""
        );
        assert_eq!(
            redact_action_text("Clipboard read 100 chars"),
            "Clipboard read 100 chars"
        );
        assert_eq!(redact_action_text("Click \"Save\""), "Click \"Save\"");
        assert_eq!(redact_action_text("Launch notepad"), "Launch notepad");
    }

    #[test]
    fn status_classification_and_button_states() {
        assert_eq!(
            classify_status("paused", false),
            ControlStatusClass::Paused
        );
        assert_eq!(
            classify_status("User takeover: waiting for continue", false),
            ControlStatusClass::Paused
        );
        assert_eq!(
            classify_status("emergency_stop", false),
            ControlStatusClass::Emergency
        );
        assert_eq!(
            classify_status("stopped awaiting manual reactivate", false),
            ControlStatusClass::Emergency
        );
        // Cancellation always maps to emergency even if status text is stale.
        assert_eq!(
            classify_status("running", true),
            ControlStatusClass::Emergency
        );
        assert_eq!(
            classify_status("running", false),
            ControlStatusClass::Running
        );
        assert_eq!(
            classify_status("something-new", false),
            ControlStatusClass::Unknown
        );

        let paused = control_button_states(ControlStatusClass::Paused);
        assert_eq!(paused, [false, true, true, false]);
        let emergency = control_button_states(ControlStatusClass::Emergency);
        assert_eq!(emergency, [false, false, true, true]);
        assert!(emergency[2], "emergency stop must always stay enabled");
        let running = control_button_states(ControlStatusClass::Running);
        assert!(running[0] && running[2] && !running[1] && !running[3]);
        assert_eq!(
            control_button_states(ControlStatusClass::Unknown),
            [true, true, true, true]
        );
    }

    #[test]
    fn status_display_keeps_emergency_guidance() {
        let emergency = status_display_text("emergency", ControlStatusClass::Emergency);
        assert!(emergency.contains("EMERGENCY STOP"));
        assert!(emergency.contains("Reactivate manually"));
        let paused = status_display_text("paused by user", ControlStatusClass::Paused);
        assert!(paused.contains("PAUSED"));
        assert!(paused.contains("Continue"));
        let long = status_display_text(&"x".repeat(300), ControlStatusClass::Running);
        assert!(long.chars().count() <= 88);
        assert!(!long.contains('\n'));
    }

    #[test]
    fn control_layout_stays_inside_panel() {
        for scale in [0.5f32, 1.0, 1.25, 1.5, 2.0, 2.5, 4.0] {
            let layout = control_layout(scale);
            assert!(layout.width > 0 && layout.height > 0);
            assert!(layout.pad > 0);
            assert!(layout.client_y < layout.status_y);
            assert!(layout.status_y < layout.meta_y);
            assert!(layout.meta_y < layout.buttons_y);
            assert!(layout.buttons_y + layout.button_h <= layout.height);
            for i in 0..4 {
                assert!(layout.button_w[i] > 0);
                assert!(layout.button_x[i] >= layout.pad);
                assert!(
                    layout.button_x[i] + layout.button_w[i]
                        <= layout.width - layout.pad
                );
                if i > 0 {
                    assert!(
                        layout.button_x[i - 1] + layout.button_w[i - 1]
                            < layout.button_x[i]
                    );
                }
            }
        }
        let center = control_layout(1.0);
        assert_eq!(center.width, 600);
    }

    #[test]
    fn panel_position_is_clamped_to_work_area() {
        let (x, y) = panel_position(0, 0, 1920, 1040, 600, 128, 12);
        assert_eq!((x, y), (1308, 900));
        let (x, y) = panel_position(-1920, 0, 1920, 1040, 600, 128, 12);
        assert_eq!((x, y), (-612, 900));
        // Tiny work area: top-left margin wins instead of producing negative offsets.
        let (x, y) = panel_position(0, 0, 300, 100, 600, 128, 12);
        assert_eq!((x, y), (12, 12));
    }

    #[test]
    fn one_line_sanitizer_collapses_and_truncates() {
        assert_eq!(sanitize_one_line("  a \n\t b  ", 20), "a b");
        let long = sanitize_one_line(&"abcdef".repeat(10), 10);
        assert_eq!(long.chars().count(), 10);
        assert!(long.ends_with('…'));
        assert_eq!(truncate_chars("short", 10), "short");
        assert_eq!(truncate_chars("abcdef", 4), "abc…");
    }
}
