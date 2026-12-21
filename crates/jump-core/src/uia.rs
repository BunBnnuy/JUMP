//! Lightweight UI Automation (UIA) inspection to locate fields/buttons without screenshots.
//!
//! Returns a compact list of interactive elements (edit, button, combobox, checkbox, radio,
//! tabitem, listitem, menuitem, dataitem, ...) and visible texts, with their name, value, and rectangle
//! in physical pixels. Includes:
//! - deduplication of WinForms mirror controls (same role + same rect) and filtering of window
//!   chrome (Minimize/Maximize/Close...);
//! - filters by role/name/value/state (`UiaFilter`);
//! - last-snapshot cache so `click`/`setValue`/`invoke` by id do not rescan the tree;
//! - `find_labeled_field` to associate a visible label with its nearest editable field.

use std::ffi::c_void;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
    IUIAutomationValuePattern, TreeScope_Descendants, UIA_InvokePatternId, UIA_ValuePatternId,
};
use windows::core::BSTR;

use crate::error::{JumError, Result, Win32Ext};
use crate::types::{Rect, UiaFilter, contains_ci};

const MAX_SCAN: usize = 300;
/// Cap on candidate elements collected before deduplicating/filtering.
const MAX_RAW: usize = 420;
/// Hard cap on raw nodes inspected while walking a window tree.
const MAX_NODES_VISITED: usize = 2_000;
/// Maximum stored length for a raw control value before output truncation.
const MAX_RAW_VALUE_CHARS: usize = 4_096;
/// Maximum age of the cached snapshot used by `element_info` (ids are refreshed with `tree`).
const SNAPSHOT_TTL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiaElement {
    /// Id for `jump.uia.click(id)` / `invoke(id)` / `setValue(id, value)`.
    pub id: usize,
    /// button, edit, combobox, checkbox, radio, tabitem, listitem, menuitem, dataitem, text, ...
    pub role: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Rectangle in physical screen pixels.
    pub rect: Rect,
    pub enabled: bool,
    pub focused: bool,
    /// True when the control is a password/secret field. Not serialized; callers use it to
    /// avoid echoing values back to scripts or clients.
    #[serde(skip)]
    pub protected: bool,
}

#[derive(Debug, Clone)]
pub enum InvokeOutcome {
    Invoked { name: String },
    FallbackClick { name: String, rect: Rect },
}

#[derive(Debug, Clone)]
pub enum SetValueOutcome {
    Set { name: String, value: String },
    /// ValuePattern was unavailable; the caller may type into the field via keyboard. `protected`
    /// tells the caller not to echo the value back in the response.
    FallbackKeys { name: String, rect: Rect, protected: bool },
}

fn hwnd_from_id(id: i64) -> HWND {
    HWND(id as isize as *mut c_void)
}

fn role_name(ct: i32) -> &'static str {
    match ct {
        50000 => "button",
        50001 => "calendar",
        50002 => "checkbox",
        50003 => "combobox",
        50004 => "edit",
        50005 => "link",
        50006 => "image",
        50007 => "listitem",
        50008 => "list",
        50009 => "menu",
        50010 => "menubar",
        50011 => "menuitem",
        50012 => "progressbar",
        50013 => "radio",
        50014 => "scrollbar",
        50015 => "slider",
        50016 => "spinner",
        50017 => "statusbar",
        50018 => "tab",
        50019 => "tabitem",
        50020 => "text",
        50021 => "toolbar",
        50022 => "tooltip",
        50023 => "tree",
        50024 => "treeitem",
        50025 => "custom",
        50026 => "group",
        50027 => "thumb",
        50028 => "datagrid",
        50029 => "dataitem",
        50030 => "document",
        50031 => "splitbutton",
        50032 => "window",
        50033 => "pane",
        50034 => "header",
        50035 => "headeritem",
        50036 => "table",
        50037 => "titlebar",
        50038 => "separator",
        _ => "other",
    }
}

fn is_interactive(ct: i32) -> bool {
    matches!(
        ct,
        50000
            | 50002
            | 50003
            | 50004
            | 50005
            | 50007
            | 50011
            | 50013
            | 50015
            | 50016
            | 50019
            | 50024
            | 50029
            | 50031
    )
}

