use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;

use crate::error::{JumError, Result, Win32Ext};

static CLIP_LOCK: Mutex<()> = Mutex::new(());

const CF_UNICODETEXT_U32: u32 = CF_UNICODETEXT.0 as u32;

fn lock() -> std::sync::MutexGuard<'static, ()> {
    CLIP_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn open_clipboard_retry() -> Result<()> {
    let mut last_err = None;
    for _ in 0..12 {
        match unsafe { OpenClipboard(None) } {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                thread::sleep(Duration::from_millis(15));
            }
        }
    }
    Err(JumError::Win32 {
        context: "OpenClipboard".into(),
        source: last_err.unwrap_or_else(windows::core::Error::from_thread),
    })
}

/// Lee texto Unicode del portapapeles (cadena vacía si no hay texto).
pub fn read_text() -> Result<String> {
    let _guard = lock();
    open_clipboard_retry()?;
    let res = (|| -> Result<String> {
        if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT_U32) }.is_err() {
            return Ok(String::new());
        }
        let h = unsafe { GetClipboardData(CF_UNICODETEXT_U32) }.ctx("GetClipboardData")?;
        let hglobal = HGLOBAL(h.0);
        let ptr = unsafe { GlobalLock(hglobal) } as *const u16;
        if ptr.is_null() {
            return Err(JumError::msg("GlobalLock failed while reading clipboard"));
        }
        let mut len = 0usize;
        while len < 8_000_000 {
            let ch = unsafe { *ptr.add(len) };
            if ch == 0 {
                break;
            }
            len += 1;
        }
        let text = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(ptr, len) });
        let _ = unsafe { GlobalUnlock(hglobal) };
        Ok(text)
    })();
    let _ = unsafe { CloseClipboard() };
    res
}

/// Escribe texto Unicode en el portapapeles (reintenta si otro proceso lo tiene abierto).
pub fn write_text(text: &str) -> Result<()> {
    let _guard = lock();
    let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = units.len() * 2;

    open_clipboard_retry()?;
    let res = (|| -> Result<()> {
        unsafe { EmptyClipboard() }.ctx("EmptyClipboard")?;
        let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) }.ctx("GlobalAlloc")?;
        let ptr = unsafe { GlobalLock(hglobal) };
        if ptr.is_null() {
            unsafe {
                let _ = GlobalFree(Some(hglobal));
            }
            return Err(JumError::msg("GlobalLock failed while writing clipboard"));
        }
        unsafe {
            std::ptr::copy_nonoverlapping(units.as_ptr() as *const u8, ptr as *mut u8, bytes);
            let _ = GlobalUnlock(hglobal);
        }
        match unsafe { SetClipboardData(CF_UNICODETEXT_U32, Some(HANDLE(hglobal.0))) } {
            Ok(_) => Ok(()),
            Err(e) => {
                unsafe {
                    let _ = GlobalFree(Some(hglobal));
                }
                Err(JumError::Win32 {
                    context: "SetClipboardData".into(),
                    source: e,
                })
            }
        }
    })();
    let _ = unsafe { CloseClipboard() };
    res
}
