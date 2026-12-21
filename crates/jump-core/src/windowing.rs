use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Shell::{
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumChildWindows, EnumWindows, GWL_EXSTYLE, GetClassNameW,
    GetForegroundWindow, GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, IsZoomed, SW_MINIMIZE,
    SW_RESTORE, SW_SHOW, SW_SHOWNORMAL, SetForegroundWindow, ShowWindow, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

use crate::display;
use crate::error::{JumError, Result, Win32Ext};
use crate::types::{MonitorInfo, Rect, WaitWindowResult, WindowInfo, WindowSelector};
use crate::util::{to_wide, wide_to_string};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetProcessId(process: HANDLE) -> u32;
}

fn hwnd_from_id(id: i64) -> HWND {
    HWND(id as isize as *mut c_void)
}

fn hwnd_to_id(hwnd: HWND) -> i64 {
    hwnd.0 as isize as i64
}

/// Full path of a process's executable (empty if it cannot be queried).
pub fn process_path(pid: u32) -> String {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok =
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
                .is_ok();
        let _ = CloseHandle(h);
        if !ok || len == 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

fn process_exe_name(pid: u32) -> String {
    let full = process_path(pid);
    if full.is_empty() {
        return full;
    }
    Path::new(&full)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or(full)
}

struct ChildSearch {
    host_pid: u32,
    found: Option<String>,
}

unsafe extern "system" fn child_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        let ctx = &mut *(lparam.0 as *mut ChildSearch);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != 0 && pid != ctx.host_pid {
            let exe = process_exe_name(pid);
            if !exe.is_empty() && !exe.eq_ignore_ascii_case("ApplicationFrameHost.exe") {
                ctx.found = Some(exe);
                return BOOL(0);
            }
        }
        BOOL(1)
    }
}

/// UWP apps (Calculator, Settings, Photos, etc.) are hosted in ApplicationFrameHost.exe;
/// looks for the real process in a child window.
fn real_uwp_app(hwnd: HWND, host_pid: u32) -> Option<String> {
    let mut search = ChildSearch {
        host_pid,
        found: None,
    };
    unsafe {
        let _ = EnumChildWindows(
            Some(hwnd),
            Some(child_window_proc),
            LPARAM(&mut search as *mut ChildSearch as isize),
        );
    }
    search.found
}

fn window_info_for(
    hwnd: HWND,
    fg: HWND,
    monitors: &[MonitorInfo],
    cache: &mut HashMap<u32, String>,
    z: usize,
) -> Option<WindowInfo> {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            return None;
        }
        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return None;
        }
        let title_len = GetWindowTextLengthW(hwnd);
        if title_len <= 0 {
            return None;
        }
        let mut title_buf = vec![0u16; title_len as usize + 1];
        let copied = GetWindowTextW(hwnd, &mut title_buf);
        let title = wide_to_string(&title_buf[..copied.max(0) as usize]);
        if title.is_empty() {
            return None;
        }
        let mut class_buf = [0u16; 256];
        let class_len = GetClassNameW(hwnd, &mut class_buf);
        let class = wide_to_string(&class_buf[..class_len.max(0) as usize]);

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let mut app = cache
            .entry(pid)
            .or_insert_with(|| process_exe_name(pid))
            .clone();
        if app.eq_ignore_ascii_case("ApplicationFrameHost.exe") {
            if let Some(real) = real_uwp_app(hwnd, pid) {
                app = real;
            }
        }
        if app.is_empty() {
            app = "unknown".to_string();
        }

        let minimized = IsIconic(hwnd).as_bool();
        let maximized = IsZoomed(hwnd).as_bool();

        let mut rect = RECT::default();
        let dwm_ok = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut c_void,
            size_of::<RECT>() as u32,
        )
        .is_ok();
        if !dwm_ok || minimized {
            if GetWindowRect(hwnd, &mut rect).is_err() {
                return None;
            }
        }
        let bounds = Rect {
            x: rect.left,
            y: rect.top,
            width: rect.right - rect.left,
            height: rect.bottom - rect.top,
        };
        if bounds.width <= 0 || bounds.height <= 0 {
            return None;
        }

        let monitor = if minimized {
            None
        } else {
            let c = bounds.center();
            monitors
                .iter()
                .find(|m| c.x >= m.x && c.x < m.x + m.width && c.y >= m.y && c.y < m.y + m.height)
                .map(|m| m.index)
        };

        Some(WindowInfo {
            id: hwnd_to_id(hwnd),
            pid,
            app,
            title,
            class,
            rect: bounds,
            minimized,
            maximized,
            focused: hwnd == fg,
            monitor,
            z,
        })
    }
}

