//! Visual overlay for JUMP: indicates on screen that an AI is controlling the PC.
//!
//! - Blue border around all monitors.
//! - Label "<Source app> is controlling your PC (reported by client, not verified)".
//! - Optional compact panel with the last 3 actions (hidden by default; set
//!   `JUMP_OVERLAY_SHOW_ACTIONS=1`/`true`/`yes`/`on` to show it), with input values redacted.
//! - Sky-blue cursor + ripples when sending clicks.
//! - Pause / Continue / Emergency stop / Reactivate manually buttons drawn in that same panel,
//!   visible only while a batch is active, an explicit `starting` hold is active, or a
//!   pause/emergency latch needs user action. When paused or in emergency stop the overlay stays
//!   visible (even if `JUMP_OVERLAY=0` or the activity grace period expired) so the user can
//!   always resume or reactivate manually. Explicit holds are cleared by emergency stop and
//!   released immediately by `done`.
//!
//! Implementation: the layer is a layered window (`WS_EX_LAYERED | WS_EX_NOACTIVATE |
//! WS_EX_TOOLWINDOW | WS_EX_TOPMOST`) covering the virtual desktop, drawn in software with
//! `tiny-skia` + `ab_glyph` and presented with `UpdateLayeredWindow`. It is excluded from captures
//! (`WDA_EXCLUDEFROMCAPTURE`) so the screenshots the model sees do not include the overlay.
//! `WM_NCHITTEST` passes mouse input through everywhere except the visible control buttons, which
//! are handled without activating the overlay window.

use std::collections::{HashSet, VecDeque};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWL_EXSTYLE,
    GetWindowLongPtrW, HWND_TOPMOST, IDC_ARROW, LoadCursorW, MA_NOACTIVATE, MSG, PM_REMOVE,
    PeekMessageW, RegisterClassExW, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_SHOWWINDOW, SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    ULW_ALPHA, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_NCHITTEST, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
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
    /// Explicit `starting`/`done` hold (keeps the overlay/controls visible between calls).
    SetHold(bool),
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
    /// Whether the activity overlay is allowed (JUMP_OVERLAY). While paused or in emergency stop
    /// the overlay is still shown so the user can click Continue / Reactivate manually.
    enabled: AtomicBool,
    source: Mutex<String>,
    tx: Mutex<Option<Sender<Cmd>>>,
    runtime_started: AtomicBool,
    /// Active explicit `starting` holds, keyed by holder id (per MCP connection/agent run).
    holds: Mutex<HashSet<u64>>,
}

static OVERLAY: OnceLock<OverlayGlobal> = OnceLock::new();
static NEXT_HOLDER_ID: AtomicU64 = AtomicU64::new(1);

/// HWND of the overlay window (as isize, 0 when not created) so synthetic clicks can force
/// click-through immediately before injecting input.
static OVERLAY_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
/// Last synthetic (JUMP-injected) cursor position and time; hovering there must NOT arm the
/// overlay buttons, so JUMP's own clicks always pass through to the target application.
static SYNTHETIC_CURSOR: OnceLock<Mutex<Option<((i32, i32), Instant)>>> = OnceLock::new();

fn synthetic_cursor_slot() -> &'static Mutex<Option<((i32, i32), Instant)>> {
    SYNTHETIC_CURSOR.get_or_init(|| Mutex::new(None))
}

fn synthetic_cursor_recent(pos: (i32, i32)) -> bool {
    match *lock(synthetic_cursor_slot()) {
        Some((p, t)) if p == pos && t.elapsed() < Duration::from_millis(800) => true,
        _ => false,
    }
}

fn force_overlay_click_through_now() {
    let raw = OVERLAY_HWND.load(Ordering::Acquire);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut c_void);
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let flag = WS_EX_TRANSPARENT.0 as isize;
        if ex & flag == 0 {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | flag);
        }
    }
}

