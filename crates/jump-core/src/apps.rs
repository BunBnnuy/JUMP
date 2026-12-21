use std::collections::HashSet;
use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    IPersistFile, STGM,
};
use windows::Win32::UI::Shell::{
    FOLDERID_CommonPrograms, FOLDERID_Programs, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
    ShellLink,
};
use windows::core::{GUID, Interface, PCWSTR};

use crate::error::Result;
use crate::types::{AppInfo, AppsResult};
use crate::util::{to_wide, wide_to_string};
use crate::windowing;

static STARTMENU_CACHE: OnceLock<Mutex<Option<Vec<AppInfo>>>> = OnceLock::new();

fn cache() -> &'static Mutex<Option<Vec<AppInfo>>> {
    STARTMENU_CACHE.get_or_init(|| Mutex::new(None))
}

fn known_folder(rfid: &GUID) -> Option<PathBuf> {
    unsafe {
        let pw = SHGetKnownFolderPath(rfid as *const GUID, KF_FLAG_DEFAULT, None).ok()?;
        let ptr = pw.0;
        if ptr.is_null() {
            return None;
        }
        let mut len = 0usize;
        while *ptr.add(len) != 0 && len < 32_768 {
            len += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
        CoTaskMemFree(Some(ptr as *const c_void));
        Some(PathBuf::from(s))
    }
}

fn collect_lnk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 6 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect_lnk(&path, depth + 1, out);
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("lnk"))
            .unwrap_or(false)
        {
            out.push(path);
        }
    }
}

fn should_skip(name: &str) -> bool {
    let n = name.to_lowercase();
    const BAD: &[&str] = &[
        "uninstall",
        "desinstalar",
        "readme",
        "leame",
        "léame",
        "release notes",
        "notas de la versi",
        "website",
        "sitio web",
        "pagina web",
        "página web",
        "web de ",
        "documentation",
        "documentaci",
        "license",
        "licencia",
        "help",
        "ayuda",
        "manual",
        "acerca de",
        "about ",
        "forum",
        "foro",
        "comunidad",
    ];
    BAD.iter().any(|b| n.contains(b))
}

/// Resuelve un acceso directo (.lnk) usando COM IShellLinkW + IPersistFile.
fn resolve_lnk(path: &Path) -> Option<(String, String)> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistFile = link.cast().ok()?;
        let wide_path = to_wide(&path.to_string_lossy());
        persist.Load(PCWSTR(wide_path.as_ptr()), STGM(0)).ok()?;

        let mut target_buf = [0u16; 1024];
        link.GetPath(&mut target_buf, std::ptr::null_mut(), 0)
            .ok()?;
        let target = wide_to_string(&target_buf);

        let mut args_buf = [0u16; 2048];
        let args = match link.GetArguments(&mut args_buf) {
            Ok(()) => wide_to_string(&args_buf),
            Err(_) => String::new(),
        };
        Some((target, args))
    }
}