/// Window chrome noise (title bar buttons / system menu) that adds
/// nothing for the model. Exact matches only so as not to hide legitimate buttons like "Sign out".
fn is_chrome(name: &str) -> bool {
    let n = name.trim().to_lowercase();
    matches!(
        n.as_str(),
        "minimize"
            | "maximize"
            | "restore"
            | "close"
            | "minimizar"
            | "maximizar"
            | "restaurar"
            | "cerrar"
            | "system"
            | "sistema"
            | "open system menu"
            | "abrir menú del sistema"
    )
}

fn check_cancelled() -> Result<()> {
    if crate::control::cancelled() {
        return Err(JumError::msg("UIA operation cancelled"));
    }
    Ok(())
}

/// Names that commonly identify secret-bearing fields even when the app forgets `IsPassword`.
fn is_sensitive_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    if lower.contains("password")
        || lower.contains("passwd")
        || lower.contains("contraseña")
        || lower.contains("contrasena")
        || lower.contains("passphrase")
        || lower.contains("apikey")
        || lower.contains("api key")
    {
        return true;
    }
    let normalized: String = lower
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    normalized.split_whitespace().any(|word| {
        matches!(
            word,
            "pwd" | "pin" | "passcode" | "secret" | "token" | "cvv" | "cvc" | "ssn"
        )
    })
}

fn element_is_protected(el: &IUIAutomationElement) -> bool {
    unsafe {
        el.CurrentIsPassword()
            .map(|b| b.as_bool())
            .unwrap_or(false)
    }
}

fn with_uia<T>(f: impl FnOnce(&IUIAutomation) -> Result<T>) -> Result<T> {
    check_cancelled()?;
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let initialized = hr.is_ok();
        let out = (|| -> Result<T> {
            let automation: IUIAutomation =
                CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                    .ctx("CoCreateInstance(CUIAutomation)")?;
            f(&automation)
        })();
        if initialized {
            CoUninitialize();
        }
        out
    }
}

#[derive(Debug, Clone)]
struct RawEl {
    ct: i32,
    name: String,
    value: Option<String>,
    rect: Rect,
    enabled: bool,
    focused: bool,
    protected: bool,
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    s.chars().take(max).collect()
}

/// Walks the window's control view, deduplicates mirror controls, and returns the
/// candidates (COM element + raw data) up to `MAX_RAW`.
fn collect_entries(
    automation: &IUIAutomation,
    hwnd_id: i64,
    include_text: bool,
) -> Result<Vec<(IUIAutomationElement, RawEl)>> {
    check_cancelled()?;
    unsafe {
        let root = automation
            .ElementFromHandle(hwnd_from_id(hwnd_id))
            .ctx("UIA ElementFromHandle")?;
        let condition = automation
            .ControlViewCondition()
            .ctx("UIA ControlViewCondition")?;
        let array = root
            .FindAll(TreeScope_Descendants, &condition)
            .ctx("UIA FindAll")?;
        let total = array.Length().unwrap_or(0).max(0) as usize;
        let total = total.min(MAX_NODES_VISITED);
        let mut out: Vec<(IUIAutomationElement, RawEl)> = Vec::new();
        for i in 0..total {
            if i % 64 == 0 {
                check_cancelled()?;
            }
            if out.len() >= MAX_RAW {
                break;
            }
            let Ok(el) = array.GetElement(i as i32) else {
                continue;
            };
            let ct = el.CurrentControlType().map(|c| c.0).unwrap_or(0);
            let interactive = is_interactive(ct);
            let is_text = ct == 50020;
            if !(interactive || (include_text && is_text)) {
                continue;
            }
            if el
                .CurrentIsOffscreen()
                .map(|b| b.as_bool())
                .unwrap_or(false)
            {
                continue;
            }
            let name = el
                .CurrentName()
                .map(|b| b.display().to_string())
                .unwrap_or_default()
                .trim()
                .to_string();
            if name.starts_with("System.Windows.Automation.") || is_chrome(&name) {
                continue;
            }
            let rect = match el.CurrentBoundingRectangle() {
                Ok(RECT {
                    left,
                    top,
                    right,
                    bottom,
                }) => Rect {
                    x: left,
                    y: top,
                    width: right - left,
                    height: bottom - top,
                },
                Err(_) => Rect::default(),
            };
            if rect.width <= 0 || rect.height <= 0 {
                continue;
            }
            if is_text {
                if name.is_empty() || name.chars().count() > 160 {
                    continue;
                }
            } else if name.is_empty() && !matches!(ct, 50004 | 50003 | 50016 | 50015) {
                // Unnamed buttons/etc. are not reliably actionable; edits may lack a name.
                continue;
            }
            let protected = element_is_protected(&el) || is_sensitive_name(&name);
            let value = if !protected && matches!(ct, 50004 | 50003 | 50016 | 50015) {
                el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .ok()
                    .and_then(|vp| vp.CurrentValue().ok())
                    .map(|b| clip_chars(&b.display().to_string(), MAX_RAW_VALUE_CHARS))
                    .filter(|s| !s.is_empty())
            } else {
                None
            };
            let enabled = el.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(true);
            let focused = el
                .CurrentHasKeyboardFocus()
                .map(|b| b.as_bool())
                .unwrap_or(false);
            let raw = RawEl {
                ct,
                name,
                value,
                rect,
                enabled,
                focused,
                protected,
            };

            // Dedupe: WinForms often exposes the same control twice (outer/inner) with the
            // same role and rect. We merge them keeping the most informative name/value.
            if let Some((_, prev)) = out.iter_mut().find(|(_, p)| {
                p.ct == raw.ct
                    && p.rect == raw.rect
                    && (p.name == raw.name || p.name.is_empty() || raw.name.is_empty())
            }) {
                if prev.name.is_empty() && !raw.name.is_empty() {
                    prev.name = raw.name;
                }
                prev.protected |= raw.protected;
                if prev.protected {
                    prev.value = None;
                } else if prev.value.is_none() {
                    prev.value = raw.value;
                }
                prev.focused |= raw.focused;
                prev.enabled &= raw.enabled;
                continue;
            }
            out.push((el, raw));
        }
        Ok(out)
    }
}