fn global() -> &'static OverlayGlobal {
    OVERLAY.get_or_init(|| OverlayGlobal {
        enabled: AtomicBool::new(false),
        source: Mutex::new("JUMP".to_string()),
        tx: Mutex::new(None),
        runtime_started: AtomicBool::new(false),
        holds: Mutex::new(HashSet::new()),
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

fn parse_true_flag(raw: Option<&str>) -> bool {
    matches!(
        raw.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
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

/// The recent-actions log is hidden by default; opt in explicitly with
/// `JUMP_OVERLAY_SHOW_ACTIONS=1`/`true`/`yes`/`on`.
fn env_shows_actions() -> bool {
    parse_true_flag(std::env::var("JUMP_OVERLAY_SHOW_ACTIONS").ok().as_deref())
}

/// Enables the activity overlay indicating the source application (e.g. "OpenCode"), including
/// the integrated Pause / Continue / Emergency stop / Reactivate manually controls.
/// `JUMP_OVERLAY=0` hides the idle/running overlay; a paused or emergency-stopped control state
/// still shows the overlay so the user can resume or reactivate manually.
pub fn enable(source: &str) {
    let g = global();
    *lock(&g.source) = friendly_source_name(source);
    start_runtime();
}

/// Starts the overlay thread lazily on first desktop use, preserving the current source label and
/// without spawning any desktop threads if they were never started. Safe to call repeatedly.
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
    if overlay_off {
        let _ = send_raw(Cmd::Disable);
    } else {
        let _ = send_raw(Cmd::Enable);
    }
}

/// Hides the idle/running activity overlay (borders, labels, action log, cursor and controls).
/// A paused or emergency-stopped control state still forces the overlay visible so the user can
/// click Continue / Reactivate manually.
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
    if started {
        let _ = send_existing(Cmd::Source(name));
    }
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

/// Allocates a unique holder id for an explicit `starting`/`done` hold.
pub fn new_holder_id() -> u64 {
    NEXT_HOLDER_ID.fetch_add(1, Ordering::Relaxed)
}

/// Returns whether any explicit `starting` hold is currently registered.
pub fn holds_active() -> bool {
    !lock(&global().holds).is_empty()
}

/// Registers an explicit hold (from the `starting` lifecycle command). The overlay stays
/// visible and keeps its safety controls available between execute calls until the matching
/// [`end_hold`] (`done`) or until emergency stop clears all holds. Returns `false` without
/// latching when automation is suspended by emergency stop / a cancelled owner or when the
/// shared control state cannot be checked (fail closed).
pub fn begin_hold(holder: u64) -> bool {
    match crate::control::suspended() {
        Ok(false) => {}
        Ok(true) | Err(_) => {
            clear_explicit_holds();
            return false;
        }
    }
    ensure_started();
    // Keep the registry lock while queueing SetHold so concurrent begin/end/done calls
    // cannot deliver commands out of order (which could hide an active hold).
    let mut holds = lock(&global().holds);
    holds.insert(holder);
    let _ = send_existing(Cmd::SetHold(true));
    true
}

/// Releases one explicit hold. When the last hold is released while no execute batch is active,
/// the overlay hides immediately; active batches still keep it visible until they finish.
pub fn end_hold(holder: u64) {
    let mut holds = lock(&global().holds);
    if holds.remove(&holder) {
        let _ = send_existing(Cmd::SetHold(!holds.is_empty()));
    }
}

fn clear_explicit_holds() {
    let mut holds = lock(&global().holds);
    let had = !holds.is_empty();
    if had {
        holds.clear();
        let _ = send_existing(Cmd::SetHold(false));
    }
}

fn clear_explicit_holds_silently() -> bool {
    let mut holds = lock(&global().holds);
    let had = !holds.is_empty();
    holds.clear();
    had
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
    if pulse {
        // This is a JUMP-injected click: record its position and make the overlay click-through
        // synchronously so the click can never press JUMP's own Pause/Emergency buttons.
        *lock(synthetic_cursor_slot()) = Some(((x, y), Instant::now()));
        force_overlay_click_through_now();
    }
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
    /// True while an explicit `starting` hold is active (keeps overlay/controls visible between calls).
    hold: bool,
    /// Whether the recent-actions log is shown (opt-in via `JUMP_OVERLAY_SHOW_ACTIONS`).
    show_actions: bool,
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
    /// Last classified shared control state (drives button states and forced visibility).
    control_class: ControlStatusClass,
    /// Whether the integrated control buttons were visible on the last render.
    controls_visible: bool,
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
            hold: false,
            show_actions: env_shows_actions(),
            lease_until: Instant::now(),
            grace: Duration::from_millis(grace_ms),
            shown: false,
            dirty: true,
            disabled: false,
            cursor: None,
            ripples: Vec::new(),
            focus: None,
            last_topmost: Instant::now(),
            control_class: ControlStatusClass::Unknown,
            controls_visible: false,
        })
    }

    /// Enables mouse hit-testing on the overlay only while the cursor is over a visible control
    /// button; everywhere else WS_EX_TRANSPARENT makes the overlay fully click-through across
    /// processes. Re-evaluated on every loop tick (and quickly while controls are visible).
    /// Cursor positions from JUMP's own injected clicks never arm the buttons.
    fn update_cursor_hit(&mut self) {
        let pos = if self.shown && self.controls_visible {
            crate::capture::cursor_pos().ok()
        } else {
            None
        };
        let over_button = pos.map(|(x, y)| hit_test_control(x, y)).unwrap_or(false);
        let synthetic = pos.map(synthetic_cursor_recent).unwrap_or(false);
        let should_be_click_through = !(over_button && !synthetic);
        self.win.set_click_through(should_be_click_through);
    }

    /// Re-reads the shared control state so pause/emergency latches (even from another process or
    /// from the physical takeover hook) are reflected on screen and keep the overlay visible.
    fn refresh_control_state(&mut self) {
        let raw = crate::control::status();
        let cancelled = crate::control::cancelled();
        let class = classify_status(&raw, cancelled);
        if class == ControlStatusClass::Emergency {
            // Emergency stop overrides any explicit starting hold and releases all holders so the
            // overlay does not keep claiming control after manual reactivation. Clear the grace
            // lease too so the overlay hides promptly once the emergency is rearmed.
            let global_had_holds = clear_explicit_holds_silently();
            if self.hold || global_had_holds {
                self.hold = false;
                self.lease_until = Instant::now();
                self.dirty = true;
            }
        }
        if class != self.control_class {
            self.control_class = class;
            self.dirty = true;
        }
    }

    fn show_controls(&self) -> bool {
        shows_controls(
            self.busy,
            self.hold,
            matches!(
                self.control_class,
                ControlStatusClass::Paused | ControlStatusClass::Emergency
            ),
        )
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
            Cmd::SetHold(active) => {
                if self.hold != active {
                    self.hold = active;
                    self.dirty = true;
                }
                if active {
                    self.touch(now);
                } else if self.busy == 0 {
                    // `done` returns control promptly; an active execute batch still ends normally.
                    self.lease_until = now;
                    self.dirty = true;
                }
            }
            Cmd::Action(text) => {
                if self.show_actions {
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
                clear_hit_state();
                self.controls_visible = false;
                self.dirty = true;
            }
        }
    }

    fn run(mut self, rx: Receiver<Cmd>) {
        loop {
            let now = Instant::now();
            self.refresh_control_state();
            let visible = self.visible(now);
            let wait = if self.shown && self.animating(now) {
                Duration::from_millis(OVERLAY_TICK_MS)
            } else if self.shown && self.controls_visible {
                Duration::from_millis(30)
            } else if self.shown || visible {
                Duration::from_millis(60)
            } else {
                Duration::from_millis(200)
            };

            match rx.recv_timeout(wait) {
                Ok(cmd) => self.handle(cmd, now),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            while let Ok(cmd) = rx.try_recv() {
                self.handle(cmd, now);
            }

            self.refresh_control_state();
            self.prune_animation(Instant::now());
            self.sync_visibility(Instant::now());
            pump_messages();
            self.update_cursor_hit();
        }
    }

    fn visible(&self, now: Instant) -> bool {
        is_overlay_visible(
            self.disabled,
            self.busy,
            self.hold,
            matches!(
                self.control_class,
                ControlStatusClass::Paused | ControlStatusClass::Emergency
            ),
            now < self.lease_until,
        )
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
            clear_hit_state();
            self.controls_visible = false;
            self.shown = false;
            self.dirty = true;
        }
    }

    fn render(&mut self, now: Instant) {
        let show_controls = self.show_controls();
        let buttons = render_overlay(
            &mut self.pix,
            &self.win,
            &self.fonts,
            &self.source,
            &self.actions,
            self.focus,
            self.cursor,
            &self.ripples,
            now,
            show_controls,
            self.show_actions,
            self.control_class,
        );
        update_hit_state(self.win.origin, show_controls, &buttons);
        self.controls_visible = show_controls;
        self.win.present(&self.pix);
    }
}

