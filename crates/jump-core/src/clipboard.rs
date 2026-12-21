use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::CF_UNICODETEXT;

use crate::error::{JumError, Result, Win32Ext};

static CLIP_LOCK: Mutex<()> = Mutex::new(());

const CF_UNICODETEXT_U32: u32 = CF_UNICODETEXT.0 as u32;

/// Maximum Unicode text size accepted by the public clipboard read/write API.
pub const MAX_CLIPBOARD_TEXT_UNITS: usize = 4_000_000;
/// Maximum total bytes retained while snapshotting the clipboard for internal paste.
const MAX_CLIPBOARD_SNAPSHOT_BYTES: usize = 32 * 1024 * 1024;
/// Maximum size of a single memory-backed clipboard format retained for restore.
const MAX_CLIPBOARD_FORMAT_BYTES: usize = 16 * 1024 * 1024;
/// Maximum number of clipboard formats retained for restore.
const MAX_CLIPBOARD_FORMATS: usize = 128;
/// Total attempts to open the clipboard while another process owns it.
const OPEN_ATTEMPTS: u32 = 12;
const OPEN_RETRY_MS: u64 = 15;

fn lock() -> std::sync::MutexGuard<'static, ()> {
    CLIP_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn open_clipboard_retry_with(check_cancel: bool) -> Result<()> {
    let mut last_err = None;
    for _ in 0..OPEN_ATTEMPTS {
        if check_cancel && crate::control::cancelled() {
            return Err(JumError::msg("cancelled while opening clipboard"));
        }
        match unsafe { OpenClipboard(None) } {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                thread::sleep(Duration::from_millis(OPEN_RETRY_MS));
            }
        }
    }
    Err(JumError::Win32 {
        context: "OpenClipboard".into(),
        source: last_err.unwrap_or_else(windows::core::Error::from_thread),
    })
}

fn open_clipboard_retry() -> Result<()> {
    open_clipboard_retry_with(true)
}

fn text_units(text: &str) -> Result<Vec<u16>> {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    if units.len() >= MAX_CLIPBOARD_TEXT_UNITS {
        return Err(JumError::invalid(format!(
            "clipboard text exceeds the {MAX_CLIPBOARD_TEXT_UNITS} UTF-16 unit limit"
        )));
    }
    units.push(0);
    Ok(units)
}

/// Standard formats that are GDI handles or private/synthesized handles rather than
/// plain memory blocks cannot be safely snapshotted and restored by copying bytes.
fn format_is_compatible(format: u32) -> bool {
    !matches!(
        format,
        // CF_BITMAP, CF_METAFILEPICT, CF_PALETTE, CF_ENHMETAFILE
        2 | 3 | 9 | 14
            // CF_OWNERDISPLAY and CF_DSP* formats
            | 0x0080..=0x0083
            // CF_PRIVATEFIRST..CF_PRIVATELAST and CF_GDIOBJFIRST..CF_GDIOBJLAST
            | 0x0200..=0x03FF
    )
}

fn add_snapshot_bytes(total: &mut usize, add: usize) -> Result<()> {
    let next = total
        .checked_add(add)
        .ok_or_else(|| JumError::msg("clipboard snapshot size overflow"))?;
    if next > MAX_CLIPBOARD_SNAPSHOT_BYTES {
        return Err(JumError::msg(format!(
            "clipboard snapshot exceeds the {MAX_CLIPBOARD_SNAPSHOT_BYTES} byte limit"
        )));
    }
    *total = next;
    Ok(())
}

/// Reads the bytes of one memory-backed clipboard format. Called with the clipboard open.
fn read_format_bytes(format: u32) -> Result<Vec<u8>> {
    let h = unsafe { GetClipboardData(format) }.ctx("GetClipboardData")?;
    let hglobal = HGLOBAL(h.0);
    let size = unsafe { GlobalSize(hglobal) };
    if size == 0 {
        return Err(JumError::msg(format!(
            "clipboard format {format} is empty or not memory-backed"
        )));
    }
    if size > MAX_CLIPBOARD_FORMAT_BYTES {
        return Err(JumError::msg(format!(
            "clipboard format {format} exceeds the {MAX_CLIPBOARD_FORMAT_BYTES} byte limit"
        )));
    }
    let ptr = unsafe { GlobalLock(hglobal) } as *const u8;
    if ptr.is_null() {
        return Err(JumError::msg(format!(
            "GlobalLock failed while reading clipboard format {format}"
        )));
    }
    let mut bytes = vec![0u8; size];
    unsafe {
        std::ptr::copy_nonoverlapping(ptr, bytes.as_mut_ptr(), size);
        let _ = GlobalUnlock(hglobal);
    }
    Ok(bytes)
}

