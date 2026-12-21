use windows::Win32::UI::Input::KeyboardAndMouse::{MAPVK_VK_TO_VSC_EX, MapVirtualKeyW};

use crate::error::{JumError, Result};

/// Definición física de una tecla: virtual key + scancode (Set 1) + flag extendida.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyDef {
    pub vk: u16,
    pub scan: u16,
    pub extended: bool,
}

const fn k(vk: u16, scan: u16, extended: bool) -> KeyDef {
    KeyDef { vk, scan, extended }
}

pub fn is_modifier_vk(vk: u16) -> bool {
    matches!(vk, 0x10..=0x12 | 0x5B | 0x5C | 0xA0..=0xA5)
}

impl KeyDef {
    pub fn is_modifier(&self) -> bool {
        is_modifier_vk(self.vk)
    }
}

/// Escancode desde la tabla del layout activo (para letras, dígitos y F-keys).
fn from_vk(vk: u16) -> Result<KeyDef> {
    let raw = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC_EX) };
    let scan = (raw & 0xFF) as u16;
    if scan == 0 {
        return Err(JumError::invalid(format!(
            "no scancode for virtual key 0x{vk:02X}"
        )));
    }
    let mapped_ext = (raw & 0xFF00) == 0xE000;
    Ok(KeyDef {
        vk,
        scan,
        extended: mapped_ext,
    })
}

pub fn lshift() -> KeyDef {
    k(0xA0, 0x2A, false)
}

pub fn lctrl() -> KeyDef {
    k(0xA2, 0x1D, false)
}

pub fn lalt() -> KeyDef {
    k(0xA4, 0x38, false)
}

pub fn enter_key() -> KeyDef {
    k(0x0D, 0x1C, false)
}

pub fn tab_key() -> KeyDef {
    k(0x09, 0x0F, false)
}

/// Resuelve un nombre de tecla (o modificador) a su definición física.
pub fn resolve_key(token: &str) -> Result<KeyDef> {
    let key = token.trim().to_lowercase();
    if key.is_empty() {
        return Err(JumError::invalid("empty key name"));
    }
    if key == "+" || key == "plus" {
        // "plus" se traduce a Shift + OEM_PLUS por el parser de combos.
        return Ok(k(0xBB, 0x0D, false));
    }
    let explicit: Option<KeyDef> = match key.as_str() {
        // Modificadores
        "ctrl" | "control" | "lctrl" | "leftctrl" => Some(k(0xA2, 0x1D, false)),
        "rctrl" | "rightctrl" => Some(k(0xA3, 0x1D, true)),
        "shift" | "lshift" | "leftshift" => Some(k(0xA0, 0x2A, false)),
        "rshift" | "rightshift" => Some(k(0xA1, 0x36, false)),
        "alt" | "lalt" | "leftalt" => Some(k(0xA4, 0x38, false)),
        "ralt" | "altgr" | "rightalt" => Some(k(0xA5, 0x38, true)),
        "win" | "lwin" | "super" | "meta" | "cmd" | "command" | "windows" => {
            Some(k(0x5B, 0x5B, true))
        }
        "rwin" | "rightwin" => Some(k(0x5C, 0x5C, true)),
        // Edición / navegación
        "enter" | "return" => Some(k(0x0D, 0x1C, false)),
        "numpadenter" => Some(k(0x0D, 0x1C, true)),
        "esc" | "escape" => Some(k(0x1B, 0x01, false)),
        "tab" => Some(k(0x09, 0x0F, false)),
        "space" | "spacebar" => Some(k(0x20, 0x39, false)),
        "backspace" | "back" | "bksp" => Some(k(0x08, 0x0E, false)),
        "delete" | "del" => Some(k(0x2E, 0x53, true)),
        "insert" | "ins" => Some(k(0x2D, 0x52, true)),
        "home" => Some(k(0x24, 0x47, true)),
        "end" => Some(k(0x23, 0x4F, true)),
        "pageup" | "pgup" | "prior" => Some(k(0x21, 0x49, true)),
        "pagedown" | "pgdn" | "next" => Some(k(0x22, 0x51, true)),
        "up" | "arrowup" => Some(k(0x26, 0x48, true)),
        "down" | "arrowdown" => Some(k(0x28, 0x50, true)),
        "left" | "arrowleft" => Some(k(0x25, 0x4B, true)),
        "right" | "arrowright" => Some(k(0x27, 0x4D, true)),
        // Toggles / especiales
        "capslock" | "caps" => Some(k(0x14, 0x3A, false)),
        "numlock" => Some(k(0x90, 0x45, false)),
        "scrolllock" => Some(k(0x91, 0x46, false)),
        "printscreen" | "prtsc" | "prtscr" => Some(k(0x2C, 0x37, true)),
        "menu" | "apps" | "contextmenu" => Some(k(0x5D, 0x5D, true)),
        // Simbólicos OEM (layout US; los atajos con Ctrl/Alt suelen ser independientes del layout)
        "minus" | "-" => Some(k(0xBD, 0x0C, false)),
        "equal" | "equals" | "=" => Some(k(0xBB, 0x0D, false)),
        "comma" | "," => Some(k(0xBC, 0x33, false)),
        "period" | "dot" | "." => Some(k(0xBE, 0x34, false)),
        "slash" | "/" => Some(k(0xBF, 0x35, false)),
        "backtick" | "grave" | "`" => Some(k(0xC0, 0x29, false)),
        "bracketleft" | "[" => Some(k(0xDB, 0x1A, false)),
        "backslash" | "\\" => Some(k(0xDC, 0x2B, false)),
        "bracketright" | "]" => Some(k(0xDD, 0x1B, false)),
        "quote" | "'" => Some(k(0xDE, 0x28, false)),
        "semicolon" | ";" => Some(k(0xBA, 0x27, false)),
        // Numpad
        "numpadadd" | "add" => Some(k(0x6B, 0x4E, false)),
        "numpadsubtract" | "subtract" => Some(k(0x6D, 0x4A, false)),
        "numpadmultiply" => Some(k(0x6A, 0x37, false)),
        "numpaddivide" | "numdivide" => Some(k(0x6F, 0x35, true)),
        "numpaddecimal" | "numdecimal" => Some(k(0x6E, 0x53, false)),
        _ => None,
    };
    if let Some(def) = explicit {
        return Ok(def);
    }
    if let Some(rest) = key.strip_prefix("numpad") {
        if rest.len() == 1 && rest.as_bytes()[0].is_ascii_digit() {
            let d = (rest.as_bytes()[0] - b'0') as usize;
            let scans = [
                0x52u16, 0x4F, 0x50, 0x4B, 0x4C, 0x4D, 0x47, 0x48, 0x49, 0x53,
            ];
            return Ok(k(0x60 + d as u16, scans[d], false));
        }
    }
    if let Some(rest) = key.strip_prefix('f') {
        if let Ok(n) = rest.parse::<u16>() {
            if (1..=24).contains(&n) {
                return from_vk(0x70 + (n - 1));
            }
        }
    }
    if key.len() == 1 {
        let b = key.as_bytes()[0];
        if b.is_ascii_lowercase() {
            return from_vk((b - b'a' + b'A') as u16);
        }
        if b.is_ascii_digit() {
            return from_vk(b as u16);
        }
    }
    Err(JumError::invalid(format!(
        "unknown key {token:?}; use names like a-z, 0-9, enter, esc, tab, space, backspace, delete, up/down/left/right, home, end, pageup, pagedown, f1-f12, ctrl, shift, alt, win, plus, minus, comma, period"
    )))
}