fn filter_probes_value(filter: &UiaFilter) -> bool {
    filter.equals.is_some()
        || filter
            .value
            .as_deref()
            .is_some_and(|pattern| !pattern.is_empty())
        || filter
            .contains
            .as_deref()
            .is_some_and(|pattern| !pattern.is_empty())
}

fn matches_filter(raw: &RawEl, filter: &UiaFilter) -> bool {
    if raw.protected && filter_probes_value(filter) {
        // Never let value filters or equality probes reveal protected field contents.
        return false;
    }
    if let Some(role) = &filter.role {
        if !role.contains_ci(role_name(raw.ct)) {
            return false;
        }
    }
    if let Some(name) = &filter.name {
        if !name.is_empty() && !contains_ci(&raw.name, name) {
            return false;
        }
    }
    if let Some(want) = &filter.equals {
        if raw.value.as_deref().unwrap_or("") != want.as_str() {
            return false;
        }
    }
    if let Some(pat) = filter.contains.as_ref().or(filter.value.as_ref()) {
        if !pat.is_empty() && !contains_ci(raw.value.as_deref().unwrap_or(""), pat) {
            return false;
        }
    }
    if let Some(enabled) = filter.enabled {
        if raw.enabled != enabled {
            return false;
        }
    }
    if let Some(focused) = filter.focused {
        if raw.focused != focused {
            return false;
        }
    }
    true
}

/// Applies the filter to the collected entries and assigns ids 1..n (in tree order).
fn filter_entries(
    entries: &[(IUIAutomationElement, RawEl)],
    filter: &UiaFilter,
) -> Vec<(usize, UiaElement)> {
    let interactive_only = filter.interactive_only.unwrap_or(false);
    let include_text = filter.include_text.unwrap_or(true) && !interactive_only;
    let max_elements = filter.max_elements.unwrap_or(80).clamp(1, MAX_SCAN);
    let mut out: Vec<(usize, UiaElement)> = Vec::new();
    for (idx, (_, raw)) in entries.iter().enumerate() {
        if raw.ct == 50020 && !include_text {
            continue;
        }
        if interactive_only && !is_interactive(raw.ct) {
            continue;
        }
        if !matches_filter(raw, filter) {
            continue;
        }
        let id = out.len() + 1;
        out.push((
            idx,
            UiaElement {
                id,
                role: role_name(raw.ct).to_string(),
                name: truncate_chars(&raw.name, 200),
                value: raw.value.as_deref().map(|v| truncate_chars(v, 200)),
                rect: raw.rect,
                enabled: raw.enabled,
                focused: raw.focused,
                protected: raw.protected,
            },
        ));
        if out.len() >= max_elements {
            break;
        }
    }
    out
}

