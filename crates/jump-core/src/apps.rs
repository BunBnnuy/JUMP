use std::collections::HashSet;
use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize, IBindCtx, IPersistFile, STGM,
};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::{
    FOLDERID_CommonPrograms, FOLDERID_Programs, IShellItem, IShellLinkW, KF_FLAG_DEFAULT,
    SHCreateItemFromParsingName, SHGetKnownFolderPath, ShellLink,
};
use windows::core::{GUID, Interface, PCWSTR};

use crate::error::Result;
use crate::types::{AppInfo, AppsResult};
use crate::util::{to_wide, wide_to_string};
use crate::windowing;

static STARTMENU_CACHE: OnceLock<Mutex<Option<Vec<AppInfo>>>> = OnceLock::new();
static CACHE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn cache() -> &'static Mutex<Option<Vec<AppInfo>>> {
    STARTMENU_CACHE.get_or_init(|| Mutex::new(None))
}

struct ComGuard {
    uninit: bool,
}

impl ComGuard {
    fn new() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self { uninit: hr.is_ok() }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.uninit {
            unsafe { CoUninitialize() };
        }
    }
}

fn process_elevated() -> Option<bool> {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return None;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut TOKEN_ELEVATION as *mut c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        if !ok {
            return None;
        }
        Some(elevation.TokenIsElevated != 0)
    }
}

/// Disk cache is only trusted in a non-elevated process whose elevation state is known.
/// If the query fails, fail closed and rescan the authoritative sources.
fn disk_cache_trusted() -> bool {
    matches!(process_elevated(), Some(false))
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

fn has_lnk_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("lnk"))
        .unwrap_or(false)
}

fn collect_lnk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) -> bool {
    if depth > 6 {
        return true;
    }
    if crate::control::cancelled() {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return true;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if crate::control::cancelled() {
            return false;
        }
        if path.is_dir() {
            if !collect_lnk(&path, depth + 1, out) {
                return false;
            }
        } else if has_lnk_extension(&path) {
            out.push(path);
        }
    }
    true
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

/// Resolves a shortcut (.lnk) using COM IShellLinkW + IPersistFile.
/// The caller must have initialized COM on the current thread.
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

/// Builds the PowerShell path relative to an authoritative Windows system directory.
fn powershell_path_in(system_dir: &Path) -> PathBuf {
    system_dir
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe")
}

/// Resolves Windows PowerShell from the OS system directory, never through PATH.
fn trusted_powershell_path() -> Option<PathBuf> {
    let mut buf = vec![0u16; 32_768];
    let len = unsafe { GetSystemDirectoryW(Some(buf.as_mut_slice())) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    let system_dir = PathBuf::from(wide_to_string(&buf[..len]));
    if !system_dir.is_absolute() {
        return None;
    }
    let candidate = powershell_path_in(&system_dir);
    let system_canon = fs::canonicalize(&system_dir).ok()?;
    let candidate_canon = fs::canonicalize(&candidate).ok()?;
    if !candidate_canon.is_file() || !path_within(&system_canon, &candidate_canon) {
        return None;
    }
    let file_ok = candidate_canon
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.eq_ignore_ascii_case("powershell.exe"))
        .unwrap_or(false);
    if !file_ok {
        return None;
    }
    Some(candidate_canon)
}

fn components_key(path: &Path) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => parts.push(p.as_os_str().to_string_lossy().to_lowercase()),
            Component::RootDir => parts.push("\\".to_string()),
            Component::CurDir => {}
            Component::ParentDir => return None,
            Component::Normal(s) => parts.push(s.to_string_lossy().to_lowercase()),
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts)
    }
}

/// Component-wise containment (case-insensitive on Windows paths); rejects `..`.
fn path_within(root: &Path, candidate: &Path) -> bool {
    let (Some(r), Some(c)) = (components_key(root), components_key(candidate)) else {
        return false;
    };
    c.len() > r.len() && c[..r.len()] == r[..]
}

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    if let Some(s) = path.to_str() {
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            if rest.as_bytes().get(1) == Some(&b':') {
                return PathBuf::from(rest);
            }
            if let Some(unc) = rest.strip_prefix("UNC\\") {
                return PathBuf::from(format!(r"\\{unc}"));
            }
        }
    }
    path.to_path_buf()
}

