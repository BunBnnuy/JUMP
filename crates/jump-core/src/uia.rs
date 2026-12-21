//! Inspección ligera de UI Automation (UIA) para localizar campos/botones sin capturas de pantalla.
//!
//! Devuelve una lista compacta de elementos interactivos (edit, button, combobox, checkbox, radio,
//! tabitem, listitem, menuitem, dataitem, ...) y textos visibles, con su nombre, valor y rectángulo
//! en píxeles físicos. Incluye:
//! - deduplicación de controles espejo de WinForms (mismo rol + mismo rect) y filtrado de chrome
//!   de ventana (Minimize/Maximize/Close...);
//! - filtros por rol/nombre/valor/estado (`UiaFilter`);
//! - caché del último snapshot para que `click`/`setValue`/`invoke` por id no re-ecorran el árbol;
//! - `find_labeled_field` para asociar una etiqueta visible con su campo editable más cercano.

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
/// Tope de elementos candidatos recogidos antes de deduplicar/filtrar.
const MAX_RAW: usize = 420;
/// Edad máxima del snapshot cacheado usado por `element_info` (los ids se refrescan con `tree`).
const SNAPSHOT_TTL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiaElement {
    /// Id para `jump.uia.click(id)` / `invoke(id)` / `setValue(id, valor)`.
    pub id: usize,
    /// button, edit, combobox, checkbox, radio, tabitem, listitem, menuitem, dataitem, text, ...
    pub role: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Rectángulo en píxeles físicos de pantalla.
    pub rect: Rect,
    pub enabled: bool,
    pub focused: bool,
}

#[derive(Debug, Clone)]
pub enum InvokeOutcome {
    Invoked { name: String },
    FallbackClick { name: String, rect: Rect },
}

#[derive(Debug, Clone)]
pub enum SetValueOutcome {
    Set { name: String, value: String },
    FallbackKeys { name: String, rect: Rect },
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

/// Ruido de chrome de ventana (botones de la barra de título / menú de sistema) que no aporta
/// nada al modelo. Solo coincidencias exactas para no ocultar botones legítimos como "Cerrar sesión".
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

fn with_uia<T>(f: impl FnOnce(&IUIAutomation) -> Result<T>) -> Result<T> {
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
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

/// Recorre la vista de controles de la ventana, deduplica controles espejo y devuelve los
/// candidatos (elemento COM + datos crudos) hasta `MAX_RAW`.
fn collect_entries(
    automation: &IUIAutomation,
    hwnd_id: i64,
    include_text: bool,
) -> Result<Vec<(IUIAutomationElement, RawEl)>> {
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
        let total = array.Length().unwrap_or(0);
        let mut out: Vec<(IUIAutomationElement, RawEl)> = Vec::new();
        for i in 0..total {
            if out.len() >= MAX_RAW {
                break;
            }
            let Ok(el) = array.GetElement(i) else {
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
                // Botones/etc. sin nombre no son accionables de forma fiable; los edits sí pueden no tenerlo.
                continue;
            }
            let value = if matches!(ct, 50004 | 50003 | 50016 | 50015) {
                el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .ok()
                    .and_then(|vp| vp.CurrentValue().ok())
                    .map(|b| b.display().to_string())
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
            };

            // Dedupe: WinForms suele exponer el mismo control dos veces (externo/interno) con el
            // mismo rol y rect. Fusionamos conservando el nombre/valor más informativo.
            if let Some((_, prev)) = out.iter_mut().find(|(_, p)| {
                p.ct == raw.ct
                    && p.rect == raw.rect
                    && (p.name == raw.name || p.name.is_empty() || raw.name.is_empty())
            }) {
                if prev.name.is_empty() && !raw.name.is_empty() {
                    prev.name = raw.name;
                }
                if prev.value.is_none() {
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

fn matches_filter(raw: &RawEl, filter: &UiaFilter) -> bool {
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

/// Aplica el filtro sobre las entradas recolectadas y asigna ids 1..n (en orden de árbol).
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

fn default_filter() -> UiaFilter {
    UiaFilter {
        include_text: Some(true),
        max_elements: Some(MAX_SCAN),
        ..Default::default()
    }
}

/// Árbol compacto de la ventana según el filtro; guarda el snapshot para acciones por id.
pub fn dump_tree(hwnd_id: i64, filter: &UiaFilter) -> Result<Vec<UiaElement>> {
    let elements = with_uia(|automation| collect_filtered(automation, hwnd_id, filter))?;
    store_snapshot(hwnd_id, filter, &elements);
    Ok(elements)
}

/// Info cacheada de un elemento (si el snapshot sigue vigente); si no, re-escanea con el filtro
/// por defecto (sin filtros) y actualiza el snapshot.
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

/// Busca el elemento COM correspondiente a un id del último snapshot (o del árbol por defecto).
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

/// Intenta InvokePattern; si no está soportado, devuelve el rect para hacer click con el ratón.
pub fn invoke(hwnd_id: i64, id: usize) -> Result<InvokeOutcome> {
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

/// Intenta ValuePattern.SetValue; si no está soportado, devuelve el rect para escribir con teclado.
pub fn set_value(hwnd_id: i64, id: usize, value: &str) -> Result<SetValueOutcome> {
    with_uia(|automation| {
        let (el, info) = find_target_com(automation, hwnd_id, id)?;
        let pattern =
            unsafe { el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) };
        if let Ok(vp) = pattern {
            let bstr = BSTR::from(value);
            if unsafe { vp.SetValue(&bstr) }.is_ok() {
                return Ok(SetValueOutcome::Set {
                    name: info.name,
                    value: value.to_string(),
                });
            }
        }
        Ok(SetValueOutcome::FallbackKeys {
            name: info.name,
            rect: info.rect,
        })
    })
}

// ---------------------------------------------------------------------------
// Etiqueta -> campo (uia.fill)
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

/// Busca la etiqueta visible que contiene `label` y devuelve el campo editable más cercano
/// (misma fila a la derecha, debajo alineado, o misma fila a la izquierda). Actualiza el
/// snapshot para que el id devuelto sirva en `setValue`/`click`.
pub fn find_labeled_field(hwnd_id: i64, label: &str) -> Result<Option<(UiaElement, UiaElement)>> {
    let needle = norm_label(label);
    if needle.is_empty() {
        return Err(JumError::invalid("uia.fill: empty label"));
    }
    let els = with_uia(|automation| collect_filtered(automation, hwnd_id, &default_filter()))?;
    store_snapshot(hwnd_id, &default_filter(), &els);

    // 1) Etiquetas visibles (rol text) cuyo nombre normalizado coincide/contiene `needle`.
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

    // 2) Fallback: el propio campo tiene `label` en su nombre accesible (p. ej. edit "Usuario").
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