// ---------------------------------------------------------------------------
// Ventana Win32 layered
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Integrated control buttons: hit-testing from the overlay window procedure
// ---------------------------------------------------------------------------

/// Button rectangle in overlay-pixmap coordinates (relative to the virtual desktop origin).
#[derive(Clone, Copy, Debug)]
struct ControlButtonHit {
    id: u32,
    enabled: bool,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

struct HitState {
    origin: (i32, i32),
    visible: bool,
    buttons: Vec<ControlButtonHit>,
}

static HIT_STATE: OnceLock<Mutex<HitState>> = OnceLock::new();

fn hit_state() -> &'static Mutex<HitState> {
    HIT_STATE.get_or_init(|| {
        Mutex::new(HitState {
            origin: (0, 0),
            visible: false,
            buttons: Vec::new(),
        })
    })
}

fn update_hit_state(origin: (i32, i32), visible: bool, buttons: &[ControlButtonHit]) {
    let mut st = lock(hit_state());
    st.origin = origin;
    st.visible = visible && !buttons.is_empty();
    st.buttons.clear();
    if st.visible {
        st.buttons.extend_from_slice(buttons);
    }
}

fn clear_hit_state() {
    let mut st = lock(hit_state());
    st.visible = false;
    st.buttons.clear();
}

/// True when the physical screen point lies over a visible JUMP control button. Used by both
/// `WM_NCHITTEST` (clickable area) and the control hooks (clicks on JUMP's own buttons must not
/// latch a physical-takeover pause).
pub fn hit_test_control(x: i32, y: i32) -> bool {
    let st = lock(hit_state());
    if !st.visible {
        return false;
    }
    let lx = x - st.origin.0;
    let ly = y - st.origin.1;
    st.buttons.iter().any(|b| {
        (lx as f32) >= b.x
            && (lx as f32) < b.x + b.w
            && (ly as f32) >= b.y
            && (ly as f32) < b.y + b.h
    })
}

fn button_at_screen(x: i32, y: i32) -> Option<ControlButtonHit> {
    let st = lock(hit_state());
    if !st.visible {
        return None;
    }
    let lx = x - st.origin.0;
    let ly = y - st.origin.1;
    st.buttons
        .iter()
        .find(|b| {
            (lx as f32) >= b.x
                && (lx as f32) < b.x + b.w
                && (ly as f32) >= b.y
                && (ly as f32) < b.y + b.h
        })
        .copied()
}

fn lparam_xy(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xFFFF) as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
    (x, y)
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