fn valid_aumid(aumid: &str) -> bool {
    !aumid.is_empty()
        && aumid.chars().count() <= 512
        && aumid.contains('!')
        && !aumid.starts_with("Microsoft.AutoGenerated.")
        && !aumid
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '\\' | '/' | '"' | '\''))
}

fn parse_uwp_launch(launch: &str) -> Option<&str> {
    launch
        .strip_prefix("shell:AppsFolder\\")
        .filter(|aumid| !aumid.is_empty())
}

/// Enumerates packaged apps (UWP/MSIX) via PowerShell's `Get-StartApps` (once, cached).
/// Only entries with a real AUMID (`...!App`) are included, which are the ones launched by `shell:AppsFolder`.
/// Returns `None` when cancelled so the caller does not cache a partial index.
fn scan_uwp_apps() -> Option<Vec<AppInfo>> {
    use std::os::windows::process::CommandExt;

    if crate::control::cancelled() {
        return None;
    }
    let Some(powershell) = trusted_powershell_path() else {
        return Some(Vec::new());
    };

    let script = "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; Get-StartApps | ConvertTo-Json -Compress";
    let mut child = match Command::new(&powershell)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return Some(Vec::new()),
    };

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Some(Vec::new());
    };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut limited = stdout.take(MAX_UWP_OUTPUT_BYTES);
        let data = limited.read_to_end(&mut buf).ok().map(|_| buf);
        let _ = tx.send(data);
    });

    let status = loop {
        if crate::control::cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Some(Vec::new());
            }
        }
    };

    let deadline = Instant::now() + Duration::from_secs(3);
    let output = loop {
        if crate::control::cancelled() {
            return None;
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Some(buf)) => break buf,
            Ok(None) => return Some(Vec::new()),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if Instant::now() >= deadline {
                    return Some(Vec::new());
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Some(Vec::new()),
        }
    };

    if crate::control::cancelled() || !status.success() {
        return Some(Vec::new());
    }
    let text = String::from_utf8_lossy(&output);
    let value: serde_json::Value = match serde_json::from_str(text.trim()) {
        Ok(v) => v,
        Err(_) => return Some(Vec::new()),
    };
    let items: Vec<&serde_json::Value> = match &value {
        serde_json::Value::Array(arr) => arr.iter().collect(),
        serde_json::Value::Object(_) => vec![&value],
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for item in items {
        if crate::control::cancelled() {
            return None;
        }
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
        if name.chars().count() > MAX_NAME_CHARS || name.chars().any(|c| c.is_control()) {
            continue;
        }
        if appid.starts_with("Microsoft.AutoGenerated.") || !appid.contains('!') {
            continue;
        }
        if !valid_aumid(appid) {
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
    Some(out)
}

fn scan_start_menu() -> (Vec<AppInfo>, bool) {
    // Get-StartApps (PowerShell) takes ~1s; it runs in parallel with the COM scan of .lnk files.
    let uwp_handle = std::thread::spawn(scan_uwp_apps);
    let _com = ComGuard::new();

    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(p) = known_folder(&FOLDERID_Programs) {
        dirs.push(p);
    }
    if let Some(p) = known_folder(&FOLDERID_CommonPrograms) {
        dirs.push(p);
    }

    let mut lnks: Vec<PathBuf> = Vec::new();
    let mut aborted = false;
    for dir in &dirs {
        if !collect_lnk(dir, 0, &mut lnks) {
            aborted = true;
            break;
        }
    }

    let mut seen: HashSet<String> = HashSet::new();
    let mut apps: Vec<AppInfo> = Vec::new();
    if !aborted {
        for lnk in lnks {
            if crate::control::cancelled() {
                aborted = true;
                break;
            }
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
    }

    match uwp_handle.join() {
        Ok(Some(uwp)) => {
            if !aborted {
                for app in uwp {
                    if crate::control::cancelled() {
                        aborted = true;
                        break;
                    }
                    let key = app.name.to_lowercase();
                    if seen.insert(key) {
                        apps.push(app);
                    }
                }
            }
        }
        Ok(None) => aborted = true,
        Err(_) => {
            if crate::control::cancelled() {
                aborted = true;
            }
        }
    }

    apps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    (apps, !aborted && !crate::control::cancelled())
}

// ---------------------------------------------------------------------------
// On-disk cache of the Start Menu index (avoids the ~1-2 s COM/PowerShell scan
// on each MCP server startup).
// ---------------------------------------------------------------------------

const DISK_CACHE_VERSION: u32 = 2;
/// TTL of the on-disk index; `refresh:true` / `jump apps --refresh` forces a rescan.
const DISK_CACHE_TTL_SECS: u64 = 12 * 3600;
const CACHE_FUTURE_SKEW_SECS: u64 = 300;
const MAX_CACHE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CACHE_APPS: usize = 5_000;
const MAX_NAME_CHARS: usize = 256;
const MAX_LAUNCH_CHARS: usize = 4_096;
const MAX_TARGET_CHARS: usize = 4_096;
const MAX_ARGS_CHARS: usize = 8_192;
const MAX_UWP_OUTPUT_BYTES: u64 = 8 * 1024 * 1024;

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

fn validate_cache_metadata(version: u32, created_at: u64, app_count: usize, now: u64) -> bool {
    if version != DISK_CACHE_VERSION {
        return false;
    }
    if created_at > now.saturating_add(CACHE_FUTURE_SKEW_SECS) {
        return false;
    }
    if now.saturating_sub(created_at) > DISK_CACHE_TTL_SECS {
        return false;
    }
    app_count > 0 && app_count <= MAX_CACHE_APPS
}

fn validate_cached_app_shape(app: &AppInfo) -> bool {
    if app.name.is_empty()
        || app.name != app.name.trim()
        || app.name.chars().count() > MAX_NAME_CHARS
        || app.name.chars().any(|c| c.is_control())
        || should_skip(&app.name)
    {
        return false;
    }
    match app.kind.as_str() {
        "startmenu" => {
            if app.launch.is_empty()
                || app.launch.chars().count() > MAX_LAUNCH_CHARS
                || app.launch.chars().any(|c| c.is_control())
                || !has_lnk_extension(Path::new(&app.launch))
            {
                return false;
            }
            if let Some(target) = &app.target {
                if target.is_empty()
                    || target.chars().count() > MAX_TARGET_CHARS
                    || target.contains('\0')
                {
                    return false;
                }
            }
            if let Some(args) = &app.args {
                if args.is_empty()
                    || args.chars().count() > MAX_ARGS_CHARS
                    || args.contains('\0')
                {
                    return false;
                }
            }
            true
        }
        "uwp" => {
            let Some(aumid) = parse_uwp_launch(&app.launch) else {
                return false;
            };
            valid_aumid(aumid) && app.target.is_none() && app.args.is_none()
        }
        _ => false,
    }
}

fn start_menu_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for rfid in [&FOLDERID_Programs, &FOLDERID_CommonPrograms] {
        if let Some(p) = known_folder(rfid) {
            if let Ok(canon) = fs::canonicalize(&p) {
                if canon.is_dir() && !roots.contains(&canon) {
                    roots.push(canon);
                }
            }
        }
    }
    roots
}

fn canonical_startmenu_lnk(launch: &str, roots: &[PathBuf]) -> Option<PathBuf> {
    if launch.is_empty()
        || launch.chars().count() > MAX_LAUNCH_CHARS
        || launch.chars().any(|c| c.is_control())
    {
        return None;
    }
    let path = Path::new(launch);
    if !path.is_absolute() || !has_lnk_extension(path) {
        return None;
    }
    let canon = fs::canonicalize(path).ok()?;
    if !canon.is_file() || !has_lnk_extension(&canon) {
        return None;
    }
    if !roots.iter().any(|root| path_within(root, &canon)) {
        return None;
    }
    Some(canon)
}

fn validate_loaded_disk_cache(parsed: DiskCache, now: u64) -> Option<Vec<AppInfo>> {
    if !validate_cache_metadata(
        parsed.version,
        parsed.created_at,
        parsed.apps.len(),
        now,
    ) {
        return None;
    }
    let roots = start_menu_roots();
    let mut seen: HashSet<String> = HashSet::new();
    let mut apps = Vec::with_capacity(parsed.apps.len());
    for mut app in parsed.apps {
        if !validate_cached_app_shape(&app) {
            return None;
        }
        let key = app.name.to_lowercase();
        if !seen.insert(key) {
            return None;
        }
        if app.kind == "startmenu" {
            let canon = canonical_startmenu_lnk(&app.launch, &roots)?;
            let stem = canon
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::trim)
                .unwrap_or("");
            if stem.is_empty() || stem != app.name || should_skip(stem) {
                return None;
            }
            app.launch = strip_verbatim_prefix(&canon)
                .to_string_lossy()
                .to_string();
        } else {
            let aumid = parse_uwp_launch(&app.launch)?;
            app.launch = format!("shell:AppsFolder\\{aumid}");
            app.name = app.name.trim().to_string();
        }
        app.running = false;
        apps.push(app);
    }
    Some(apps)
}

fn load_disk_cache() -> Option<Vec<AppInfo>> {
    if !disk_cache_trusted() {
        return None;
    }
    let path = apps_cache_path()?;
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return None;
    }
    if meta.len() == 0 || meta.len() > MAX_CACHE_BYTES {
        return None;
    }
    let file = File::open(&path).ok()?;
    let mut limited = file.take(MAX_CACHE_BYTES + 1);
    let mut text = String::new();
    limited.read_to_string(&mut text).ok()?;
    if text.len() as u64 > MAX_CACHE_BYTES {
        return None;
    }
    let parsed: DiskCache = serde_json::from_str(&text).ok()?;
    validate_loaded_disk_cache(parsed, now_secs())
}