fn collect_filtered(
    automation: &IUIAutomation,
    hwnd_id: i64,
    filter: &UiaFilter,
) -> Result<Vec<UiaElement>> {
    let interactive_only = filter.interactive_only.unwrap_or(false);
    let include_text = filter.include_text.unwrap_or(true) && !interactive_only;
    let entries = collect_entries(automation, hwnd_id, include_text)?;
    Ok(filter_entries(&entries, filter)
        .into_iter()
        .map(|(_, el)| el)
        .collect())
}

// ---------------------------------------------------------------------------
// Snapshot cache
// ---------------------------------------------------------------------------

struct Snapshot {
    hwnd: i64,
    filter: UiaFilter,
    elements: Vec<UiaElement>,
    created: Instant,
}

static SNAPSHOT: Mutex<Option<Snapshot>> = Mutex::new(None);

fn store_snapshot(hwnd_id: i64, filter: &UiaFilter, elements: &[UiaElement]) {
    let mut guard = SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(Snapshot {
        hwnd: hwnd_id,
        filter: filter.clone(),
        elements: elements.to_vec(),
        created: Instant::now(),
    });
}

fn load_snapshot(hwnd_id: i64) -> Option<(UiaFilter, Vec<UiaElement>)> {
    let guard = SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner());
    let snap = guard.as_ref()?;
    if snap.hwnd == hwnd_id && snap.created.elapsed() <= SNAPSHOT_TTL {
        Some((snap.filter.clone(), snap.elements.clone()))
    } else {
        None
    }
}

/// Drops the cached UIA snapshot (intended for batch finalization).
pub fn clear_cache() {
    let mut guard = SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner());
    *guard = None;
}

fn default_filter() -> UiaFilter {
    UiaFilter {
        include_text: Some(true),
        max_elements: Some(MAX_SCAN),
        ..Default::default()
    }
}

/// Compact window tree according to the filter; saves the snapshot for actions by id.
pub fn dump_tree(hwnd_id: i64, filter: &UiaFilter) -> Result<Vec<UiaElement>> {
    let elements = with_uia(|automation| collect_filtered(automation, hwnd_id, filter))?;
    store_snapshot(hwnd_id, filter, &elements);
    Ok(elements)
}

/// Cached info for an element (if the snapshot is still valid); otherwise re-scans with the
/// default filter (no filters) and updates the snapshot.
pub fn element_info(hwnd_id: i64, id: usize) -> Result<UiaElement> {
    if id == 0 {
        return Err(JumError::invalid(
            "UIA element id must be >= 1 (ids come from jump.uia.tree() / jump.uia.find())",
        ));
    }
    if let Some((_, els)) = load_snapshot(hwnd_id) {
        if let Some(el) = els.get(id - 1) {
            return Ok(el.clone());
        }
    }
    let filter = default_filter();
    let elements = with_uia(|automation| collect_filtered(automation, hwnd_id, &filter))?;
    store_snapshot(hwnd_id, &filter, &elements);
    elements.get(id - 1).cloned().ok_or_else(|| {
        JumError::NotFound(format!(
            "UIA element id {id} not found (UI changed or id out of range; call jump.uia.tree() again)"
        ))
    })
}

/// Finds the COM element corresponding to an id from the last snapshot (or the default tree).
fn find_target_com(
    automation: &IUIAutomation,
    hwnd_id: i64,
    id: usize,
) -> Result<(IUIAutomationElement, UiaElement)> {
    if id == 0 {
        return Err(JumError::invalid(
            "UIA element id must be >= 1 (ids come from jump.uia.tree())",
        ));
    }
    let filter = load_snapshot(hwnd_id)
        .map(|(f, _)| f)
        .unwrap_or_else(default_filter);
    let interactive_only = filter.interactive_only.unwrap_or(false);
    let include_text = filter.include_text.unwrap_or(true) && !interactive_only;
    let entries = collect_entries(automation, hwnd_id, include_text)?;
    let filtered = filter_entries(&entries, &filter);
    let (entry_idx, info) = filtered
        .into_iter()
        .find(|(_, info)| info.id == id)
        .ok_or_else(|| {
            JumError::NotFound(format!(
                "UIA element id {id} not found (UI changed or id out of range; call jump.uia.tree() again)"
            ))
        })?;
    Ok((entries[entry_idx].0.clone(), info))
}