unsafe extern "system" fn overlay_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        // Only the visible control buttons are clickable; every other pixel (outline, pill,
        // action log, cursor ripples, transparent background) passes mouse input through.
        WM_NCHITTEST => {
            let (x, y) = lparam_xy(lparam);
            if hit_test_control(x, y) {
                LRESULT(1) // HTCLIENT
            } else {
                LRESULT(-1) // HTTRANSPARENT
            }
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONDOWN => {
            let (x, y) = lparam_xy(lparam);
            if let Some(btn) = button_at_screen(x, y) {
                if btn.enabled {
                    apply_control_click(btn.id);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => LRESULT(0),
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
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
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: Default::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: w!("JumpOverlayWindow"),
            hIconSm: Default::default(),
        };
        // If the class already exists (retry), RegisterClassExW fails and is ignored.
        let _ = RegisterClassExW(&wc);

        // Click-through by default (WS_EX_TRANSPARENT). The overlay thread clears the flag only
        // while the cursor is over a visible control button so clicks reach those buttons; this
        // avoids swallowing input to windows belonging to other processes/threads.
        let ex_style = WS_EX_LAYERED
            | WS_EX_TRANSPARENT
            | WS_EX_TOOLWINDOW
            | WS_EX_NOACTIVATE
            | WS_EX_TOPMOST;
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
        OVERLAY_HWND.store(hwnd.0 as isize, Ordering::Release);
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

    /// Adds/removes WS_EX_TRANSPARENT so the overlay passes mouse input through to other
    /// processes except when the cursor is over one of its visible control buttons.
    fn set_click_through(&self, click_through: bool) {
        unsafe {
            let ex = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
            let flag = WS_EX_TRANSPARENT.0 as isize;
            let new_ex = if click_through { ex | flag } else { ex & !flag };
            if new_ex != ex {
                SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, new_ex);
            }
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
            OVERLAY_HWND.store(0, Ordering::Release);
        }
    }
}

// ---------------------------------------------------------------------------
// Policy, status, and redaction helpers
// ---------------------------------------------------------------------------

const REPORTED_CLIENT_NOTE: &str = "reported by client, not verified";

fn reported_identity_label(source: &str) -> String {
    let clean = sanitize_one_line(source, 40);
    let name = if clean.is_empty() { "JUMP" } else { clean.as_str() };
    format!("{name} is controlling your PC ({REPORTED_CLIENT_NOTE})")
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

/// Visibility rule: paused/emergency always forces the overlay for the safety controls;
/// otherwise an enabled overlay is visible while a batch is active, an explicit `starting` hold
/// is latched, or the post-batch grace period has not expired.
fn is_overlay_visible(
    disabled: bool,
    busy: u32,
    hold: bool,
    paused_or_emergency: bool,
    within_grace: bool,
) -> bool {
    if paused_or_emergency {
        return true;
    }
    !disabled && (busy > 0 || hold || within_grace)
}

/// Controls stay reachable while a batch is active, an explicit hold is latched between calls,
/// or a pause/emergency latch needs user action.
fn shows_controls(busy: u32, hold: bool, paused_or_emergency: bool) -> bool {
    busy > 0 || hold || paused_or_emergency
}

/// Short on-screen guidance shown with the control buttons when the user must act.
fn control_guidance(class: ControlStatusClass) -> Option<&'static str> {
    match class {
        ControlStatusClass::Emergency => {
            Some("EMERGENCY STOP - automation suspended; click Reactivate manually.")
        }
        ControlStatusClass::Paused => Some("PAUSED - automation blocked; click Continue to resume."),
        ControlStatusClass::Running | ControlStatusClass::Unknown => None,
    }
}

// ---------------------------------------------------------------------------
// Integrated control buttons
// ---------------------------------------------------------------------------

const BTN_PAUSE_ID: u32 = 201;
const BTN_CONTINUE_ID: u32 = 202;
const BTN_EMERGENCY_ID: u32 = 203;
const BTN_REARM_ID: u32 = 204;

fn control_button_states(class: ControlStatusClass) -> [bool; 4] {
    match class {
        ControlStatusClass::Running => [true, false, true, false],
        ControlStatusClass::Paused => [false, true, true, false],
        ControlStatusClass::Emergency => [false, false, true, true],
        ControlStatusClass::Unknown => [true, true, true, true],
    }
}

// ---------------------------------------------------------------------------
// Fonts and text (ab_glyph)
// ---------------------------------------------------------------------------

impl Fonts {
    fn strong(&self) -> Option<&FontArc> {
        self.bold.as_ref().or(self.regular.as_ref())
    }

    fn body(&self) -> Option<&FontArc> {
        self.regular.as_ref().or(self.bold.as_ref())
    }

    fn load() -> Self {
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_string());
        let fdir = format!("{windir}\\Fonts");
        let regular = load_font(&[
            &format!("{fdir}\\segoeui.ttf"),
            &format!("{fdir}\\arial.ttf"),
        ]);
        let bold = load_font(&[
            &format!("{fdir}\\seguisb.ttf"),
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

/// Converts a typographic (em) pixel size into ab_glyph's scale, which measures the full
/// ascent-to-descent height. Without this, Segoe UI renders about 25% smaller than requested.
fn em_scale(font: &FontArc, size: f32) -> PxScale {
    let em = font.units_per_em().unwrap_or(1.0).max(1.0);
    PxScale::from(size * font.height_unscaled() / em)
}

fn text_width(font: &FontArc, size: f32, text: &str) -> f32 {
    let scaled = font.as_scaled(em_scale(font, size));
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

/// Baseline that optically centers capital letters on `center_y`, snapped to a whole pixel so
/// horizontal stems stay crisp.
fn text_baseline(size: f32, center_y: f32) -> f32 {
    const CAP_HEIGHT: f32 = 0.70;
    (center_y + size * CAP_HEIGHT / 2.0).round()
}

fn fit_text(font: &FontArc, size: f32, text: &str, max_w: f32) -> String {
    if max_w <= 0.0 {
        return String::new();
    }
    if text_width(font, size, text) <= max_w {
        return text.to_string();
    }
    let scaled = font.as_scaled(em_scale(font, size));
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
    let scale = em_scale(font, size);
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

// Palette: near-opaque neutral surfaces so the content behind never competes with the text, one
// blue accent, and red/amber reserved for the emergency and paused states.
const SURFACE: [u8; 4] = [22, 24, 30, 252];
const HAIRLINE: [u8; 4] = [255, 255, 255, 44];
const ACCENT: [u8; 4] = [47, 128, 255, 255];
const ACCENT_SOFT: [u8; 4] = [96, 165, 250, 255];
const TEXT_PRIMARY: [u8; 4] = [248, 250, 252, 255];
const TEXT_SECONDARY: [u8; 4] = [184, 192, 204, 255];
const TEXT_MUTED: [u8; 4] = [148, 157, 172, 255];
const TEXT_DISABLED: [u8; 4] = [132, 140, 154, 255];
const DANGER_TEXT: [u8; 4] = [252, 148, 148, 255];
const WARNING_TEXT: [u8; 4] = [250, 210, 90, 255];

// Panel layout in logical pixels (multiplied by the monitor scale).
const PANEL_PAD: f32 = 16.0;
const PANEL_RADIUS: f32 = 12.0;
const ACTIONS_PANEL_W: f32 = 520.0;
const CONTROLS_PANEL_W: f32 = 460.0;
const TITLE_H: f32 = 14.0;
const TITLE_GAP: f32 = 8.0;
const ROW_H: f32 = 28.0;
const SECTION_GAP: f32 = 24.0;
const GUIDANCE_H: f32 = 32.0;
const GUIDANCE_GAP: f32 = 12.0;

fn col(r: u8, g: u8, b: u8, a: u8) -> Color {
    Color::from_rgba8(r, g, b, a)
}

fn rgba(c: [u8; 4]) -> Color {
    col(c[0], c[1], c[2], c[3])
}

fn with_alpha(c: [u8; 4], a: u8) -> Color {
    col(c[0], c[1], c[2], a)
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

/// Shared background for the pill and the panel: soft shadow, solid surface, hairline border.
fn draw_surface(pix: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, radius: f32, s: f32) {
    for spread in [8.0f32, 6.0, 4.0, 2.0, 0.0] {
        let e = spread * s;
        fill_rounded(
            pix,
            x - e,
            y - e + 3.0 * s,
            w + e * 2.0,
            h + e * 2.0,
            radius + e,
            col(0, 0, 0, 16),
        );
    }
    fill_rounded(pix, x, y, w, h, radius, rgba(SURFACE));
    let line = s.max(1.0);
    stroke_rounded(
        pix,
        x + line / 2.0,
        y + line / 2.0,
        w - line,
        h - line,
        radius - line / 2.0,
        rgba(HAIRLINE),
        line,
    );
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

/// Splits the identity label into its main statement and the parenthesized trust note so each can
/// have its own visual weight. The concatenation is always the unmodified label.
fn split_identity_label(label: &str) -> (&str, &str) {
    label.split_at(label.rfind('(').unwrap_or(label.len()))
}

struct PillMetrics {
    w: f32,
    h: f32,
    pad_x: f32,
    dot_r: f32,
    gap: f32,
    main_size: f32,
    note_size: f32,
    main_w: f32,
}

fn pill_metrics(fonts: &Fonts, source: &str, s: f32) -> PillMetrics {
    let label = reported_identity_label(source);
    let (main, note) = split_identity_label(&label);
    let main_size = 14.0 * s;
    let note_size = 12.5 * s;
    let main_w = fonts
        .strong()
        .map(|f| text_width(f, main_size, main))
        .unwrap_or(0.0);
    let note_w = fonts
        .body()
        .map(|f| text_width(f, note_size, note))
        .unwrap_or(0.0);
    let pad_x = 16.0 * s;
    let dot_r = 4.0 * s;
    let gap = 11.0 * s;
    PillMetrics {
        w: (pad_x * 2.0 + dot_r * 2.0 + gap + main_w + note_w).ceil(),
        h: (38.0 * s).round(),
        pad_x,
        dot_r,
        gap,
        main_size,
        note_size,
        main_w,
    }
}

fn draw_outline(pix: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, s: f32) {
    // Glow that fades out from a thin solid line; the widest layer ends exactly at the region edge.
    const LAYERS: [(f32, u8); 4] = [(12.0, 20), (8.5, 34), (5.5, 60), (2.5, 255)];
    let inset = LAYERS[0].0 / 2.0 * s;
    let bw = w - inset * 2.0;
    let bh = h - inset * 2.0;
    if bw <= 4.0 || bh <= 4.0 {
        return;
    }
    let radius = (12.0 * s).min(bw / 2.0).min(bh / 2.0).max(2.0);
    if let Some(path) = rounded_rect_path(x + inset, y + inset, bw, bh, radius) {
        for (width, alpha) in LAYERS {
            stroke_path(pix, &path, with_alpha(ACCENT, alpha), width * s);
        }
    }
}

fn draw_pill(pix: &mut Pixmap, fonts: &Fonts, source: &str, pill_x: f32, pill_y: f32, s: f32) {
    let label = reported_identity_label(source);
    let (main, note) = split_identity_label(&label);
    let m = pill_metrics(fonts, source, s);
    let (pill_x, pill_y) = (pill_x.round(), pill_y.round());

    draw_surface(pix, pill_x, pill_y, m.w, m.h, m.h / 2.0, s);
    let cx = pill_x + m.pad_x + m.dot_r;
    let cy = pill_y + m.h / 2.0;
    fill_circle(pix, cx, cy, m.dot_r + 4.0 * s, with_alpha(ACCENT_SOFT, 56));
    fill_circle(pix, cx, cy, m.dot_r, rgba(ACCENT_SOFT));

    // Both runs share one baseline.
    let baseline = text_baseline(m.main_size, cy);
    let tx = cx + m.dot_r + m.gap;
    if let Some(f) = fonts.strong() {
        draw_text(pix, f, m.main_size, tx, baseline, TEXT_PRIMARY, main);
    }
    if let Some(f) = fonts.body() {
        let note_x = tx + m.main_w;
        draw_text(pix, f, m.note_size, note_x, baseline, TEXT_SECONDARY, note);
    }
}

const BUTTON_LABELS: [&str; 4] = ["Pause", "Continue", "Emergency stop", "Reactivate manually"];
const BUTTON_IDS: [u32; 4] = [BTN_PAUSE_ID, BTN_CONTINUE_ID, BTN_EMERGENCY_ID, BTN_REARM_ID];

struct ControlMetrics {
    widths: [f32; 4],
    row_w: f32,
    gap: f32,
    font_size: f32,
    button_h: f32,
}

fn control_metrics(font: Option<&FontArc>, s: f32) -> ControlMetrics {
    let font_size = 13.0 * s;
    let pad_x = 14.0 * s;
    let gap = 8.0 * s;
    let button_h = (32.0 * s).round();
    let mut widths = [0.0f32; 4];
    for i in 0..4 {
        let tw = font
            .map(|f| text_width(f, font_size, BUTTON_LABELS[i]))
            .unwrap_or(BUTTON_LABELS[i].len() as f32 * 7.0 * s);
        widths[i] = (tw + pad_x * 2.0).max(72.0 * s).ceil();
    }
    let row_w = widths.iter().sum::<f32>() + gap * 3.0;
    ControlMetrics {
        widths,
        row_w,
        gap,
        font_size,
        button_h,
    }
}

struct PanelGeometry {
    metrics: ControlMetrics,
    panel_w: f32,
    panel_h: f32,
    guidance: Option<&'static str>,
}

fn panel_geometry(
    font: Option<&FontArc>,
    actions_len: usize,
    s: f32,
    show_controls: bool,
    show_actions: bool,
    class: ControlStatusClass,
) -> PanelGeometry {
    let pad = PANEL_PAD * s;
    let rows = actions_len.max(1) as f32;
    let metrics = control_metrics(font, s);
    let guidance = if show_controls {
        control_guidance(class)
    } else {
        None
    };
    let actions_h = if show_actions {
        (TITLE_H + TITLE_GAP + rows * ROW_H) * s
    } else {
        0.0
    };
    let controls_h = if show_controls {
        let guidance_h = if guidance.is_some() {
            (GUIDANCE_H + GUIDANCE_GAP) * s
        } else {
            0.0
        };
        guidance_h + metrics.button_h
    } else {
        0.0
    };
    let gap = if show_actions && show_controls {
        SECTION_GAP * s
    } else {
        0.0
    };
    let inner_h = actions_h + gap + controls_h;
    let panel_h = if inner_h > 0.0 {
        (pad + inner_h + pad).ceil()
    } else {
        0.0
    };
    let base_w = if show_actions {
        ACTIONS_PANEL_W * s
    } else {
        CONTROLS_PANEL_W * s
    };
    let panel_w = if show_controls {
        base_w.max(metrics.row_w + pad * 2.0)
    } else if show_actions {
        base_w
    } else {
        0.0
    };
    PanelGeometry {
        metrics,
        panel_w,
        panel_h,
        guidance,
    }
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
    show_controls: bool,
    show_actions: bool,
    control_class: ControlStatusClass,
) -> Vec<ControlButtonHit> {
    pix.fill(Color::TRANSPARENT);
    let mut buttons: Vec<ControlButtonHit> = Vec::new();

    if let Some(r) = focus {
        // --- Area of interest: the blue outline and label surround ONLY the captured region ---
        let s = monitor_scale_at(win, r.x + r.w / 2.0, r.y + r.h / 2.0);
        draw_outline(pix, r.x, r.y, r.w, r.h, s);
        let PillMetrics {
            w: pill_w,
            h: pill_h,
            ..
        } = pill_metrics(fonts, source, s);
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
        draw_pill(pix, fonts, source, pill_x, pill_y, s);
    } else {
        // --- No area of interest: outline and label on all monitors ---
        for m in &win.monitors {
            let s = m.scale;
            draw_outline(pix, m.x as f32, m.y as f32, m.w as f32, m.h as f32, s);
            let pill_w = pill_metrics(fonts, source, s).w;
            let pill_x = m.x as f32 + (m.w as f32 - pill_w) / 2.0;
            let pill_y = m.y as f32 + 14.0 * s;
            draw_pill(pix, fonts, source, pill_x, pill_y, s);
        }
    }

    // --- Optional recent-actions panel (+ integrated control buttons only when actionable):
    // primary monitor top-center; if the area of interest would cover it, it moves to
    // bottom-center. Hidden action log still renders the compact controls panel when needed. ---
    if show_actions || show_controls {
        if let Some(pm) = win
            .monitors
            .iter()
            .find(|m| m.primary)
            .or_else(|| win.monitors.first())
        {
            let s = pm.scale;
            let pill_h = pill_metrics(fonts, source, s).h;
            let geom = panel_geometry(
                fonts.strong(),
                actions.len(),
                s,
                show_controls,
                show_actions,
                control_class,
            );
            let panel_w = geom.panel_w;
            let panel_h = geom.panel_h;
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
            buttons = draw_log_panel(
                pix,
                fonts,
                pm,
                s,
                log_y,
                actions,
                show_controls,
                show_actions,
                control_class,
                geom,
            );
        }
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

    buttons
}

fn draw_log_panel(
    pix: &mut Pixmap,
    fonts: &Fonts,
    m: &MonTile,
    s: f32,
    panel_y: f32,
    actions: &VecDeque<LogEntry>,
    show_controls: bool,
    show_actions: bool,
    control_class: ControlStatusClass,
    geom: PanelGeometry,
) -> Vec<ControlButtonHit> {
    let title = "RECENT ACTIONS";
    let title_size = 11.0 * s;
    let row_size = 13.0 * s;
    let time_size = 12.0 * s;
    let pad = PANEL_PAD * s;
    let row_h = ROW_H * s;
    let bullet = 3.0 * s;
    let gap = 10.0 * s;

    let panel_w = geom.panel_w;
    let panel_h = geom.panel_h;
    let panel_x = (m.x as f32 + (m.w as f32 - panel_w) / 2.0).round();
    let panel_y = panel_y.round();
    let inner_left = panel_x + pad;
    let inner_w = panel_w - pad * 2.0;
    let mut buttons: Vec<ControlButtonHit> = Vec::new();

    draw_surface(pix, panel_x, panel_y, panel_w, panel_h, PANEL_RADIUS * s, s);

    if show_actions {
        if let Some(f) = fonts.strong() {
            let baseline = text_baseline(title_size, panel_y + pad + TITLE_H * s / 2.0);
            draw_text(
                pix, f, title_size, inner_left, baseline, TEXT_MUTED, title,
            );
        }

        let mut row_y = panel_y + pad + (TITLE_H + TITLE_GAP) * s;
        if actions.is_empty() {
            if let Some(f) = fonts.body() {
                draw_text(
                    pix,
                    f,
                    row_size,
                    inner_left,
                    text_baseline(row_size, row_y + row_h / 2.0),
                    TEXT_SECONDARY,
                    "No actions yet",
                );
            }
        }
        for (i, a) in actions.iter().enumerate() {
            // The newest action is what JUMP is doing now, so it stands out from the history.
            let latest = i + 1 == actions.len();
            let cy = row_y + row_h / 2.0;
            if latest {
                let bleed = 8.0 * s;
                fill_rounded(
                    pix,
                    inner_left - bleed,
                    row_y,
                    inner_w + bleed * 2.0,
                    row_h,
                    7.0 * s,
                    with_alpha(ACCENT_SOFT, 36),
                );
            }
            let (font, text_color, dot_color) = if latest {
                (fonts.strong(), TEXT_PRIMARY, ACCENT_SOFT)
            } else {
                (fonts.body(), TEXT_SECONDARY, TEXT_DISABLED)
            };
            fill_circle(pix, inner_left + bullet, cy, bullet, rgba(dot_color));
            if let (Some(f), Some(time_font)) = (font, fonts.body()) {
                let time_w = text_width(time_font, time_size, &a.time);
                let time_x = inner_left + inner_w - time_w;
                let text_x = inner_left + bullet * 2.0 + gap;
                let fitted = fit_text(f, row_size, &a.text, time_x - 12.0 * s - text_x);
                let baseline = text_baseline(row_size, cy);
                draw_text(pix, f, row_size, text_x, baseline, text_color, &fitted);
                draw_text(
                    pix, time_font, time_size, time_x, baseline, TEXT_MUTED, &a.time,
                );
            }
            row_y += row_h;
        }
    }

    if show_controls {
        let metrics = &geom.metrics;
        let buttons_y = (panel_y + panel_h - pad - metrics.button_h).round();
        let mut controls_top = buttons_y;
        if let Some(text) = geom.guidance {
            let color = match control_class {
                ControlStatusClass::Emergency => DANGER_TEXT,
                ControlStatusClass::Paused => WARNING_TEXT,
                _ => TEXT_PRIMARY,
            };
            let h = GUIDANCE_H * s;
            let y = buttons_y - GUIDANCE_GAP * s - h;
            controls_top = y;
            fill_rounded(
                pix,
                inner_left,
                y,
                inner_w,
                h,
                7.0 * s,
                with_alpha(color, 30),
            );
            if let Some(f) = fonts.strong() {
                let text_pad = 12.0 * s;
                let size = metrics.font_size;
                let fitted = fit_text(f, size, text, inner_w - text_pad * 2.0);
                let baseline = text_baseline(size, y + h / 2.0);
                draw_text(
                    pix,
                    f,
                    size,
                    inner_left + text_pad,
                    baseline,
                    color,
                    &fitted,
                );
            }
        }
        if show_actions {
            let y = (controls_top - SECTION_GAP * s / 2.0).round();
            let line = s.max(1.0).round();
            fill_rounded(pix, inner_left, y, inner_w, line, 0.0, rgba(HAIRLINE));
        }

        let states = control_button_states(control_class);
        let row_x = inner_left + ((inner_w - metrics.row_w) / 2.0).max(0.0);
        let mut bx = row_x.round();
        for i in 0..4 {
            let w = metrics.widths[i];
            let enabled = states[i];
            let id = BUTTON_IDS[i];
            // The button the on-screen guidance asks for gets the accent color.
            let suggested = matches!(
                (id, control_class),
                (BTN_CONTINUE_ID, ControlStatusClass::Paused)
                    | (BTN_REARM_ID, ControlStatusClass::Emergency)
            );
            let (fill, border, text_color) = if !enabled {
                (col(255, 255, 255, 8), None, TEXT_DISABLED)
            } else if id == BTN_EMERGENCY_ID {
                (col(196, 36, 36, 255), None, TEXT_PRIMARY)
            } else if suggested {
                (col(37, 99, 235, 255), None, TEXT_PRIMARY)
            } else {
                (
                    col(255, 255, 255, 26),
                    Some(col(255, 255, 255, 46)),
                    TEXT_PRIMARY,
                )
            };
            let radius = 7.0 * s;
            fill_rounded(pix, bx, buttons_y, w, metrics.button_h, radius, fill);
            if let Some(border) = border {
                let line = s.max(1.0);
                stroke_rounded(
                    pix,
                    bx + line / 2.0,
                    buttons_y + line / 2.0,
                    w - line,
                    metrics.button_h - line,
                    radius - line / 2.0,
                    border,
                    line,
                );
            }
            if let Some(f) = fonts.strong() {
                let size = metrics.font_size;
                let tx = bx + (w - text_width(f, size, BUTTON_LABELS[i])) / 2.0;
                let baseline = text_baseline(size, buttons_y + metrics.button_h / 2.0);
                draw_text(pix, f, size, tx, baseline, text_color, BUTTON_LABELS[i]);
            }
            buttons.push(ControlButtonHit {
                id,
                enabled,
                x: bx,
                y: buttons_y,
                w,
                h: metrics.button_h,
            });
            bx += w + metrics.gap;
        }
    }

    buttons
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
    }

    #[test]
    fn identity_label_split_preserves_full_text() {
        for source in ["OpenCode", "Odd (name)", ""] {
            let label = reported_identity_label(source);
            let (main, note) = split_identity_label(&label);
            assert_eq!(format!("{main}{note}"), label);
            assert_eq!(note, format!("({REPORTED_CLIENT_NOTE})"));
        }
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
    fn control_guidance_only_for_paused_and_emergency() {
        assert!(control_guidance(ControlStatusClass::Running).is_none());
        assert!(control_guidance(ControlStatusClass::Unknown).is_none());
        let emergency = control_guidance(ControlStatusClass::Emergency).unwrap_or("");
        assert!(emergency.contains("EMERGENCY STOP"));
        assert!(emergency.contains("Reactivate manually"));
        let paused = control_guidance(ControlStatusClass::Paused).unwrap_or("");
        assert!(paused.contains("PAUSED"));
        assert!(paused.contains("Continue"));
    }

    #[test]
    fn action_log_is_hidden_by_default_and_opt_in_explicit() {
        assert!(!parse_true_flag(None));
        assert!(!parse_true_flag(Some("")));
        assert!(!parse_true_flag(Some("0")));
        assert!(!parse_true_flag(Some("false")));
        assert!(!parse_true_flag(Some("off")));
        assert!(!parse_true_flag(Some("no")));
        assert!(!parse_true_flag(Some("random")));
        assert!(parse_true_flag(Some("1")));
        assert!(parse_true_flag(Some(" true ")));
        assert!(parse_true_flag(Some("YES")));
        assert!(parse_true_flag(Some("On")));
    }

    #[test]
    fn explicit_hold_keeps_overlay_and_controls_visible_between_calls() {
        // Explicit starting hold keeps the indicator/controls visible even with no active batch
        // and after the normal post-batch grace period.
        assert!(is_overlay_visible(false, 0, true, false, false));
        assert!(shows_controls(0, true, false));
        // Without hold, visibility still depends on active batch/grace as before.
        assert!(!is_overlay_visible(false, 0, false, false, false));
        assert!(is_overlay_visible(false, 0, false, false, true));
        assert!(is_overlay_visible(false, 1, false, false, false));
        assert!(!shows_controls(0, false, false));
        assert!(shows_controls(1, false, false));
        // Pause/emergency always wins, even with JUMP_OVERLAY=0 / no hold / no batch.
        assert!(is_overlay_visible(true, 0, false, true, false));
        assert!(shows_controls(0, false, true));
    }

    #[test]
    fn holder_ids_are_unique_and_nonzero() {
        let a = new_holder_id();
        let b = new_holder_id();
        assert_ne!(a, 0);
        assert_ne!(b, 0);
        assert_ne!(a, b);
    }

    #[test]
    fn panel_geometry_fits_controls_inside_panel() {
        for scale in [0.5f32, 1.0, 1.25, 1.5, 2.0, 2.5, 4.0] {
            let without = panel_geometry(
                None,
                2,
                scale,
                false,
                true,
                ControlStatusClass::Running,
            );
            assert_eq!(without.panel_w, ACTIONS_PANEL_W * scale);
            assert!(without.guidance.is_none());
            let running = panel_geometry(
                None,
                2,
                scale,
                true,
                true,
                ControlStatusClass::Running,
            );
            assert!(running.panel_w >= running.metrics.row_w + 28.0 * scale - 0.01);
            assert!(running.panel_h > without.panel_h);
            assert!(running.guidance.is_none());
            let paused = panel_geometry(
                None,
                2,
                scale,
                true,
                true,
                ControlStatusClass::Paused,
            );
            assert!(paused.guidance.is_some());
            assert!(paused.panel_h > running.panel_h);
            for i in 0..4 {
                assert!(running.metrics.widths[i] >= 62.0 * scale);
            }

            // Hidden action log: no panel at all when idle, compact controls-only panel when
            // actionable (smaller than showing actions, still fits all four buttons).
            let hidden_idle = panel_geometry(
                None,
                2,
                scale,
                false,
                false,
                ControlStatusClass::Running,
            );
            assert_eq!(hidden_idle.panel_h, 0.0);
            assert_eq!(hidden_idle.panel_w, 0.0);
            let hidden_running = panel_geometry(
                None,
                2,
                scale,
                true,
                false,
                ControlStatusClass::Running,
            );
            assert!(hidden_running.panel_h > 0.0);
            assert!(hidden_running.panel_h < running.panel_h);
            assert!(hidden_running.panel_w >= hidden_running.metrics.row_w + 28.0 * scale - 0.01);
            let hidden_paused = panel_geometry(
                None,
                2,
                scale,
                true,
                false,
                ControlStatusClass::Paused,
            );
            assert!(hidden_paused.panel_h > hidden_running.panel_h);
            assert!(hidden_paused.guidance.is_some());
        }
    }

    #[test]
    fn one_line_sanitizer_collapses_and_truncates() {
        assert_eq!(sanitize_one_line("  a \n\t b  ", 20), "a b");
        let long = sanitize_one_line(&"abcdef".repeat(10), 10);
        assert_eq!(long.chars().count(), 10);
        assert!(long.ends_with('…'));
    }
}