/// Enumera apps empaquetadas (UWP/MSIX) vía `Get-StartApps` de PowerShell (una sola vez, cacheado).
/// Solo se incluyen entradas con AUMID real (`...!App`), que son las que lanza `shell:AppsFolder`.
fn scan_uwp_apps() -> Vec<AppInfo> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    let script = "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; Get-StartApps | ConvertTo-Json -Compress";
    let output = match Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()
    {
        Ok(o) => o,
        Err(_) => return Vec::new(),
    };
    if !output.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value = match serde_json::from_str(text.trim()) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let items: Vec<&serde_json::Value> = match &value {
        serde_json::Value::Array(arr) => arr.iter().collect(),
        serde_json::Value::Object(_) => vec![&value],
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for item in items {
        let name = item
            .get("Name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let appid = item
            .get("AppID")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if name.is_empty() || appid.is_empty() {
            continue;
        }
        if appid.starts_with("Microsoft.AutoGenerated.") || !appid.contains('!') {
            continue;
        }
        if should_skip(name) {
            continue;
        }
        out.push(AppInfo {
            name: name.to_string(),
            kind: "uwp".to_string(),
            launch: format!("shell:AppsFolder\\{appid}"),
            target: None,
            args: None,
            running: false,
        });
    }
    out
}

fn scan_start_menu() -> Vec<AppInfo> {
    // Get-StartApps (PowerShell) tarda ~1s; se ejecuta en paralelo con el escaneo COM de .lnk.
    let uwp_handle = std::thread::spawn(scan_uwp_apps);

    let init =
        unsafe { CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED) };
    let uninit = init.is_ok();

    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(p) = known_folder(&FOLDERID_Programs) {
        dirs.push(p);
    }
    if let Some(p) = known_folder(&FOLDERID_CommonPrograms) {
        dirs.push(p);
    }

    let mut lnks: Vec<PathBuf> = Vec::new();
    for dir in &dirs {
        collect_lnk(dir, 0, &mut lnks);
    }

    let mut seen: HashSet<String> = HashSet::new();
    let mut apps: Vec<AppInfo> = Vec::new();
    for lnk in lnks {
        let Some(stem) = lnk
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
        else {
            continue;
        };
        let name = stem.trim().to_string();
        if name.is_empty() || should_skip(&name) {
            continue;
        }
        let key = name.to_lowercase();
        if seen.contains(&key) {
            continue;
        }
        let launch = lnk.to_string_lossy().to_string();
        let (target, args) = resolve_lnk(&lnk).unwrap_or((String::new(), String::new()));
        seen.insert(key);
        apps.push(AppInfo {
            name,
            kind: "startmenu".to_string(),
            launch,
            target: if target.is_empty() {
                None
            } else {
                Some(target)
            },
            args: if args.trim().is_empty() {
                None
            } else {
                Some(args)
            },
            running: false,
        });
    }

    if let Ok(uwp) = uwp_handle.join() {
        for app in uwp {
            let key = app.name.to_lowercase();
            if seen.insert(key) {
                apps.push(app);
            }
        }
    }

    apps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

    if uninit {
        unsafe { CoUninitialize() };
    }
    apps
}

// ---------------------------------------------------------------------------
// Caché en disco del índice del Menú Inicio (evita el escaneo COM/PowerShell de ~1-2 s
// en cada arranque del servidor MCP).
// ---------------------------------------------------------------------------

const DISK_CACHE_VERSION: u32 = 1;
/// TTL del índice en disco; `refresh:true` / `jump apps --refresh` fuerza reescaneo.
const DISK_CACHE_TTL_SECS: u64 = 12 * 3600;

#[derive(Serialize, Deserialize)]
struct DiskCache {
    version: u32,
    created_at: u64,
    apps: Vec<AppInfo>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn apps_cache_path() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("LOCALAPPDATA") {
        if !dir.trim().is_empty() {
            return Some(PathBuf::from(dir).join("JUMP").join("apps-cache.json"));
        }
    }
    if let Ok(dir) = std::env::var("TEMP") {
        if !dir.trim().is_empty() {
            return Some(PathBuf::from(dir).join("jump-apps-cache.json"));
        }
    }
    None
}

fn load_disk_cache() -> Option<Vec<AppInfo>> {
    let path = apps_cache_path()?;
    let text = fs::read_to_string(&path).ok()?;
    let parsed: DiskCache = serde_json::from_str(&text).ok()?;
    if parsed.version != DISK_CACHE_VERSION {
        return None;
    }
    let now = now_secs();
    if parsed.created_at > now.saturating_add(300)
        || now.saturating_sub(parsed.created_at) > DISK_CACHE_TTL_SECS
    {
        return None;
    }
    if parsed.apps.is_empty() {
        return None;
    }
    Some(parsed.apps)
}

fn save_disk_cache(apps: &[AppInfo]) {
    let Some(path) = apps_cache_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let payload = DiskCache {
        version: DISK_CACHE_VERSION,
        created_at: now_secs(),
        apps: apps.to_vec(),
    };
    if let Ok(json) = serde_json::to_string(&payload) {
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
}

/// Lista base del menú de inicio (cacheada en memoria y en disco). `refresh` fuerza reescanear.
pub fn startmenu_apps(refresh: bool) -> Vec<AppInfo> {
    let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
    if refresh || guard.is_none() {
        let apps = if !refresh {
            load_disk_cache().unwrap_or_else(|| {
                let scanned = scan_start_menu();
                save_disk_cache(&scanned);
                scanned
            })
        } else {
            let scanned = scan_start_menu();
            save_disk_cache(&scanned);
            scanned
        };
        *guard = Some(apps);
    }
    guard.clone().unwrap_or_default()
}

/// Precalienta el índice del Menú Inicio (memoria desde disco o escaneo si no hay caché).
/// Pensado para lanzarse en un hilo en segundo plano al arrancar el servidor MCP/agente.
pub fn prewarm() {
    let _ = startmenu_apps(false);
}

/// Devuelve la ruta del caché en disco (informativo para `jump doctor`).
pub fn disk_cache_info() -> String {
    match apps_cache_path() {
        Some(p) => p.to_string_lossy().to_string(),
        None => "(sin ruta)".to_string(),
    }
}

fn exe_file_name(path: &str) -> Option<String> {
    Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().to_lowercase())
}