/// Tries InvokePattern; if unsupported, returns the rect for a mouse click.
pub fn invoke(hwnd_id: i64, id: usize) -> Result<InvokeOutcome> {
    check_cancelled()?;
    with_uia(|automation| {
        let (el, info) = find_target_com(automation, hwnd_id, id)?;
        let pattern =
            unsafe { el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) };
        if let Ok(invoke) = pattern {
            if unsafe { invoke.Invoke() }.is_ok() {
                return Ok(InvokeOutcome::Invoked { name: info.name });
            }
        }
        Ok(InvokeOutcome::FallbackClick {
            name: info.name,
            rect: info.rect,
        })
    })
}

/// Tries ValuePattern.SetValue; if unsupported, returns the rect for keyboard typing.
/// Writes are always attempted, but responses never echo values for protected fields.
pub fn set_value(hwnd_id: i64, id: usize, value: &str) -> Result<SetValueOutcome> {
    check_cancelled()?;
    with_uia(|automation| {
        let (el, info) = find_target_com(automation, hwnd_id, id)?;
        let protected = element_is_protected(&el) || is_sensitive_name(&info.name);
        let pattern =
            unsafe { el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) };
        if let Ok(vp) = pattern {
            let bstr = BSTR::from(value);
            if unsafe { vp.SetValue(&bstr) }.is_ok() {
                return Ok(SetValueOutcome::Set {
                    name: info.name,
                    value: if protected {
                        String::new()
                    } else {
                        value.to_string()
                    },
                });
            }
        }
        Ok(SetValueOutcome::FallbackKeys {
            name: info.name,
            rect: info.rect,
            protected,
        })
    })
}

// ---------------------------------------------------------------------------
// Label -> field (uia.fill)
// ---------------------------------------------------------------------------

fn norm_label(s: &str) -> String {
    let lower = s.to_lowercase().replace('&', "");
    lower
        .trim()
        .trim_end_matches(|c: char| c == ':' || c == '*' || c == '：' || c.is_whitespace())
        .trim()
        .to_string()
}

fn is_field_role(role: &str) -> bool {
    matches!(role, "edit" | "combobox" | "spinner" | "slider")
}

/// Finds the visible label containing `label` and returns the nearest editable field
/// (same row to the right, below aligned, or same row to the left). Updates the
/// snapshot so the returned id works with `setValue`/`click`.
pub fn find_labeled_field(hwnd_id: i64, label: &str) -> Result<Option<(UiaElement, UiaElement)>> {
    check_cancelled()?;
    let needle = norm_label(label);
    if needle.is_empty() {
        return Err(JumError::invalid("uia.fill: empty label"));
    }
    let els = with_uia(|automation| collect_filtered(automation, hwnd_id, &default_filter()))?;
    store_snapshot(hwnd_id, &default_filter(), &els);

    // 1) Visible labels (role text) whose normalized name matches/contains `needle`.
    let mut labels: Vec<(u8, usize, &UiaElement)> = Vec::new();
    for e in els.iter() {
        if e.role != "text" || e.name.is_empty() {
            continue;
        }
        let n = norm_label(&e.name);
        if n.is_empty() {
            continue;
        }
        if n == needle {
            labels.push((0, n.chars().count(), e));
        } else if n.contains(&needle) {
            labels.push((1, n.chars().count(), e));
        }
    }
    labels.sort_by_key(|(kind, len, e)| (*kind, *len, e.id));

    for (_, _, lab) in &labels {
        if let Some((_, field)) = best_field_for(&els, lab) {
            return Ok(Some((field.clone(), (*lab).clone())));
        }
    }

    // 2) Fallback: the field itself has `label` in its accessible name (e.g. edit "User").
    for e in &els {
        if is_field_role(&e.role) && e.enabled && !e.name.is_empty() {
            let n = norm_label(&e.name);
            if n == needle || n.contains(&needle) {
                return Ok(Some((e.clone(), e.clone())));
            }
        }
    }
    Ok(None)
}

