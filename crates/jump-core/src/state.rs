use std::ffi::c_void;
use std::mem::size_of;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::SystemInformation::{
    GetTickCount, GlobalMemoryStatusEx, MEMORYSTATUSEX,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

use crate::capture;
use crate::display;
use crate::error::Result;
use crate::types::{Point, SystemState};
use crate::util::round2;
use crate::windowing;

fn is_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut TOKEN_ELEVATION as *mut c_void),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

fn memory_mb() -> (u64, u64) {
    unsafe {
        let mut mem = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        if GlobalMemoryStatusEx(&mut mem).is_ok() {
            let total = mem.ullTotalPhys / (1024 * 1024);
            let avail = mem.ullAvailPhys / (1024 * 1024);
            (total, total.saturating_sub(avail))
        } else {
            (0, 0)
        }
    }
}

fn idle_seconds() -> f64 {
    unsafe {
        let mut lii = LASTINPUTINFO {
            cbSize: size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        if GetLastInputInfo(&mut lii).as_bool() {
            let now = GetTickCount();
            let idle_ms = now.wrapping_sub(lii.dwTime);
            round2(idle_ms as f64 / 1000.0)
        } else {
            0.0
        }
    }
}

/// Estado compacto del sistema: monitores, cursor, ventana activa, idle, elevación y memoria.
pub fn system_state() -> Result<SystemState> {
    let monitors = display::list_monitors()?;
    let wins = windowing::list_windows()?;
    let foreground = wins.iter().find(|w| w.focused).cloned();
    let window_count = wins.len();
    let screen = display::virtual_screen();
    let (cx, cy) = capture::cursor_pos()?;
    let (total_mb, used_mb) = memory_mb();

    Ok(SystemState {
        screen,
        cursor: Point { x: cx, y: cy },
        foreground,
        monitors,
        idle_seconds: idle_seconds(),
        elevated: is_elevated(),
        memory_total_mb: total_mb,
        memory_used_mb: used_mb,
        window_count,
    })
}
