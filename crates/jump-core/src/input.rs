use std::mem::size_of;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{SetCursorPos, WHEEL_DELTA, XBUTTON1, XBUTTON2};

use crate::capture::cursor_pos;
use crate::clipboard;
use crate::error::{JumError, Result, last_win32_error};
use crate::keymap::{
    Combo, KeyDef, enter_key, is_modifier_vk, parse_combo, resolve_key, resolve_single_key, tab_key,
};
use crate::types::{ClickOpts, DragOpts, MoveOpts, PressOpts, TypeOpts};

/// Sleeps in short slices so cancellation is observed promptly during native input waits.
fn sleep_cooperative(ms: u64) -> Result<()> {
    let mut remaining = ms;
    while remaining > 0 {
        if crate::control::cancelled() {
            return Err(JumError::msg("input operation cancelled"));
        }
        let slice = remaining.min(20);
        thread::sleep(Duration::from_millis(slice));
        remaining -= slice;
    }
    if crate::control::cancelled() {
        return Err(JumError::msg("input operation cancelled"));
    }
    Ok(())
}

fn check_cancelled() -> Result<()> {
    if crate::control::cancelled() {
        return Err(JumError::msg("input operation cancelled"));
    }
    Ok(())
}

fn send_inputs(inputs: &[INPUT]) -> Result<()> {
    if inputs.is_empty() {
        return Ok(());
    }
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        return Err(JumError::msg(format!(
            "SendInput injected {sent}/{} events ({})",
            inputs.len(),
            last_win32_error("SendInput")
        )));
    }
    Ok(())
}