/// Combinación ya analizada: modificadores (en orden) + tecla principal.
#[derive(Debug, Clone)]
pub struct Combo {
    pub modifiers: Vec<KeyDef>,
    pub main: KeyDef,
}

/// Analiza combos tipo "ctrl+shift+t", "alt+f4", "win+r", "ctrl+plus", "enter".
pub fn parse_combo(combo: &str) -> Result<Combo> {
    let trimmed = combo.trim();
    if trimmed.is_empty() {
        return Err(JumError::invalid("empty key combo"));
    }
    let mut tokens: Vec<String> = Vec::new();
    let mut plus_key = false;
    for part in trimmed.split('+') {
        let p = part.trim();
        if p.is_empty() {
            plus_key = true;
        } else {
            tokens.push(p.to_lowercase());
        }
    }
    let plus_key = plus_key || tokens.iter().any(|t| t == "plus");
    let tokens: Vec<String> = tokens.into_iter().filter(|t| t != "plus").collect();

    let mut defs: Vec<KeyDef> = Vec::new();
    for t in &tokens {
        defs.push(resolve_key(t)?);
    }

    if plus_key {
        for d in &defs {
            if !d.is_modifier() {
                return Err(JumError::invalid(format!(
                    "in combo {combo:?}, '+' / 'plus' must be the main key; got {tokens:?}"
                )));
            }
        }
        let modifiers_has_shift = defs
            .iter()
            .any(|d| d.vk == 0xA0 || d.vk == 0xA1 || d.vk == 0x10);
        if !modifiers_has_shift {
            defs.push(lshift());
        }
        return Ok(Combo {
            modifiers: defs,
            main: k(0xBB, 0x0D, false),
        });
    }

    let main = defs
        .pop()
        .ok_or_else(|| JumError::invalid("empty key combo"))?;
    if defs.iter().any(|d| !d.is_modifier()) {
        return Err(JumError::invalid(format!(
            "in combo {combo:?}, only the last key may be a non-modifier key (use press(\"a\") then press(\"b\") for sequences)"
        )));
    }
    Ok(Combo {
        modifiers: defs,
        main,
    })
}

/// Resuelve una tecla individual que no sea el alias "plus" (para keyDown/keyUp).
pub fn resolve_single_key(token: &str) -> Result<KeyDef> {
    let t = token.trim();
    if t.eq_ignore_ascii_case("plus") || t == "+" {
        return Err(JumError::invalid(
            "'plus' requires Shift; use press(\"plus\") or keyDown(\"shift\") + keyDown(\"equal\")",
        ));
    }
    resolve_key(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combos() {
        let c = parse_combo("ctrl+shift+t").unwrap();
        assert_eq!(c.main.vk, b'T' as u16);
        assert_eq!(c.modifiers.len(), 2);
        assert_eq!(c.modifiers[0].vk, 0xA2);
        assert_eq!(c.modifiers[1].vk, 0xA0);

        let c = parse_combo("ctrl+plus").unwrap();
        assert_eq!(c.main.vk, 0xBB);
        assert!(c.modifiers.iter().any(|m| m.vk == 0xA0));
        assert!(c.modifiers.iter().any(|m| m.vk == 0xA2));

        let c = parse_combo("ctrl++").unwrap();
        assert_eq!(c.main.vk, 0xBB);
        assert_eq!(c.modifiers.len(), 2);

        let c = parse_combo("alt+f4").unwrap();
        assert_eq!(c.main.vk, 0x73);
        assert_eq!(c.main.scan, 0x3E);

        let c = parse_combo("enter").unwrap();
        assert_eq!(c.main.vk, 0x0D);
        assert!(parse_combo("a+b").is_err());
    }
}