/// Enumerates visible top-level windows with a title, excluding cloaked and tool windows.
/// Returns windows in Z-order (0 = topmost).
pub fn list_windows() -> Result<Vec<WindowInfo>> {
    let monitors = display::list_monitors()?;
    let fg = unsafe { GetForegroundWindow() };
    let mut ctx = EnumCtx {
        windows: Vec::new(),
        fg,
        monitors,
        pid_cache: HashMap::new(),
    };
    unsafe {
        EnumWindows(
            Some(enum_window_proc),
            LPARAM(&mut ctx as *mut EnumCtx as isize),
        )
        .ctx("EnumWindows")?;
    }
    Ok(ctx.windows)
}

struct EnumCtx {
    windows: Vec<WindowInfo>,
    fg: HWND,
    monitors: Vec<MonitorInfo>,
    pid_cache: HashMap<u32, String>,
}

unsafe extern "system" fn enum_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        let ctx = &mut *(lparam.0 as *mut EnumCtx);
        let z = ctx.windows.len();
        if let Some(info) = window_info_for(hwnd, ctx.fg, &ctx.monitors, &mut ctx.pid_cache, z) {
            ctx.windows.push(info);
        }
        BOOL(1)
    }
}

/// First window (in Z-order) that matches the selector.
pub fn find_window(selector: &WindowSelector) -> Result<WindowInfo> {
    list_windows()?
        .into_iter()
        .find(|w| selector.matches(w))
        .ok_or_else(|| JumError::NotFound(format!("window matching {}", selector.describe())))
}

fn stop_requested(stop: Option<&dyn Fn() -> bool>) -> bool {
    stop.map(|f| f()).unwrap_or(false) || crate::control::cancelled()
}

pub fn wait_for_window(
    selector: &WindowSelector,
    timeout_ms: u64,
    poll_ms: u64,
    stop: Option<&dyn Fn() -> bool>,
) -> Result<WaitWindowResult> {
    let start = Instant::now();
    let timeout = Duration::from_millis(timeout_ms.max(1));
    let poll = Duration::from_millis(poll_ms.clamp(15, 1_000));
    loop {
        if stop_requested(stop) {
            return Err(JumError::msg("interrupted while waiting for window"));
        }
        if let Some(w) = list_windows()?.into_iter().find(|w| selector.matches(w)) {
            return Ok(WaitWindowResult {
                found: Some(w),
                elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
            });
        }
        if start.elapsed() >= timeout {
            return Ok(WaitWindowResult {
                found: None,
                elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
            });
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        let mut left = poll.min(remaining.max(Duration::from_millis(1)));
        while !left.is_zero() {
            if stop_requested(stop) {
                return Err(JumError::msg("interrupted while waiting for window"));
            }
            let chunk = left.min(Duration::from_millis(50));
            thread::sleep(chunk);
            left = left.saturating_sub(chunk);
        }
    }
}

/// Brings a window to the foreground (restoring it if minimized). Fails if it does not end up in the foreground.
pub fn focus_hwnd(hwnd: HWND) -> Result<()> {
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return Err(JumError::NotFound(
                "window handle is no longer valid".into(),
            ));
        }
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        thread::sleep(Duration::from_millis(20));

        if GetForegroundWindow() != hwnd {
            activate_with_attach(hwnd);
            thread::sleep(Duration::from_millis(25));
        }
        if GetForegroundWindow() != hwnd {
            // Tapping Alt unlocks the Windows foreground restriction.
            let _ = crate::input::press("alt", &Default::default());
            activate_with_attach(hwnd);
            thread::sleep(Duration::from_millis(30));
        }
        if GetForegroundWindow() != hwnd {
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
            thread::sleep(Duration::from_millis(30));
            let _ = ShowWindow(hwnd, SW_RESTORE);
            thread::sleep(Duration::from_millis(40));
            let _ = SetForegroundWindow(hwnd);
            thread::sleep(Duration::from_millis(30));
        }
        if GetForegroundWindow() != hwnd {
            return Err(JumError::msg(
                "could not bring window to foreground (Windows foreground lock, elevated target, or another window stealing focus)",
            ));
        }
        Ok(())
    }
}