fn unique_cache_tmp_path(parent: &Path) -> PathBuf {
    let seq = CACHE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    parent.join(format!(
        ".apps-cache-{}-{}-{}.tmp",
        std::process::id(),
        nanos,
        seq
    ))
}

fn save_disk_cache(apps: &[AppInfo]) {
    if apps.is_empty() || !disk_cache_trusted() {
        return;
    }
    let cacheable: Vec<AppInfo> = apps
        .iter()
        .filter(|app| validate_cached_app_shape(app))
        .cloned()
        .map(|mut app| {
            app.running = false;
            app
        })
        .collect();
    if cacheable.is_empty() || cacheable.len() > MAX_CACHE_APPS {
        return;
    }
    let Some(path) = apps_cache_path() else {
        return;
    };
    let Some(parent) = path.parent() else {
        return;
    };
    let payload = DiskCache {
        version: DISK_CACHE_VERSION,
        created_at: now_secs(),
        apps: cacheable,
    };
    let Ok(json) = serde_json::to_string(&payload) else {
        return;
    };
    if json.len() as u64 > MAX_CACHE_BYTES {
        return;
    }
    if fs::create_dir_all(parent).is_err() {
        return;
    }
    match fs::symlink_metadata(parent) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
        _ => return,
    }
    let tmp = unique_cache_tmp_path(parent);
    let mut file = match OpenOptions::new().write(true).create_new(true).open(&tmp) {
        Ok(file) => file,
        Err(_) => return,
    };
    let write_ok = file.write_all(json.as_bytes()).is_ok() && file.sync_all().is_ok();
    drop(file);
    if !write_ok {
        let _ = fs::remove_file(&tmp);
        return;
    }
    if fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