/// Complete snapshot of all memory-backed clipboard formats.
#[derive(Debug, Clone)]
struct ClipboardSnapshot {
    formats: Vec<(u32, Vec<u8>)>,
}

/// Captures every compatible format currently on the open clipboard.
fn snapshot_open(sequence: u32) -> Result<ClipboardSnapshot> {
    if sequence == 0 {
        return Err(JumError::msg(
            "clipboard sequence number is unavailable; refusing to overwrite",
        ));
    }
    let mut formats: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut total_bytes = 0usize;
    let mut format = 0u32;
    loop {
        format = unsafe { EnumClipboardFormats(format) };
        if format == 0 {
            break;
        }
        if formats.len() >= MAX_CLIPBOARD_FORMATS {
            return Err(JumError::msg(format!(
                "clipboard has more than {MAX_CLIPBOARD_FORMATS} formats"
            )));
        }
        if !format_is_compatible(format) {
            return Err(JumError::msg(format!(
                "clipboard format {format} is not safely restorable"
            )));
        }
        let bytes = read_format_bytes(format)?;
        add_snapshot_bytes(&mut total_bytes, bytes.len())?;
        formats.push((format, bytes));
    }
    Ok(ClipboardSnapshot { formats })
}

/// Writes memory bytes into an already-open clipboard as `format`. Returns the newly
/// allocated handle if the caller needs to free it on error.
unsafe fn alloc_global_bytes(bytes: &[u8]) -> Result<HGLOBAL> {
    let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) }.ctx("GlobalAlloc")?;
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        unsafe {
            let _ = GlobalFree(Some(hglobal));
        }
        return Err(JumError::msg("GlobalLock failed while writing clipboard"));
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
        let _ = GlobalUnlock(hglobal);
    }
    Ok(hglobal)
}

/// Sets one memory-backed format on an already-open clipboard. On success the system owns
/// the allocated handle.
fn set_format_bytes_on_open(format: u32, bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() {
        return Err(JumError::msg("refusing to restore empty clipboard data"));
    }
    let hglobal = unsafe { alloc_global_bytes(bytes)? };
    match unsafe { SetClipboardData(format, Some(HANDLE(hglobal.0))) } {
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
}

/// Replaces the clipboard text while it is already open.
fn set_text_on_open(text: &str) -> Result<()> {
    let units = text_units(text)?;
    let bytes = units
        .len()
        .checked_mul(2)
        .ok_or_else(|| JumError::msg("clipboard text size overflow"))?;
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
}

/// Reads Unicode text from the clipboard (empty string if there is no text).
pub fn read_text() -> Result<String> {
    let _guard = lock();
    open_clipboard_retry()?;
    let res = (|| -> Result<String> {
        if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT_U32) }.is_err() {
            return Ok(String::new());
        }
        let h = unsafe { GetClipboardData(CF_UNICODETEXT_U32) }.ctx("GetClipboardData")?;
        let hglobal = HGLOBAL(h.0);
        let size = unsafe { GlobalSize(hglobal) };
        if size == 0 {
            return Ok(String::new());
        }
        // Bound both the lock window and the slice scanned for the terminator.
        let max_units = (size / 2).min(MAX_CLIPBOARD_TEXT_UNITS + 1);
        let ptr = unsafe { GlobalLock(hglobal) } as *const u16;
        if ptr.is_null() {
            return Err(JumError::msg("GlobalLock failed while reading clipboard"));
        }
        let mut len = 0usize;
        while len < max_units {
            let ch = unsafe { *ptr.add(len) };
            if ch == 0 {
                break;
            }
            len += 1;
        }
        let terminated = len < max_units;
        let text = if len > MAX_CLIPBOARD_TEXT_UNITS {
            None
        } else {
            Some(String::from_utf16_lossy(unsafe {
                std::slice::from_raw_parts(ptr, len)
            }))
        };
        let _ = unsafe { GlobalUnlock(hglobal) };
        if len > MAX_CLIPBOARD_TEXT_UNITS {
            return Err(JumError::msg(format!(
                "clipboard text exceeds the {MAX_CLIPBOARD_TEXT_UNITS} UTF-16 unit limit"
            )));
        }
        if !terminated {
            return Err(JumError::msg("clipboard text is not NUL-terminated"));
        }
        Ok(text.unwrap_or_default())
    })();
    let _ = unsafe { CloseClipboard() };
    res
}

/// Writes Unicode text to the clipboard (retries if another process has it open).
pub fn write_text(text: &str) -> Result<()> {
    let _guard = lock();
    open_clipboard_retry()?;
    let res = (|| -> Result<()> { set_text_on_open(text) })();
    let _ = unsafe { CloseClipboard() };
    res
}

/// Backup returned by an internal paste that replaced the clipboard with new text.
#[derive(Debug, Clone)]
pub(crate) struct PasteBackup {
    snapshot: ClipboardSnapshot,
    written_sequence: u32,
}

