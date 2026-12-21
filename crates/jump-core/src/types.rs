use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub fn right(&self) -> i32 {
        self.x.saturating_add(self.width)
    }

    pub fn bottom(&self) -> i32 {
        self.y.saturating_add(self.height)
    }

    pub fn is_empty(&self) -> bool {
        self.width <= 0 || self.height <= 0
    }

    pub fn center(&self) -> Point {
        Point {
            x: self.x + self.width / 2,
            y: self.y + self.height / 2,
        }
    }

    pub fn contains(&self, p: Point) -> bool {
        p.x >= self.x && p.x < self.right() && p.y >= self.y && p.y < self.bottom()
    }

    /// Intersección con otro rectángulo; None si no se solapan.
    pub fn intersect(&self, other: &Rect) -> Option<Rect> {
        let x1 = self.x.max(other.x);
        let y1 = self.y.max(other.y);
        let x2 = self.right().min(other.right());
        let y2 = self.bottom().min(other.bottom());
        if x2 > x1 && y2 > y1 {
            Some(Rect {
                x: x1,
                y: y1,
                width: x2 - x1,
                height: y2 - y1,
            })
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MonitorSel {
    Index(usize),
    Name(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorInfo {
    pub index: usize,
    pub name: String,
    pub device: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub work: Rect,
    pub primary: bool,
    pub dpi: u32,
    pub scale: f64,
}

/// Uno o varios textos (acepta `"edit"` o `["edit", "combobox"]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StringList {
    One(String),
    Many(Vec<String>),
}

impl StringList {
    pub fn contains_ci(&self, value: &str) -> bool {
        let v = value.to_lowercase();
        match self {
            StringList::One(s) => s.to_lowercase() == v,
            StringList::Many(list) => list.iter().any(|s| s.to_lowercase() == v),
        }
    }
    pub fn describe(&self) -> String {
        match self {
            StringList::One(s) => s.clone(),
            StringList::Many(list) => list.join("|"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowInfo {
    /// HWND como entero (seguro en JS: 64 bits con signo < 2^53 en la práctica).
    pub id: i64,
    pub pid: u32,
    pub app: String,
    pub title: String,
    pub class: String,
    pub rect: Rect,
    pub minimized: bool,
    pub maximized: bool,
    pub focused: bool,
    pub monitor: Option<usize>,
    /// Orden Z: 0 = ventana superior.
    pub z: usize,
}

/// Selector de ventana. Todos los campos presentes deben cumplirse (AND);
/// `any` busca en app o title (OR).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct WindowSelector {
    pub id: Option<i64>,
    pub app: Option<String>,
    pub title: Option<String>,
    pub any: Option<String>,
}

impl WindowSelector {
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(id) = self.id {
            parts.push(format!("id={id}"));
        }
        if let Some(app) = &self.app {
            parts.push(format!("app~{app:?}"));
        }
        if let Some(title) = &self.title {
            parts.push(format!("title~{title:?}"));
        }
        if let Some(any) = &self.any {
            parts.push(format!("any~{any:?}"));
        }
        if parts.is_empty() {
            "(empty selector)".to_string()
        } else {
            parts.join(" & ")
        }
    }

    pub fn matches(&self, w: &WindowInfo) -> bool {
        if let Some(id) = self.id {
            if w.id != id {
                return false;
            }
        }
        let mut has_condition = self.id.is_some();
        if let Some(app) = &self.app {
            has_condition = true;
            if !contains_ci(&w.app, app) {
                return false;
            }
        }
        if let Some(title) = &self.title {
            has_condition = true;
            if !contains_ci(&w.title, title) {
                return false;
            }
        }
        if let Some(any) = &self.any {
            has_condition = true;
            if !contains_ci(&w.title, any) && !contains_ci(&w.app, any) {
                return false;
            }
        }
        has_condition
    }
}

pub fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ScreenshotOpts {
    pub monitor: Option<MonitorSel>, // clonado al construir opts derivadas
    /// Ventana a capturar (búsqueda por id/app/title/any). Si se indica, `region` es relativa
    /// a la esquina superior izquierda de la ventana y se recorta a los límites de la ventana.
    pub window: Option<WindowSelector>,
    pub region: Option<Rect>,
    pub quality: Option<u8>,
    /// Ancho máximo de la imagen resultante; 0 = sin reescalar. Default 1280.
    pub max_width: Option<u32>,
    pub include_cursor: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Shot {
    /// Dimensiones de la imagen codificada (espacio de coordenadas para click).
    pub width: u32,
    pub height: u32,
    /// Región física de pantalla capturada antes de reescalar.
    pub screen: Rect,
    pub monitor: Option<usize>,
    /// Id de la ventana si la captura se pidió con `window`.
    pub window: Option<i64>,
    /// Backend usado para capturar: "dxgi" (Desktop Duplication) o "gdi" (BitBlt).
    pub backend: &'static str,
    pub mime: &'static str,
    pub jpeg_bytes: usize,
    pub capture_ms: f64,
    pub resize_ms: f64,
    pub encode_ms: f64,
    pub total_ms: f64,
    #[serde(skip)]
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ClickOpts {
    pub button: Option<String>,
    pub count: Option<u32>,
    pub modifiers: Option<Vec<String>>,
    pub hold_ms: Option<u64>,
    pub gap_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MoveOpts {
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DragOpts {
    pub button: Option<String>,
    pub modifiers: Option<Vec<String>>,
    pub steps: Option<u32>,
    pub step_ms: Option<u64>,
    pub hold_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TypeOpts {
    /// "auto" (default), "unicode" o "paste".
    pub method: Option<String>,
    pub delay_ms: Option<u64>,
    pub restore_clipboard: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PressOpts {
    pub hold_ms: Option<u64>,
    pub gap_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LaunchOpts {
    #[serde(default)]
    pub app: String,
    pub args: Option<String>,
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchResult {
    pub target: String,
    pub resolved: String,
    pub pid: Option<u32>,
}

/// Filtro/consulta de elementos UIA. Todos los campos presentes deben cumplirse (AND).
/// `name` es subcadena case-insensitive; `equals`/`contains`/`value` comparan el `value` del control.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiaFilter {
    #[serde(default)]
    pub role: Option<StringList>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub equals: Option<String>,
    #[serde(default)]
    pub contains: Option<String>,
    #[serde(default)]
    pub interactive_only: Option<bool>,
    #[serde(default)]
    pub include_text: Option<bool>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub focused: Option<bool>,
    #[serde(default)]
    pub max_elements: Option<usize>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct WaitChangeOpts {
    pub monitor: Option<MonitorSel>,
    pub region: Option<Rect>,
    pub timeout_ms: Option<u64>,
    pub interval_ms: Option<u64>,
    /// Fracción de celdas muestreadas que deben cambiar (0..1). Default 0.01.
    pub threshold: Option<f64>,
    /// Diferencia mínima por canal para considerar cambiada una celda (0..255). Default 16.
    pub pixel_delta: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitChangeResult {
    pub changed: bool,
    pub elapsed_ms: f64,
    pub changed_ratio: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitWindowResult {
    pub found: Option<WindowInfo>,
    pub elapsed_ms: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemState {
    pub screen: Rect,
    pub cursor: Point,
    pub foreground: Option<WindowInfo>,
    pub monitors: Vec<MonitorInfo>,
    pub idle_seconds: f64,
    pub elevated: bool,
    pub memory_total_mb: u64,
    pub memory_used_mb: u64,
    pub window_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    pub name: String,
    /// "startmenu" | "running" | "apppaths"
    pub kind: String,
    /// Ruta a lanzar (acceso directo .lnk, .exe, etc.).
    pub launch: String,
    pub target: Option<String>,
    pub args: Option<String>,
    pub running: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppsResult {
    pub apps: Vec<AppInfo>,
    pub count: usize,
    pub total: usize,
    pub elapsed_ms: f64,
}