/// Base Start Menu list (cached in memory and on disk). `refresh` forces a rescan.
pub fn startmenu_apps(refresh: bool) -> Vec<AppInfo> {
    let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
    if refresh {
        let (scanned, complete) = scan_start_menu();
        if complete {
            save_disk_cache(&scanned);
            *guard = Some(scanned.clone());
        }
        return scanned;
    }
    if guard.is_none() {
        if let Some(apps) = load_disk_cache() {
            *guard = Some(apps);
        } else {
            let (scanned, complete) = scan_start_menu();
            if complete {
                save_disk_cache(&scanned);
                *guard = Some(scanned.clone());
            }
            return scanned;
        }
    }
    guard.clone().unwrap_or_default()
}

/// Prewarms the Start Menu index (from disk into memory, or scans if there is no cache).
/// Intended to be launched in a background thread when the MCP server/agent starts.
pub fn prewarm() {
    let _ = startmenu_apps(false);
}

/// Returns the on-disk cache path (informational for `jump doctor`).
pub fn disk_cache_info() -> String {
    match apps_cache_path() {
        Some(p) => p.to_string_lossy().to_string(),
        None => "(no path)".to_string(),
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
        if crate::control::cancelled() {
            break;
        }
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

/// Lists Start Menu apps + running apps, with `running` flags; optional substring filter.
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

    // Running apps that do not correspond to any Start Menu shortcut.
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
    // Running first, then alphabetical.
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

/// Result of resolving what to launch for `jump.launch(app, ...)`.
pub struct LaunchTarget {
    pub resolved: String,
    pub args: Option<String>,
}

/// Rebuilds a Start Menu or UWP launch record from authoritative Windows sources
/// before relying on an in-memory or disk-cached entry.
fn authoritative_app(app: &AppInfo) -> Option<AppInfo> {
    match app.kind.as_str() {
        "startmenu" => {
            let _com = ComGuard::new();
            let roots = start_menu_roots();
            let canon = canonical_startmenu_lnk(&app.launch, &roots)?;
            let stem = canon
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::trim)
                .unwrap_or("");
            if stem.is_empty() || stem != app.name || should_skip(stem) {
                return None;
            }
            let launch_path = strip_verbatim_prefix(&canon);
            let (target, args) =
                resolve_lnk(&launch_path).unwrap_or((String::new(), String::new()));
            Some(AppInfo {
                name: stem.to_string(),
                kind: "startmenu".to_string(),
                launch: launch_path.to_string_lossy().to_string(),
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
            })
        }
        "uwp" => {
            if !validate_cached_app_shape(app) {
                return None;
            }
            let aumid = parse_uwp_launch(&app.launch)?;
            if !valid_aumid(aumid) || !uwp_app_exists(aumid) {
                return None;
            }
            Some(AppInfo {
                name: app.name.clone(),
                kind: "uwp".to_string(),
                launch: format!("shell:AppsFolder\\{aumid}"),
                target: None,
                args: None,
                running: false,
            })
        }
        _ => None,
    }
}

fn uwp_app_exists(aumid: &str) -> bool {
    if !valid_aumid(aumid) {
        return false;
    }
    let _com = ComGuard::new();
    let path = format!("shell:AppsFolder\\{aumid}");
    let wide = to_wide(&path);
    let item: windows::core::Result<IShellItem> = unsafe {
        SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None::<&IBindCtx>)
    };
    item.is_ok()
}