struct RunningApps {
    exes: HashSet<String>,
    paths: std::collections::HashMap<String, String>,
}

fn running_apps() -> Result<RunningApps> {
    let mut exes = HashSet::new();
    let mut paths = std::collections::HashMap::new();
    for w in windowing::list_windows()? {
        let exe = w.app.to_lowercase();
        if exe.is_empty() {
            continue;
        }
        if !paths.contains_key(&exe) {
            let full = windowing::process_path(w.pid);
            if !full.is_empty() {
                paths.insert(exe.clone(), full);
            }
        }
        exes.insert(exe);
    }
    Ok(RunningApps { exes, paths })
}

/// Lista apps del Menú Inicio + apps en ejecución, con flags `running`; filtro opcional por subcadena.
pub fn list_apps(query: Option<&str>, refresh: bool) -> Result<AppsResult> {
    let started = Instant::now();
    let mut base = startmenu_apps(refresh);
    let running = running_apps()?;

    let mut matched_exes: HashSet<String> = HashSet::new();
    for app in &mut base {
        let exe = app
            .target
            .as_deref()
            .and_then(exe_file_name)
            .or_else(|| exe_file_name(&app.launch));
        let is_running = exe
            .as_ref()
            .map(|e| running.exes.contains(e))
            .unwrap_or(false);
        app.running = is_running;
        if let Some(e) = &exe {
            if is_running {
                matched_exes.insert(e.clone());
            }
        }
    }

    // Apps en ejecución que no corresponden a ningún acceso directo del menú de inicio.
    let mut extra: Vec<AppInfo> = Vec::new();
    for (exe, path) in &running.paths {
        if matched_exes.contains(exe) {
            continue;
        }
        let name = Path::new(path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(exe)
            .to_string();
        extra.push(AppInfo {
            name,
            kind: "running".to_string(),
            launch: path.clone(),
            target: Some(path.clone()),
            args: None,
            running: true,
        });
    }
    extra.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

    let total = base.len() + extra.len();
    let q = query
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());

    let matches = |a: &AppInfo| -> bool {
        match &q {
            None => true,
            Some(query) => {
                let hay = format!(
                    "{} {} {}",
                    a.name.to_lowercase(),
                    a.launch.to_lowercase(),
                    a.target.as_deref().unwrap_or("").to_lowercase()
                );
                keyword_match(&hay, app_aliases(a), query)
            }
        }
    };

    let mut apps: Vec<AppInfo> = base
        .into_iter()
        .filter(matches)
        .chain(extra.into_iter().filter(matches))
        .collect();
    // En ejecución primero, luego alfabético.
    apps.sort_by(|a, b| {
        b.running
            .cmp(&a.running)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    apps.truncate(200);

    Ok(AppsResult {
        count: apps.len(),
        total,
        apps,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

/// Resultado de resolver qué lanzar para `jump.launch(app, ...)`.
pub struct LaunchTarget {
    pub resolved: String,
    pub args: Option<String>,
}

/// Resuelve un nombre de app (p. ej. "Notepad", "chrome.exe", "calculadora") contra el índice
/// del Menú Inicio; si no hay coincidencia, devuelve el texto tal cual para que ShellExecute lo resuelva.
pub fn resolve_launch_target(app: &str, user_args: Option<&str>) -> LaunchTarget {
    let q = app.trim().to_lowercase();
    let direct =
        q.is_empty() || q.contains('\\') || q.contains('/') || q.contains(':') || q.contains('"');
    if direct {
        return LaunchTarget {
            resolved: app.trim().trim_matches('"').to_string(),
            args: user_args.map(|s| s.to_string()),
        };
    }

    let apps = startmenu_apps(false);
    let q_no_exe = q.strip_suffix(".exe").unwrap_or(&q).to_string();

    let score = |a: &AppInfo| -> Option<u8> {
        let name = a.name.to_lowercase();
        let target_exe = a.target.as_deref().and_then(exe_file_name);
        let target_stem = target_exe
            .as_deref()
            .and_then(|e| e.strip_suffix(".exe"))
            .unwrap_or("")
            .to_string();
        let aliases = app_aliases(a);
        let alias_exact = aliases.split_whitespace().any(|w| w == q_no_exe);
        if name == q
            || name == q_no_exe
            || target_exe.as_deref() == Some(q.as_str())
            || target_stem == q_no_exe
            || alias_exact
        {
            Some(0) // exacto
        } else if target_stem == q_no_exe || name.starts_with(&q_no_exe) {
            Some(1)
        } else if name.contains(&q_no_exe) || target_stem.contains(&q_no_exe) {
            Some(2)
        } else {
            None
        }
    };

    let mut best: Option<(u8, &AppInfo)> = None;
    for a in &apps {
        if let Some(s) = score(a) {
            if best.map(|(bs, _)| s < bs).unwrap_or(true) {
                best = Some((s, a));
            }
        }
    }

    if let Some((_, app_info)) = best {
        let launch_is_lnk = app_info.launch.to_lowercase().ends_with(".lnk");
        let base_args = app_info.args.clone().unwrap_or_default();
        let combined_args = match (base_args.trim().is_empty(), user_args) {
            (true, None) => None,
            (true, Some(u)) => Some(u.to_string()),
            (false, None) => Some(base_args),
            (false, Some(u)) => Some(format!("{base_args} {u}")),
        };
        // Si es .lnk y no hacen falta args extra, lanzar el .lnk directamente conserva icono/args/verb.
        if launch_is_lnk && user_args.is_none() {
            return LaunchTarget {
                resolved: app_info.launch.clone(),
                args: None,
            };
        }
        // Si es .lnk pero hay args extra y conocemos el target, lanzar el target con args combinados.
        if launch_is_lnk {
            if let Some(target) = &app_info.target {
                return LaunchTarget {
                    resolved: target.clone(),
                    args: combined_args,
                };
            }
            return LaunchTarget {
                resolved: app_info.launch.clone(),
                args: user_args.map(|s| s.to_string()),
            };
        }
        return LaunchTarget {
            resolved: app_info.launch.clone(),
            args: combined_args,
        };
    }

    LaunchTarget {
        resolved: app.trim().to_string(),
        args: user_args.map(|s| s.to_string()),
    }
}

/// Alias de búsqueda bilingües (el SO puede estar en español y el modelo pedir nombres en inglés).
fn app_aliases(a: &AppInfo) -> &'static str {
    let key = format!(
        "{} {} {}",
        a.name.to_lowercase(),
        a.launch.to_lowercase(),
        a.target.as_deref().unwrap_or("").to_lowercase()
    );
    if key.contains("windowsnotepad") || key.contains("bloc de notas") {
        "notepad bloc de notas block de notas"
    } else if key.contains("windowscalculator") || key.contains("calculadora") {
        "calc calculator calculadora"
    } else if key.contains("microsoft.paint") || key.contains("paint") || key.contains("pintar") {
        "paint mspaint pintar paint.net"
    } else if key.contains("immersivecontrolpanel") || key.contains("configuraci") {
        "settings configuracion configuración config"
    } else if key.contains("windowsterminal")
        || key.contains("terminal")
        || key.contains("powershell")
    {
        "terminal wt powershell cmd consola"
    } else if key.contains("snippingtool") || key.contains("recorte") {
        "snippingtool snipping tool recortes recorte y anotacion captura pantalla"
    } else if key.contains("explorer") || key.contains("archivos") {
        "explorer file explorer archivos explorador"
    } else if key.contains("windows.photos") || key.contains("fotos") {
        "photos fotos"
    } else if key.contains("windowsstore")
        || key.contains("microsoft store")
        || key.contains("tienda")
    {
        "store microsoft store tienda"
    } else if key.contains("windowsalarms") || key.contains("reloj") || key.contains("clock") {
        "clock reloj alarm alarmas"
    } else if key.contains("windowscamera") || key.contains("camara") || key.contains("cámara") {
        "camera camara cámara"
    } else if key.contains("msedge") || key.contains("microsoft edge") {
        "edge microsoft edge msedge"
    } else if key.contains("notepad++") {
        "notepad++ npp"
    } else {
        ""
    }
}

fn keyword_match(hay: &str, aliases: &str, query: &str) -> bool {
    let q = query.to_lowercase();
    if hay.contains(&q) || aliases.split_whitespace().any(|w| w == q) {
        return true;
    }
    q.split_whitespace()
        .all(|part| hay.contains(part) || aliases.split_whitespace().any(|w| w == part))
}