fn best_field_for<'a>(els: &'a [UiaElement], lab: &UiaElement) -> Option<(u8, &'a UiaElement)> {
    let lr = lab.rect;
    let lc = lr.center();
    let mut best: Option<(u8, i64, usize)> = None;
    for (idx, f) in els.iter().enumerate() {
        if !is_field_role(&f.role) || !f.enabled || f.rect.is_empty() || f.id == lab.id {
            continue;
        }
        let fr = f.rect;
        let fc = fr.center();
        let v_overlap = (lr.bottom().min(fr.bottom()) - lr.y.max(fr.y)).max(0);
        let min_h = lr.height.min(fr.height).max(1);
        let same_row = v_overlap * 2 >= min_h || (lc.y - fc.y).abs() <= 12;
        let mut cat = 9u8;
        let mut score = i64::MAX;
        if same_row && fr.x >= lr.right() - 8 {
            cat = 0;
            let gap = (fr.x - lr.right()).max(0) as i64;
            score = gap * 2 + (lc.y - fc.y).abs() as i64;
        } else if fr.y >= lr.bottom() - 6 {
            let gap = (fr.y - lr.bottom()).max(0) as i64;
            let hgap = if fr.x < lr.right() && fr.right() > lr.x {
                0
            } else {
                (fr.x - lr.x).abs() as i64
            };
            if hgap <= 140 {
                cat = 1;
                score = gap * 2 + hgap;
            }
        }
        if cat == 9 && same_row && fr.right() <= lr.x + 8 {
            cat = 2;
            let gap = (lr.x - fr.right()).max(0) as i64;
            score = gap * 2 + (lc.y - fc.y).abs() as i64;
        }
        if cat < 9 && best.map(|(bc, bs, _)| (cat, score) < (bc, bs)).unwrap_or(true) {
            best = Some((cat, score, idx));
        }
    }
    best.map(|(cat, _, idx)| (cat, &els[idx]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(protected: bool, value: Option<&str>) -> RawEl {
        RawEl {
            ct: 50004,
            name: "Password".to_string(),
            value: value.map(str::to_string),
            rect: Rect {
                x: 0,
                y: 0,
                width: 100,
                height: 20,
            },
            enabled: true,
            focused: false,
            protected,
        }
    }

    #[test]
    fn sensitive_names_are_detected_without_matching_ordinary_words() {
        assert!(is_sensitive_name("Password"));
        assert!(is_sensitive_name("Contraseña"));
        assert!(is_sensitive_name("API Key"));
        assert!(is_sensitive_name("PIN code"));
        assert!(is_sensitive_name("Access token"));
        assert!(!is_sensitive_name("Typing area"));
        assert!(!is_sensitive_name("Shipping address"));
        assert!(!is_sensitive_name("Username"));
    }

    #[test]
    fn value_filters_never_match_protected_fields() {
        let field = raw(true, None);
        let filter = UiaFilter {
            equals: Some(String::new()),
            ..Default::default()
        };
        assert!(!matches_filter(&field, &filter));
        let filter = UiaFilter {
            contains: Some("secret".to_string()),
            ..Default::default()
        };
        assert!(!matches_filter(&field, &filter));
        let filter = UiaFilter {
            value: Some("secret".to_string()),
            ..Default::default()
        };
        assert!(!matches_filter(&field, &filter));
    }

    #[test]
    fn non_value_filters_still_find_protected_fields() {
        let field = raw(true, None);
        let filter = UiaFilter {
            name: Some("pass".to_string()),
            role: Some(crate::types::StringList::One("edit".to_string())),
            ..Default::default()
        };
        assert!(matches_filter(&field, &filter));
        assert!(!filter_probes_value(&filter));
    }

    #[test]
    fn protected_fields_never_expose_values_and_truncation_is_bounded() {
        let field = raw(true, None);
        assert_eq!(field.value, None);
        assert!(filter_probes_value(&UiaFilter {
            equals: Some("x".to_string()),
            ..Default::default()
        }));
        assert_eq!(truncate_chars("abcdef", 3), "abc…");
        assert_eq!(clip_chars("abcdef", 3), "abc");

        // The protection flag is internal: serialized responses never contain it or a value.
        let el = UiaElement {
            id: 1,
            role: "edit".to_string(),
            name: "Password".to_string(),
            value: None,
            rect: Rect {
                x: 0,
                y: 0,
                width: 100,
                height: 20,
            },
            enabled: true,
            focused: false,
            protected: true,
        };
        let json = serde_json::to_string(&el).expect("serialize element");
        assert!(!json.contains("secret"));
        assert!(!json.contains("protected"));
        assert!(!json.contains("\"value\""));
        assert!(json.contains("\"name\":\"Password\""));
    }
}