fn launch_score(app: &AppInfo, q: &str, q_no_exe: &str) -> Option<u8> {
    let name = app.name.to_lowercase();
    let target_exe = app.target.as_deref().and_then(exe_file_name);
    let target_stem = target_exe
        .as_deref()
        .and_then(|e| e.strip_suffix(".exe"))
        .unwrap_or("")
        .to_string();
    let aliases = app_aliases(app);
    let alias_exact = aliases.split_whitespace().any(|w| w == q_no_exe);
    if name == q
        || name == q_no_exe
        || target_exe.as_deref() == Some(q)
        || target_stem == q_no_exe
        || alias_exact
    {
        Some(0) // exact
    } else if target_stem == q_no_exe || name.starts_with(q_no_exe) {
        Some(1)
    } else if name.contains(q_no_exe) || target_stem.contains(q_no_exe) {
        Some(2)
    } else {
        None
    }
}

fn best_match_index(apps: &[AppInfo], q: &str, q_no_exe: &str) -> Option<usize> {
    let mut best: Option<(u8, usize)> = None;
    for (idx, app) in apps.iter().enumerate() {
        if let Some(score) = launch_score(app, q, q_no_exe) {
            if best.map(|(bs, _)| score < bs).unwrap_or(true) {
                best = Some((score, idx));
            }
        }
    }
    best.map(|(_, idx)| idx)
}

fn launch_target_from_info(app_info: &AppInfo, user_args: Option<&str>) -> LaunchTarget {
    let launch_is_lnk = app_info.launch.to_lowercase().ends_with(".lnk");
    let base_args = app_info.args.clone().unwrap_or_default();
    let combined_args = match (base_args.trim().is_empty(), user_args) {
        (true, None) => None,
        (true, Some(u)) => Some(u.to_string()),
        (false, None) => Some(base_args),
        (false, Some(u)) => Some(format!("{base_args} {u}")),
    };
    // If it is a .lnk and no extra args are needed, launching the .lnk directly preserves icon/args/verb.
    if launch_is_lnk && user_args.is_none() {
        return LaunchTarget {
            resolved: app_info.launch.clone(),
            args: None,
        };
    }
    // If it is a .lnk but there are extra args and we know the target, launch the target with combined args.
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
    LaunchTarget {
        resolved: app_info.launch.clone(),
        args: combined_args,
    }
}