unsafe fn activate_with_attach(hwnd: HWND) {
    unsafe {
        let fg = GetForegroundWindow();
        let cur_tid = GetCurrentThreadId();
        let fg_tid = if fg.0.is_null() {
            0
        } else {
            GetWindowThreadProcessId(fg, None)
        };
        let target_tid = GetWindowThreadProcessId(hwnd, None);
        let attached_fg = if fg_tid != 0 && fg_tid != cur_tid {
            AttachThreadInput(cur_tid, fg_tid, true).as_bool()
        } else {
            false
        };
        let attached_target = if target_tid != 0 && target_tid != cur_tid && target_tid != fg_tid {
            AttachThreadInput(cur_tid, target_tid, true).as_bool()
        } else {
            false
        };
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        if attached_target {
            let _ = AttachThreadInput(cur_tid, target_tid, false);
        }
        if attached_fg {
            let _ = AttachThreadInput(cur_tid, fg_tid, false);
        }
    }
}

/// Focuses the first window that matches the selector and returns its updated info.
pub fn focus_window(selector: &WindowSelector) -> Result<WindowInfo> {
    let info = find_window(selector)?;
    let hwnd = hwnd_from_id(info.id);
    focus_hwnd(hwnd)?;
    list_windows()?
        .into_iter()
        .find(|w| w.id == info.id)
        .ok_or_else(|| JumError::NotFound("window disappeared after focus".into()))
}

/// Launches an executable, shortcut, URL, or `shell:AppsFolder\...` via ShellExecuteEx.
pub fn shell_execute(target: &str, args: Option<&str>, cwd: Option<&str>) -> Result<Option<u32>> {
    if crate::control::cancelled() {
        return Err(JumError::msg("interrupted before launching"));
    }
    // UWP/MSIX apps are launched with explorer.exe + shell:AppsFolder\<AUMID>.
    let owned;
    let (target, args) = if target.to_lowercase().starts_with("shell:") {
        owned = format!("{} {}", target, args.unwrap_or(""));
        ("explorer.exe", Some(owned.trim()))
    } else {
        (target, args)
    };
    let verb = to_wide("open");
    let file = to_wide(target);
    let params = args.filter(|s| !s.is_empty()).map(to_wide);
    let dir = cwd.filter(|s| !s.is_empty()).map(to_wide);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: params
            .as_ref()
            .map(|v| PCWSTR(v.as_ptr()))
            .unwrap_or(PCWSTR::null()),
        lpDirectory: dir
            .as_ref()
            .map(|v| PCWSTR(v.as_ptr()))
            .unwrap_or(PCWSTR::null()),
        nShow: SW_SHOWNORMAL.0 as i32,
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut info).ctx(format!("ShellExecuteExW({target:?})"))?;
        if !info.hProcess.0.is_null() {
            let pid = GetProcessId(info.hProcess);
            let _ = CloseHandle(info.hProcess);
            return Ok(if pid != 0 { Some(pid) } else { None });
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_callback_short_circuits_before_global_cancel() {
        let stop = || true;
        assert!(stop_requested(Some(&stop)));
    }

    #[test]
    fn hwnd_id_roundtrip_is_lossless() {
        let id = 0x1234_5678_i64;
        assert_eq!(hwnd_to_id(hwnd_from_id(id)), id);
    }
}