fn should_restore(current_sequence: u32, written_sequence: u32) -> bool {
    written_sequence != 0 && current_sequence == written_sequence
}

/// Atomically snapshots every compatible clipboard format and replaces the text.
/// If the snapshot cannot be taken safely, the clipboard is left untouched and an error
/// is returned so the caller can fall back to Unicode typing.
pub(crate) fn begin_paste_text(text: &str) -> Result<PasteBackup> {
    let _guard = lock();
    // Validate text size before opening/modifying the clipboard.
    let _ = text_units(text)?;
    open_clipboard_retry()?;
    let res = (|| -> Result<PasteBackup> {
        let initial_sequence = unsafe { GetClipboardSequenceNumber() };
        if initial_sequence == 0 {
            return Err(JumError::msg(
                "clipboard sequence number is unavailable; refusing to replace clipboard",
            ));
        }
        let snapshot = snapshot_open(initial_sequence)?;
        set_text_on_open(text)?;
        let written_sequence = unsafe { GetClipboardSequenceNumber() };
        if written_sequence == 0 {
            // Cannot verify future changes; restore immediately while the clipboard is open.
            let _ = unsafe { EmptyClipboard() };
            for (format, bytes) in &snapshot.formats {
                let _ = set_format_bytes_on_open(*format, bytes);
            }
            return Err(JumError::msg(
                "clipboard sequence number became unavailable; restore aborted",
            ));
        }
        Ok(PasteBackup {
            snapshot,
            written_sequence,
        })
    })();
    let _ = unsafe { CloseClipboard() };
    res
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestoreOutcome {
    Restored,
    SkippedChanged,
}

/// Restores all snapshotted formats only if the clipboard sequence still matches the
/// sequence observed when JUMP wrote the paste text. Otherwise a user or another app
/// changed the clipboard in the meantime and it is left untouched.
pub(crate) fn restore_backup(backup: &PasteBackup) -> Result<RestoreOutcome> {
    let _guard = lock();
    // Cleanup must still try when cancellation was requested during the paste.
    open_clipboard_retry_with(false)?;
    let res = (|| -> Result<RestoreOutcome> {
        let current = unsafe { GetClipboardSequenceNumber() };
        if !should_restore(current, backup.written_sequence) {
            return Ok(RestoreOutcome::SkippedChanged);
        }
        unsafe { EmptyClipboard() }.ctx("EmptyClipboard")?;
        for (format, bytes) in &backup.snapshot.formats {
            set_format_bytes_on_open(*format, bytes)?;
        }
        Ok(RestoreOutcome::Restored)
    })();
    let _ = unsafe { CloseClipboard() };
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compatibility_rejects_handle_formats_and_accepts_memory_formats() {
        assert!(!format_is_compatible(2)); // CF_BITMAP
        assert!(!format_is_compatible(3)); // CF_METAFILEPICT
        assert!(!format_is_compatible(9)); // CF_PALETTE
        assert!(!format_is_compatible(14)); // CF_ENHMETAFILE
        assert!(!format_is_compatible(0x0080)); // CF_OWNERDISPLAY
        assert!(!format_is_compatible(0x0082)); // CF_DSPMETAFILEPICT
        assert!(!format_is_compatible(0x0200)); // CF_PRIVATEFIRST
        assert!(!format_is_compatible(0x0300)); // CF_GDIOBJFIRST
        assert!(format_is_compatible(1)); // CF_TEXT
        assert!(format_is_compatible(8)); // CF_DIB
        assert!(format_is_compatible(13)); // CF_UNICODETEXT
        assert!(format_is_compatible(15)); // CF_HDROP
        assert!(format_is_compatible(0xC123)); // registered format
    }

    #[test]
    fn text_units_appends_nul_and_bounds_length() {
        let units = text_units("hi").expect("short text");
        assert_eq!(units, vec![b'h' as u16, b'i' as u16, 0]);
        assert!(text_units(&"a".repeat(MAX_CLIPBOARD_TEXT_UNITS)).is_err());
    }

    #[test]
    fn snapshot_budget_is_bounded() {
        let mut total = 0usize;
        assert!(add_snapshot_bytes(&mut total, 1024).is_ok());
        assert_eq!(total, 1024);
        assert!(add_snapshot_bytes(&mut total, MAX_CLIPBOARD_SNAPSHOT_BYTES).is_err());
        assert_eq!(total, 1024);
        assert!(add_snapshot_bytes(&mut total, usize::MAX).is_err());
    }

    #[test]
    fn restore_requires_matching_nonzero_sequence() {
        assert!(!should_restore(7, 0));
        assert!(!should_restore(8, 7));
        assert!(should_restore(7, 7));
    }
}