/// Resolves an app name (e.g. "Notepad", "chrome.exe", "calculator") against the Start Menu
/// index; if there is no match, returns the text as-is so ShellExecute can resolve it.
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
    if crate::control::cancelled() {
        return LaunchTarget {
            resolved: app.trim().to_string(),
            args: user_args.map(|s| s.to_string()),
        };
    }

    let q_no_exe = q.strip_suffix(".exe").unwrap_or(&q).to_string();
    let apps = startmenu_apps(false);
    let best_idx = best_match_index(&apps, &q, &q_no_exe);
    let mut matched = best_idx.and_then(|idx| authoritative_app(&apps[idx]));
    if matched.is_none() && best_idx.is_some() {
        // The cached candidate failed authoritative validation: rebuild once from source.
        let refreshed = startmenu_apps(true);
        matched = best_match_index(&refreshed, &q, &q_no_exe)
            .and_then(|idx| authoritative_app(&refreshed[idx]));
    }

    if let Some(app_info) = matched {
        return launch_target_from_info(&app_info, user_args);
    }

    LaunchTarget {
        resolved: app.trim().to_string(),
        args: user_args.map(|s| s.to_string()),
    }
}

/// Bilingual search aliases (the OS may be in Spanish and the model may ask for names in English).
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

#[cfg(test)]
mod tests {
    use super::*;

    fn startmenu(name: &str, launch: &str) -> AppInfo {
        AppInfo {
            name: name.to_string(),
            kind: "startmenu".to_string(),
            launch: launch.to_string(),
            target: None,
            args: None,
            running: false,
        }
    }

    fn uwp(name: &str, aumid: &str) -> AppInfo {
        AppInfo {
            name: name.to_string(),
            kind: "uwp".to_string(),
            launch: format!("shell:AppsFolder\\{aumid}"),
            target: None,
            args: None,
            running: false,
        }
    }

    #[test]
    fn cache_metadata_rejects_stale_future_wrong_version_and_empty() {
        let now = 1_000_000;
        assert!(validate_cache_metadata(
            DISK_CACHE_VERSION,
            now - DISK_CACHE_TTL_SECS,
            1,
            now
        ));
        assert!(!validate_cache_metadata(
            DISK_CACHE_VERSION - 1,
            now,
            1,
            now
        ));
        assert!(!validate_cache_metadata(
            DISK_CACHE_VERSION,
            now - DISK_CACHE_TTL_SECS - 1,
            1,
            now
        ));
        assert!(!validate_cache_metadata(
            DISK_CACHE_VERSION,
            now + CACHE_FUTURE_SKEW_SECS + 1,
            1,
            now
        ));
        assert!(!validate_cache_metadata(DISK_CACHE_VERSION, now, 0, now));
        assert!(!validate_cache_metadata(
            DISK_CACHE_VERSION,
            now,
            MAX_CACHE_APPS + 1,
            now
        ));
    }

    #[test]
    fn cache_entry_shape_rejects_tampered_kinds_paths_and_fields() {
        assert!(validate_cached_app_shape(&startmenu(
            "Notepad",
            r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\Notepad.lnk"
        )));
        assert!(validate_cached_app_shape(&uwp(
            "Calculator",
            "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"
        )));

        let mut bad_kind = startmenu("Notepad", r"C:\Start Menu\Notepad.lnk");
        bad_kind.kind = "running".to_string();
        assert!(!validate_cached_app_shape(&bad_kind));

        let mut exe_target = startmenu("Notepad", r"C:\Start Menu\Notepad.exe");
        assert!(!validate_cached_app_shape(&exe_target));
        exe_target.launch =
            r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\Game.lnk".to_string();
        exe_target.name = "Game\n".to_string();
        assert!(!validate_cached_app_shape(&exe_target));

        let mut bad_uwp = uwp("Calculator", "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App");
        bad_uwp.target = Some(r"C:\Windows\System32\cmd.exe".to_string());
        assert!(!validate_cached_app_shape(&bad_uwp));

        let mut auto_generated = uwp("Auto", "Microsoft.AutoGenerated.123!App");
        auto_generated.launch = "shell:AppsFolder\\Microsoft.AutoGenerated.123!App".to_string();
        assert!(!validate_cached_app_shape(&auto_generated));

        let mut zero_width = startmenu("Notepad", r"C:\Start Menu\Notepad.lnk");
        zero_width.name = "Note\0pad".to_string();
        assert!(!validate_cached_app_shape(&zero_width));
    }

