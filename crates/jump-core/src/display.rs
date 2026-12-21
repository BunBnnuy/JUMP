use std::mem::size_of;

use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    DISPLAY_DEVICEW, EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR,
    MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, MONITORINFOF_PRIMARY, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};
use windows::core::{BOOL, PCWSTR};

use crate::error::{JumError, Result, check_bool};
use crate::types::{MonitorInfo, MonitorSel, Rect, ScreenshotOpts};
use crate::util::wide_array_to_string;

struct RawMonitor {
    rect: Rect,
    work: Rect,
    primary: bool,
    name: String,
    device: String,
    dpi: u32,
}

/// Rectangle of the full virtual desktop in physical pixels.
pub fn virtual_screen() -> Rect {
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        if w <= 0 || h <= 0 {
            let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let _ = w;
            Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            }
        } else {
            Rect {
                x,
                y,
                width: w,
                height: h,
            }
        }
    }
}

unsafe extern "system" fn enum_monitor_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    unsafe {
        let list = &mut *(lparam.0 as *mut Vec<RawMonitor>);
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(
            hmon,
            std::ptr::addr_of_mut!(mi.monitorInfo).cast::<MONITORINFO>(),
        )
        .as_bool()
        {
            let r = mi.monitorInfo.rcMonitor;
            let wk = mi.monitorInfo.rcWork;
            let mut dx: u32 = 96;
            let mut dy: u32 = 96;
            if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_err() {
                dx = 96;
            }
            let name = wide_array_to_string(&mi.szDevice);
            let device = display_device_name(&mi.szDevice);
            list.push(RawMonitor {
                rect: Rect {
                    x: r.left,
                    y: r.top,
                    width: r.right - r.left,
                    height: r.bottom - r.top,
                },
                work: Rect {
                    x: wk.left,
                    y: wk.top,
                    width: wk.right - wk.left,
                    height: wk.bottom - wk.top,
                },
                primary: (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
                name,
                device,
                dpi: dx.max(96),
            });
        }
        BOOL(1)
    }
}

fn display_device_name(device: &[u16; 32]) -> String {
    unsafe {
        let mut dd = DISPLAY_DEVICEW::default();
        dd.cb = size_of::<DISPLAY_DEVICEW>() as u32;
        if EnumDisplayDevicesW(PCWSTR(device.as_ptr()), 0, &mut dd, 0).as_bool() {
            wide_array_to_string(&dd.DeviceString)
        } else {
            String::new()
        }
    }
}

/// Enumerates physical monitors; the primary comes first (index 0).
pub fn list_monitors() -> Result<Vec<MonitorInfo>> {
    if crate::control::cancelled() {
        return Err(JumError::msg("monitor enumeration cancelled"));
    }
    let mut raw: Vec<RawMonitor> = Vec::new();
    unsafe {
        let ok = EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitor_proc),
            LPARAM(&mut raw as *mut Vec<RawMonitor> as isize),
        );
        check_bool(ok, "EnumDisplayMonitors")?;
    }
    if raw.is_empty() {
        let vs = virtual_screen();
        raw.push(RawMonitor {
            rect: vs,
            work: vs,
            primary: true,
            name: r"\\.\DISPLAY1".to_string(),
            device: String::new(),
            dpi: 96,
        });
    }
    raw.sort_by_key(|m| !m.primary);
    Ok(raw
        .into_iter()
        .enumerate()
        .map(|(index, m)| MonitorInfo {
            index,
            name: m.name,
            device: m.device,
            x: m.rect.x,
            y: m.rect.y,
            width: m.rect.width,
            height: m.rect.height,
            work: m.work,
            primary: m.primary,
            dpi: m.dpi,
            scale: (m.dpi as f64 / 96.0 * 100.0).round() / 100.0,
        })
        .collect())
}

pub fn primary_monitor(monitors: &[MonitorInfo]) -> Option<&MonitorInfo> {
    monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| monitors.first())
}

/// Resolves the physical screen region to capture.
/// Priority: explicit `region` > `monitor` > primary.
pub fn resolve_capture_region(
    opts: &ScreenshotOpts,
    monitors: &[MonitorInfo],
) -> Result<(Rect, Option<usize>)> {
    let vs = virtual_screen();

    if let Some(region) = opts.region {
        if region.width <= 0 || region.height <= 0 {
            return Err(JumError::invalid(
                "region must have positive width and height",
            ));
        }
        let clamped = region.intersect(&vs).ok_or_else(|| {
            JumError::invalid(format!(
                "region {}x{}+{},{} is outside the virtual screen ({}x{}+{},{})",
                region.width, region.height, region.x, region.y, vs.width, vs.height, vs.x, vs.y
            ))
        })?;
        // Detects whether the region falls within a single monitor (informational).
        let mon = monitors
            .iter()
            .find(|m| {
                let mr = Rect {
                    x: m.x,
                    y: m.y,
                    width: m.width,
                    height: m.height,
                };
                mr.intersect(&clamped)
                    .map(|i| i == clamped)
                    .unwrap_or(false)
            })
            .map(|m| m.index);
        crate::capture::validate_region(clamped)?;
        return Ok((clamped, mon));
    }

    match &opts.monitor {
        None => {
            let m =
                primary_monitor(monitors).ok_or_else(|| JumError::msg("no monitors detected"))?;
            let rect = Rect {
                x: m.x,
                y: m.y,
                width: m.width,
                height: m.height,
            };
            crate::capture::validate_region(rect)?;
            Ok((rect, Some(m.index)))
        }
        Some(MonitorSel::Index(i)) => {
            let m = monitors.get(*i).ok_or_else(|| {
                JumError::invalid(format!(
                    "monitor index {i} out of range (0..{})",
                    monitors.len().saturating_sub(1)
                ))
            })?;
            let rect = Rect {
                x: m.x,
                y: m.y,
                width: m.width,
                height: m.height,
            };
            crate::capture::validate_region(rect)?;
            Ok((rect, Some(m.index)))
        }
        Some(MonitorSel::Name(name)) => {
            let key = name.trim().to_lowercase();
            match key.as_str() {
                "all" | "virtual" | "desktop" => {
                    crate::capture::validate_region(vs)?;
                    Ok((vs, None))
                }
                "primary" | "main" => {
                    let m = primary_monitor(monitors)
                        .ok_or_else(|| JumError::msg("no monitors detected"))?;
                    let rect = Rect {
                        x: m.x,
                        y: m.y,
                        width: m.width,
                        height: m.height,
                    };
                    crate::capture::validate_region(rect)?;
                    Ok((rect, Some(m.index)))
                }
                _ => {
                    if let Ok(i) = key.parse::<usize>() {
                        let m = monitors.get(i).ok_or_else(|| {
                            JumError::invalid(format!("monitor index {i} out of range"))
                        })?;
                        let rect = Rect {
                            x: m.x,
                            y: m.y,
                            width: m.width,
                            height: m.height,
                        };
                        crate::capture::validate_region(rect)?;
                        return Ok((rect, Some(m.index)));
                    }
                    let m = monitors
                        .iter()
                        .find(|m| {
                            m.name.to_lowercase().contains(&key)
                                || m.device.to_lowercase().contains(&key)
                        })
                        .ok_or_else(|| JumError::invalid(format!("unknown monitor {name:?}")))?;
                    let rect = Rect {
                        x: m.x,
                        y: m.y,
                        width: m.width,
                        height: m.height,
                    };
                    crate::capture::validate_region(rect)?;
                    Ok((rect, Some(m.index)))
                }
            }
        }
    }
}