fn key_input(def: KeyDef, up: bool) -> INPUT {
    // wVk + wScan are sent without KEYEVENTF_SCANCODE: this is the most compatible form with
    // WinUI/TSF apps (Notepad, etc.). The scancode still travels in lParam.
    let mut flags = if def.extended {
        KEYEVENTF_EXTENDEDKEY
    } else {
        KEYBD_EVENT_FLAGS(0)
    };
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(def.vk),
                wScan: def.scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn unicode_input(unit: u16, up: bool) -> INPUT {
    let mut flags = KEYEVENTF_UNICODE;
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: unit,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

// ---------------------------------------------------------------------------
// Keyboard
// ---------------------------------------------------------------------------

fn send_key_event(def: KeyDef, up: bool) -> Result<()> {
    send_inputs(&[key_input(def, up)])
}

/// Per-execute ownership of explicit held keys. Only keys whose keyDown actually
/// succeeded are recorded, so cleanup never releases unrelated user inputs.
#[derive(Debug, Clone, Default)]
pub struct InputOwnership {
    held_keys: Arc<Mutex<Vec<KeyDef>>>,
}

impl InputOwnership {
    pub fn new() -> Self {
        Self::default()
    }

    /// Holds `key` and records it only after the keyDown event was injected successfully.
    pub fn key_down(&self, key: &str) -> Result<()> {
        let def = resolve_single_key(key)?;
        let mut held = self.held_keys.lock().unwrap_or_else(|e| e.into_inner());
        send_key_event(def, false)?;
        if !held.contains(&def) {
            held.push(def);
        }
        Ok(())
    }

    /// Releases `key`; removes it from this execute's ownership only on success.
    pub fn key_up(&self, key: &str) -> Result<()> {
        let def = resolve_single_key(key)?;
        let mut held = self.held_keys.lock().unwrap_or_else(|e| e.into_inner());
        send_key_event(def, true)?;
        held.retain(|k| *k != def);
        Ok(())
    }

    /// Best-effort release of every key still owned by this execute, in reverse press order.
    pub fn release_all(&self) {
        let held: Vec<KeyDef> = {
            let mut guard = self.held_keys.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain(..).collect()
        };
        for def in held.into_iter().rev() {
            let _ = send_key_event(def, true);
        }
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;

    #[test]
    fn ownership_starts_empty_and_empty_cleanup_is_safe() {
        let ownership = InputOwnership::new();
        assert!(ownership.held_keys.lock().unwrap().is_empty());

        // No key is injected here: an empty cleanup has nothing to release.
        ownership.release_all();
        assert!(ownership.held_keys.lock().unwrap().is_empty());
    }

    #[test]
    fn cloned_handles_share_only_their_own_bookkeeping() {
        let ownership = InputOwnership::new();
        let clone = ownership.clone();
        let ctrl = resolve_single_key("ctrl").expect("ctrl is a valid key");

        // Model a successful keyDown without calling SendInput. The production
        // path records the key only after injection succeeds.
        ownership.held_keys.lock().unwrap().push(ctrl);
        assert_eq!(clone.held_keys.lock().unwrap().as_slice(), &[ctrl]);

        clone.held_keys.lock().unwrap().clear();
        assert!(ownership.held_keys.lock().unwrap().is_empty());

        let independent = InputOwnership::new();
        assert!(independent.held_keys.lock().unwrap().is_empty());
    }

    #[test]
    fn invalid_key_requests_never_claim_ownership() {
        let ownership = InputOwnership::new();
        assert!(ownership.key_down("__not_a_real_key__").is_err());
        assert!(ownership.key_up("__not_a_real_key__").is_err());
        assert!(ownership.held_keys.lock().unwrap().is_empty());
    }
}

/// Sends modifier key-downs one by one, recording only each successful press.
fn press_modifiers_tracked(mods: &[KeyDef], pressed: &mut Vec<KeyDef>) -> Result<()> {
    for &m in mods {
        send_key_event(m, false)?;
        pressed.push(m);
    }
    Ok(())
}

/// Best-effort release of tracked modifiers in reverse order; failed releases stay recorded.
fn release_modifiers_tracked(pressed: &mut Vec<KeyDef>) -> Result<()> {
    let mut first_err: Option<JumError> = None;
    let mut i = pressed.len();
    while i > 0 {
        i -= 1;
        if let Err(e) = send_key_event(pressed[i], true) {
            if first_err.is_none() {
                first_err = Some(e);
            }
        } else {
            pressed.remove(i);
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Presses a complete combination (modifiers down → main down/up → modifiers up).
pub fn press_combo_raw(combo: &Combo, hold_ms: u64, gap_ms: u64) -> Result<()> {
    check_cancelled()?;
    let mods = &combo.modifiers;
    let mut pressed_mods: Vec<KeyDef> = Vec::new();
    let mut main_down = false;
    let result = (|| -> Result<()> {
        press_modifiers_tracked(mods, &mut pressed_mods)?;
        if !pressed_mods.is_empty() {
            sleep_cooperative(gap_ms)?;
        }
        check_cancelled()?;
        send_key_event(combo.main, false)?;
        main_down = true;
        sleep_cooperative(hold_ms)?;
        send_key_event(combo.main, true)?;
        main_down = false;
        release_modifiers_tracked(&mut pressed_mods)
    })();
    if result.is_err() {
        if main_down {
            let _ = send_key_event(combo.main, true);
        }
        let _ = release_modifiers_tracked(&mut pressed_mods);
    }
    result
}

pub fn press(combo: &str, opts: &PressOpts) -> Result<()> {
    let parsed = parse_combo(combo)?;
    let hold = opts.hold_ms.unwrap_or(8).min(5_000);
    let gap = opts.gap_ms.unwrap_or(6).min(2_000);
    press_combo_raw(&parsed, hold, gap)
}

pub fn key_down(key: &str) -> Result<()> {
    let def = resolve_single_key(key)?;
    send_key_event(def, false)
}

pub fn key_up(key: &str) -> Result<()> {
    let def = resolve_single_key(key)?;
    send_key_event(def, true)
}

fn resolve_modifiers(mods: &Option<Vec<String>>) -> Result<Vec<KeyDef>> {
    let mut out = Vec::new();
    if let Some(list) = mods {
        for m in list {
            let def = resolve_key(m)?;
            if !is_modifier_vk(def.vk) {
                return Err(JumError::invalid(format!(
                    "modifier {m:?} is not a modifier key (use ctrl, shift, alt, win)"
                )));
            }
            if !out.contains(&def) {
                out.push(def);
            }
        }
    }
    Ok(out)
}

fn send_unicode_events(events: &[INPUT], delay_ms: u64, char_breaks: &[usize]) -> Result<()> {
    check_cancelled()?;
    if delay_ms == 0 {
        for chunk in events.chunks(256) {
            check_cancelled()?;
            send_inputs(chunk)?;
        }
    } else {
        let mut start = 0usize;
        for &end in char_breaks {
            check_cancelled()?;
            if end > start {
                send_inputs(&events[start..end])?;
                sleep_cooperative(delay_ms)?;
            }
            start = end;
        }
        if start < events.len() {
            send_inputs(&events[start..])?;
        }
    }
    Ok(())
}

/// Types text using Unicode events (layout-independent), with real Enter/Tab.
pub fn type_unicode(text: &str, delay_ms: u64) -> Result<()> {
    check_cancelled()?;
    let mut events: Vec<INPUT> = Vec::with_capacity(text.len() * 2);
    let mut breaks: Vec<usize> = Vec::new();
    let mut prev_cr = false;
    for ch in text.chars() {
        if ch == '\r' {
            events.push(key_input(enter_key(), false));
            events.push(key_input(enter_key(), true));
            prev_cr = true;
            breaks.push(events.len());
            continue;
        }
        if ch == '\n' {
            if !prev_cr {
                events.push(key_input(enter_key(), false));
                events.push(key_input(enter_key(), true));
                breaks.push(events.len());
            }
            prev_cr = false;
            continue;
        }
        prev_cr = false;
        if ch == '\t' {
            events.push(key_input(tab_key(), false));
            events.push(key_input(tab_key(), true));
            breaks.push(events.len());
            continue;
        }
        let mut units = [0u16; 2];
        for unit in ch.encode_utf16(&mut units) {
            events.push(unicode_input(*unit, false));
            events.push(unicode_input(*unit, true));
        }
        breaks.push(events.len());
    }
    send_unicode_events(&events, delay_ms, &breaks)
}

/// Win32 controls expect CRLF when pasting multiline text (Notepad normalizes, WinForms does not).
fn normalize_paste_text(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\r\n")
}

fn paste_fallback_unicode(text: &str) -> Result<()> {
    if crate::control::cancelled() {
        return Err(JumError::msg("input operation cancelled"));
    }
    type_unicode(text, 12)
}

/// Types text by pasting from the clipboard (fast and reliable for long texts).
/// When `restore_clipboard` is true, all compatible clipboard formats are snapshotted and
/// restored only if no other app changed the clipboard in the meantime; if a safe snapshot
/// is not possible, typing falls back to Unicode packets instead of overwriting data.
pub fn type_paste(text: &str, restore_clipboard: bool) -> Result<()> {
    let normalized = normalize_paste_text(text);
    if restore_clipboard {
        let backup = match clipboard::begin_paste_text(&normalized) {
            Ok(backup) => backup,
            Err(_) => return paste_fallback_unicode(text),
        };
        let result = (|| -> Result<()> {
            sleep_cooperative(30)?;
            let combo = parse_combo("ctrl+v")?;
            press_combo_raw(&combo, 15, 8)?;
            sleep_cooperative(140)?;
            Ok(())
        })();
        let _ = clipboard::restore_backup(&backup);
        result
    } else {
        clipboard::write_text(&normalized)?;
        sleep_cooperative(30)?;
        let combo = parse_combo("ctrl+v")?;
        press_combo_raw(&combo, 15, 8)?;
        sleep_cooperative(140)?;
        Ok(())
    }
}

pub fn type_text(text: &str, opts: &TypeOpts) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let method = opts
        .method
        .as_deref()
        .unwrap_or("auto")
        .trim()
        .to_lowercase();
    let restore = opts.restore_clipboard.unwrap_or(true);
    match method.as_str() {
        // Character-by-character typing with Unicode packets. 12 ms default: slower than
        // bursts but reliable in WinUI/TSF apps (Notepad loses characters below ~8 ms).
        "unicode" | "keys" => type_unicode(text, opts.delay_ms.unwrap_or(12).min(5_000)),
        "paste" | "clipboard" => type_paste(text, restore),
        // auto: paste via clipboard (fast and exact in the vast majority of apps).
        // If delayMs is specified, Unicode typing with that delay is used.
        "auto" => match opts.delay_ms {
            Some(delay) => type_unicode(text, delay.min(5_000)),
            None => type_paste(text, restore),
        },
        other => Err(JumError::invalid(format!(
            "unknown type method {other:?} (use auto, unicode, paste)"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Mouse
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Button {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

impl Button {
    fn parse(name: Option<&str>) -> Result<Self> {
        match name.unwrap_or("left").trim().to_lowercase().as_str() {
            "left" | "l" | "primary" => Ok(Self::Left),
            "right" | "r" | "secondary" => Ok(Self::Right),
            "middle" | "m" | "wheel" => Ok(Self::Middle),
            "x1" | "back" | "side1" => Ok(Self::X1),
            "x2" | "forward" | "side2" => Ok(Self::X2),
            other => Err(JumError::invalid(format!(
                "unknown mouse button {other:?} (use left, right, middle, x1, x2)"
            ))),
        }
    }

    fn down_input(self) -> INPUT {
        match self {
            Self::Left => mouse_input(0, 0, 0, MOUSEEVENTF_LEFTDOWN),
            Self::Right => mouse_input(0, 0, 0, MOUSEEVENTF_RIGHTDOWN),
            Self::Middle => mouse_input(0, 0, 0, MOUSEEVENTF_MIDDLEDOWN),
            Self::X1 => mouse_input(0, 0, XBUTTON1 as u32, MOUSEEVENTF_XDOWN),
            Self::X2 => mouse_input(0, 0, XBUTTON2 as u32, MOUSEEVENTF_XDOWN),
        }
    }

    fn up_input(self) -> INPUT {
        match self {
            Self::Left => mouse_input(0, 0, 0, MOUSEEVENTF_LEFTUP),
            Self::Right => mouse_input(0, 0, 0, MOUSEEVENTF_RIGHTUP),
            Self::Middle => mouse_input(0, 0, 0, MOUSEEVENTF_MIDDLEUP),
            Self::X1 => mouse_input(0, 0, XBUTTON1 as u32, MOUSEEVENTF_XUP),
            Self::X2 => mouse_input(0, 0, XBUTTON2 as u32, MOUSEEVENTF_XUP),
        }
    }
}

fn set_cursor(x: i32, y: i32) -> Result<()> {
    unsafe { SetCursorPos(x, y) }.map_err(|e| JumError::Win32 {
        context: format!("SetCursorPos({x},{y})"),
        source: e,
    })
}

fn send_button(btn: Button, down: bool) -> Result<()> {
    let input = if down {
        btn.down_input()
    } else {
        btn.up_input()
    };
    send_inputs(&[input])
}

/// Moves the cursor in physical screen coordinates.
pub fn move_mouse(x: i32, y: i32, opts: &MoveOpts) -> Result<()> {
    check_cancelled()?;
    let duration = opts.duration_ms.unwrap_or(0).min(10_000);
    if duration == 0 {
        return set_cursor(x, y);
    }
    let (sx, sy) = cursor_pos()?;
    let steps = ((duration / 10).max(2)) as i32;
    let step_ms = (duration / steps as u64).max(1);
    for i in 1..=steps {
        check_cancelled()?;
        let t = i as f64 / steps as f64;
        let nx = sx + ((x - sx) as f64 * t).round() as i32;
        let ny = sy + ((y - sy) as f64 * t).round() as i32;
        set_cursor(nx, ny)?;
        sleep_cooperative(step_ms)?;
    }
    set_cursor(x, y)
}

/// Clicks at physical screen coordinates (supports button, double/triple click, and modifiers).
pub fn click(x: i32, y: i32, opts: &ClickOpts) -> Result<()> {
    check_cancelled()?;
    let btn = Button::parse(opts.button.as_deref())?;
    let count = opts.count.unwrap_or(1).clamp(1, 5);
    let hold = opts.hold_ms.unwrap_or(10).min(5_000);
    let gap = opts.gap_ms.unwrap_or(45).min(5_000);
    let mods = resolve_modifiers(&opts.modifiers)?;

    set_cursor(x, y)?;
    sleep_cooperative(8)?;
    let mut pressed_mods: Vec<KeyDef> = Vec::new();
    let mut button_down = false;
    let result = (|| -> Result<()> {
        press_modifiers_tracked(&mods, &mut pressed_mods)?;
        if !pressed_mods.is_empty() {
            sleep_cooperative(6)?;
        }
        for i in 0..count {
            check_cancelled()?;
            send_button(btn, true)?;
            button_down = true;
            sleep_cooperative(hold)?;
            send_button(btn, false)?;
            button_down = false;
            if i + 1 < count {
                sleep_cooperative(gap)?;
            }
        }
        release_modifiers_tracked(&mut pressed_mods)
    })();
    if result.is_err() {
        if button_down {
            let _ = send_button(btn, false);
        }
        let _ = release_modifiers_tracked(&mut pressed_mods);
    }
    result
}

/// Drags from `from` to `to` (physical coordinates) with intermediate steps.
pub fn drag(from: (i32, i32), to: (i32, i32), opts: &DragOpts) -> Result<()> {
    check_cancelled()?;
    let btn = Button::parse(opts.button.as_deref())?;
    let steps = opts.steps.unwrap_or(12).clamp(1, 200) as i32;
    let step_ms = opts.step_ms.unwrap_or(8).min(1_000);
    let hold = opts.hold_ms.unwrap_or(20).min(5_000);
    let mods = resolve_modifiers(&opts.modifiers)?;

    set_cursor(from.0, from.1)?;
    crate::overlay::show_cursor(from.0, from.1, true);
    sleep_cooperative(8)?;
    let mut pressed_mods: Vec<KeyDef> = Vec::new();
    let mut button_down = false;
    let result = (|| -> Result<()> {
        press_modifiers_tracked(&mods, &mut pressed_mods)?;
        if !pressed_mods.is_empty() {
            sleep_cooperative(6)?;
        }
        send_button(btn, true)?;
        button_down = true;
        sleep_cooperative(hold)?;
        for i in 1..=steps {
            check_cancelled()?;
            let t = i as f64 / steps as f64;
            let nx = from.0 + ((to.0 - from.0) as f64 * t).round() as i32;
            let ny = from.1 + ((to.1 - from.1) as f64 * t).round() as i32;
            set_cursor(nx, ny)?;
            crate::overlay::show_cursor(nx, ny, false);
            sleep_cooperative(step_ms)?;
        }
        sleep_cooperative(hold)?;
        send_button(btn, false)?;
        button_down = false;
        release_modifiers_tracked(&mut pressed_mods)
    })();
    if result.is_err() {
        if button_down {
            let _ = send_button(btn, false);
        }
        let _ = release_modifiers_tracked(&mut pressed_mods);
    }
    result
}

/// Mouse wheel: `dy` > 0 up, `dx` > 0 right. Unit = notch (WHEEL_DELTA).
pub fn scroll(x: Option<i32>, y: Option<i32>, dy: i32, dx: i32) -> Result<()> {
    check_cancelled()?;
    if let (Some(x), Some(y)) = (x, y) {
        set_cursor(x, y)?;
        sleep_cooperative(8)?;
    }
    let mut events = Vec::new();
    if dy != 0 {
        let data = (dy.saturating_mul(WHEEL_DELTA as i32)) as u32;
        events.push(mouse_input(0, 0, data, MOUSEEVENTF_WHEEL));
    }
    if dx != 0 {
        let data = (dx.saturating_mul(WHEEL_DELTA as i32)) as u32;
        events.push(mouse_input(0, 0, data, MOUSEEVENTF_HWHEEL));
    }
    send_inputs(&events)
}

/// Relative movement (useful for games or controls that expect raw movement).
pub fn move_relative(dx: i32, dy: i32) -> Result<()> {
    check_cancelled()?;
    send_inputs(&[mouse_input(dx, dy, 0, MOUSEEVENTF_MOVE)])
}

#[cfg(test)]
mod paste_tests {
    use super::*;

    #[test]
    fn paste_normalization_matches_win32_crlf_expectations() {
        assert_eq!(normalize_paste_text("a\nb"), "a\r\nb");
        assert_eq!(normalize_paste_text("a\r\nb"), "a\r\nb");
        assert_eq!(normalize_paste_text("a\rb"), "a\r\nb");
        assert_eq!(normalize_paste_text("a\r\n\nb"), "a\r\n\r\nb");
        assert_eq!(normalize_paste_text("plain"), "plain");
    }
}