    #[test]
    fn path_containment_is_component_wise_and_rejects_parent_traversal() {
        let root = Path::new(r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs");
        assert!(path_within(root, &root.join("Notepad.lnk")));
        assert!(path_within(
            root,
            &Path::new(r"c:\programdata\microsoft\windows\start menu\programs\sub\App.lnk")
        ));
        assert!(!path_within(root, root));
        assert!(!path_within(
            root,
            &Path::new(r"C:\ProgramData\Microsoft\Windows\Start Menu\ProgramsOther\App.lnk")
        ));
        assert!(!path_within(
            root,
            &Path::new(r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\..\Evil.lnk")
        ));
        assert!(!path_within(
            root,
            &Path::new(r"C:\Users\Public\Desktop\Notepad.lnk")
        ));
    }

    #[test]
    fn aumid_validation_rejects_injection_characters() {
        assert!(valid_aumid(
            "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"
        ));
        assert!(!valid_aumid(""));
        assert!(!valid_aumid("Microsoft.WindowsCalculator_8wekyb3d8bbwe"));
        assert!(!valid_aumid("Bad AUMID!App"));
        assert!(!valid_aumid("Bad\"AUMID!App"));
        assert!(!valid_aumid("Bad\\AUMID!App"));
        assert!(!valid_aumid("Bad\nAUMID!App"));
        assert_eq!(
            parse_uwp_launch("shell:AppsFolder\\Pkg!App"),
            Some("Pkg!App")
        );
        assert_eq!(parse_uwp_launch("shell:AppsFolder\\"), None);
        assert_eq!(parse_uwp_launch("C:\\App.lnk"), None);
    }

    #[test]
    fn launch_target_semantics_are_preserved() {
        let lnk = r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\Notepad.lnk";
        let mut app = startmenu("Notepad", lnk);
        app.target = Some(r"C:\Windows\System32\notepad.exe".to_string());
        app.args = Some("--flag".to_string());

        let plain = launch_target_from_info(&app, None);
        assert_eq!(plain.resolved, lnk);
        assert_eq!(plain.args, None);

        let with_args = launch_target_from_info(&app, Some("file.txt"));
        assert_eq!(with_args.resolved, r"C:\Windows\System32\notepad.exe");
        assert_eq!(with_args.args.as_deref(), Some("--flag file.txt"));

        let mut shortcut_without_target = startmenu("Mystery", lnk);
        shortcut_without_target.args = Some("--flag".to_string());
        let fallback = launch_target_from_info(&shortcut_without_target, Some("file.txt"));
        assert_eq!(fallback.resolved, lnk);
        assert_eq!(fallback.args.as_deref(), Some("file.txt"));

        let calc = uwp("Calculator", "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App");
        let calc_launch = launch_target_from_info(&calc, Some("--mode"));
        assert_eq!(calc_launch.resolved, calc.launch);
        assert_eq!(calc_launch.args.as_deref(), Some("--mode"));
    }

    #[test]
    fn bilingual_aliases_are_preserved() {
        let notepad = startmenu("Bloc de notas", r"C:\Start Menu\Bloc de notas.lnk");
        assert!(app_aliases(&notepad).contains("notepad"));
        let calc = uwp("Calculadora", "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App");
        assert!(app_aliases(&calc).contains("calculator"));
        let camera = startmenu("Cámara", r"C:\Start Menu\Cámara.lnk");
        assert!(app_aliases(&camera).contains("camera"));
    }

    #[test]
    fn powershell_path_is_anchored_to_system_directory() {
        let system_dir = Path::new(r"C:\Windows\System32");
        let ps = powershell_path_in(system_dir);
        assert_eq!(
            ps,
            system_dir
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe")
        );
        assert!(path_within(system_dir, &ps));
        assert!(!path_within(system_dir, Path::new(r"C:\Temp\powershell.exe")));
    }

    #[test]
    fn verbatim_prefix_is_stripped_for_launch_paths() {
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\C:\ProgramData\App.lnk")),
            PathBuf::from(r"C:\ProgramData\App.lnk")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\App.lnk")),
            PathBuf::from(r"\\server\share\App.lnk")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"C:\ProgramData\App.lnk")),
            PathBuf::from(r"C:\ProgramData\App.lnk")
        );
    }
}
