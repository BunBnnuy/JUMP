use std::mem::size_of;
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

fn sleep_ms(ms: u64) {
    if ms > 0 {
        thread::sleep(Duration::from_millis(ms));
    }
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
    // Se envían wVk + wScan sin KEYEVENTF_SCANCODE: es la forma más compatible con
    // apps WinUI/TSF (Notepad, etc.). El scancode viaja igualmente en el lParam.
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
// Teclado
// ---------------------------------------------------------------------------

/// Pulsa una combinación completa (modificadores abajo → principal abajo/arriba → modificadores arriba).
pub fn press_combo_raw(combo: &Combo, hold_ms: u64, gap_ms: u64) -> Result<()> {
    let mods = &combo.modifiers;
    if !mods.is_empty() {
        let downs: Vec<INPUT> = mods.iter().map(|m| key_input(*m, false)).collect();
        send_inputs(&downs)?;
        sleep_ms(gap_ms);
    }
    send_inputs(&[key_input(combo.main, false)])?;
    sleep_ms(hold_ms);
    send_inputs(&[key_input(combo.main, true)])?;
    if !mods.is_empty() {
        let ups: Vec<INPUT> = mods.iter().rev().map(|m| key_input(*m, true)).collect();
        send_inputs(&ups)?;
    }
    Ok(())
}

pub fn press(combo: &str, opts: &PressOpts) -> Result<()> {
    let parsed = parse_combo(combo)?;
    let hold = opts.hold_ms.unwrap_or(8).min(5_000);
    let gap = opts.gap_ms.unwrap_or(6).min(2_000);
    press_combo_raw(&parsed, hold, gap)
}

pub fn key_down(key: &str) -> Result<()> {
    let def = resolve_single_key(key)?;
    send_inputs(&[key_input(def, false)])
}

pub fn key_up(key: &str) -> Result<()> {
    let def = resolve_single_key(key)?;
    send_inputs(&[key_input(def, true)])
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

fn modifiers_down(mods: &[KeyDef]) -> Result<()> {
    let downs: Vec<INPUT> = mods.iter().map(|m| key_input(*m, false)).collect();
    send_inputs(&downs)
}

fn modifiers_up(mods: &[KeyDef]) -> Result<()> {
    let ups: Vec<INPUT> = mods.iter().rev().map(|m| key_input(*m, true)).collect();
    send_inputs(&ups)
}

fn send_unicode_events(events: &[INPUT], delay_ms: u64, char_breaks: &[usize]) -> Result<()> {
    if delay_ms == 0 {
        for chunk in events.chunks(256) {
            send_inputs(chunk)?;
        }
    } else {
        let mut start = 0usize;
        for &end in char_breaks {
            if end > start {
                send_inputs(&events[start..end])?;
                sleep_ms(delay_ms);
            }
            start = end;
        }
        if start < events.len() {
            send_inputs(&events[start..])?;
        }
    }
    Ok(())
}

/// Escribe texto usando eventos Unicode (independiente del layout), con Enter/Tab reales.
pub fn type_unicode(text: &str, delay_ms: u64) -> Result<()> {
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

/// Escribe texto pegando desde el portapapeles (rápido y fiable para textos largos).
pub fn type_paste(text: &str, restore_clipboard: bool) -> Result<()> {
    let previous = if restore_clipboard {
        clipboard::read_text().ok()
    } else {
        None
    };
    // Los controles Win32 esperan CRLF al pegar texto multilínea (Notepad normaliza, WinForms no).
    let normalized = text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\r\n");
    clipboard::write_text(&normalized)?;
    sleep_ms(30);
    let combo = parse_combo("ctrl+v")?;
    press_combo_raw(&combo, 15, 8)?;
    sleep_ms(140);
    if restore_clipboard {
        if let Some(old) = previous {
            let _ = clipboard::write_text(&old);
        }
    }
    Ok(())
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
    let restore = opts.restore_clipboard.unwrap_or(false);
    match method.as_str() {
        // Tipeo carácter a carácter con paquetes Unicode. 12 ms por defecto: más lento que
        // ráfaga pero fiable en apps WinUI/TSF (Notepad pierde caracteres por debajo de ~8 ms).
        "unicode" | "keys" => type_unicode(text, opts.delay_ms.unwrap_or(12).min(5_000)),
        "paste" | "clipboard" => type_paste(text, restore),
        // auto: pegar por portapapeles (rápido y exacto en la gran mayoría de apps).
        // Si se especifica delayMs, se usa tipeo Unicode con ese retardo.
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
// Ratón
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

/// Mueve el cursor en coordenadas físicas de pantalla.
pub fn move_mouse(x: i32, y: i32, opts: &MoveOpts) -> Result<()> {
    let duration = opts.duration_ms.unwrap_or(0).min(10_000);
    if duration == 0 {
        return set_cursor(x, y);
    }
    let (sx, sy) = cursor_pos()?;
    let steps = ((duration / 10).max(2)) as i32;
    let step_ms = (duration / steps as u64).max(1);
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        let nx = sx + ((x - sx) as f64 * t).round() as i32;
        let ny = sy + ((y - sy) as f64 * t).round() as i32;
        set_cursor(nx, ny)?;
        sleep_ms(step_ms);
    }
    set_cursor(x, y)
}

/// Click en coordenadas físicas de pantalla (soporta botón, doble/triple click y modificadores).
pub fn click(x: i32, y: i32, opts: &ClickOpts) -> Result<()> {
    let btn = Button::parse(opts.button.as_deref())?;
    let count = opts.count.unwrap_or(1).clamp(1, 5);
    let hold = opts.hold_ms.unwrap_or(10).min(5_000);
    let gap = opts.gap_ms.unwrap_or(45).min(5_000);
    let mods = resolve_modifiers(&opts.modifiers)?;

    set_cursor(x, y)?;
    sleep_ms(8);
    if !mods.is_empty() {
        modifiers_down(&mods)?;
        sleep_ms(6);
    }
    let mut result = Ok(());
    for i in 0..count {
        if let Err(e) = send_button(btn, true) {
            result = Err(e);
            break;
        }
        sleep_ms(hold);
        if let Err(e) = send_button(btn, false) {
            result = Err(e);
            break;
        }
        if i + 1 < count {
            sleep_ms(gap);
        }
    }
    if !mods.is_empty() {
        let up_res = modifiers_up(&mods);
        if result.is_ok() {
            result = up_res;
        }
    }
    result
}

/// Arrastra desde `from` hasta `to` (coordenadas físicas) con pasos intermedios.
pub fn drag(from: (i32, i32), to: (i32, i32), opts: &DragOpts) -> Result<()> {
    let btn = Button::parse(opts.button.as_deref())?;
    let steps = opts.steps.unwrap_or(12).clamp(1, 200) as i32;
    let step_ms = opts.step_ms.unwrap_or(8).min(1_000);
    let hold = opts.hold_ms.unwrap_or(20).min(5_000);
    let mods = resolve_modifiers(&opts.modifiers)?;

    set_cursor(from.0, from.1)?;
    crate::overlay::show_cursor(from.0, from.1, true);
    sleep_ms(8);
    if !mods.is_empty() {
        modifiers_down(&mods)?;
        sleep_ms(6);
    }
    let result = (|| -> Result<()> {
        send_button(btn, true)?;
        sleep_ms(hold);
        for i in 1..=steps {
            let t = i as f64 / steps as f64;
            let nx = from.0 + ((to.0 - from.0) as f64 * t).round() as i32;
            let ny = from.1 + ((to.1 - from.1) as f64 * t).round() as i32;
            set_cursor(nx, ny)?;
            crate::overlay::show_cursor(nx, ny, false);
            sleep_ms(step_ms);
        }
        sleep_ms(hold);
        send_button(btn, false)
    })();
    if !mods.is_empty() {
        let up_res = modifiers_up(&mods);
        if result.is_ok() {
            return up_res;
        }
    }
    result
}

/// Rueda del ratón: `dy` > 0 hacia arriba, `dx` > 0 hacia la derecha. Unidad = notch (WHEEL_DELTA).
pub fn scroll(x: Option<i32>, y: Option<i32>, dy: i32, dx: i32) -> Result<()> {
    if let (Some(x), Some(y)) = (x, y) {
        set_cursor(x, y)?;
        sleep_ms(8);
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

/// Movimiento relativo (útil para juegos o controles que esperan movimiento crudo).
pub fn move_relative(dx: i32, dy: i32) -> Result<()> {
    send_inputs(&[mouse_input(dx, dy, 0, MOUSEEVENTF_MOVE)])
}
