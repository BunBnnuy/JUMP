//! Desktop-wide control gate for JUMP (cross-process, cross-thread, FIFO).
//!
//! The coordination state lives in a session-local named file mapping
//! (`Local\JUMP.Control.V1.Shared`) protected by a named mutex
//! (`Local\JUMP.Control.V1.Mutex`). Every process sharing the interactive session sees the same
//! queue, owner, pause and emergency state. A named auto-reset event wakes blocked waiters and
//! paused checkpoints promptly.
//!
//! Crash safety relies on native kernel objects: the OS destroys the mapping when the last handle
//! closes, abandons the mutex if its owner dies, and closes process handles. Stale queue/owner
//! entries are reaped by checking the recorded PID plus process creation time, so PID reuse is not
//! mistaken for a live owner.
//!
//! Input monitoring uses low-level keyboard and mouse hooks installed once per process. Events
//! flagged as injected by Windows (`LLKHF_INJECTED` / `LLMHF_INJECTED` and lower-integrity variants)
//! or tagged with [`JUMP_INPUT_TAG`] are ignored. Physical keyboard/mouse activity while a batch
//! owns control latches a takeover pause; Ctrl+Alt+Pause latches emergency stop, cancels all queued
//! waiters, cancels the active batch at its next checkpoint, and suspends new acquisitions until
//! [`rearm`] is called explicitly.
//!
//! Public API (see `logs/control.md` for handoff notes):
//! - [`Batch::acquire`], [`Batch::acquire_timeout`]
//! - [`Batch::checkpoint`], [`Batch::paused_duration`], [`Batch::job_id`], [`Batch::ticket`]
//! - [`cancelled`], [`status`], [`pause`], [`resume`], [`emergency`], [`rearm`]

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr as raw_ptr;
use std::ptr::{addr_of, addr_of_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_INVALID_PARAMETER, FILETIME, GetLastError, HANDLE, HWND,
    INVALID_HANDLE_VALUE, LPARAM, LRESULT, POINT, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    WPARAM,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, GetCurrentProcessId, GetProcessTimes, OpenProcess,
    PROCESS_ACCESS_RIGHTS, PROCESS_QUERY_LIMITED_INFORMATION, ReleaseMutex, SetEvent,
    WaitForSingleObject,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VIRTUAL_KEY, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_MENU, VK_PAUSE,
    VK_RCONTROL, VK_RMENU,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GA_ROOT, GetAncestor, GetClassNameW, GetForegroundWindow,
    GetMessageW, KBDLLHOOKSTRUCT, LLKHF_INJECTED, LLKHF_LOWER_IL_INJECTED, LLMHF_INJECTED,
    LLMHF_LOWER_IL_INJECTED, MSG, MSLLHOOKSTRUCT, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN,
    WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP, WindowFromPoint,
};
use windows::core::w;

/// Default maximum time a caller waits in the FIFO queue in [`Batch::acquire`].
pub const DEFAULT_QUEUE_TIMEOUT: Duration = Duration::from_secs(120);

/// Optional `dwExtraInfo` marker for JUMP-injected input. The hooks ignore events carrying this
/// marker even if Windows did not set an injected flag. `input.rs` currently leaves `dwExtraInfo`
/// at zero, so injected events are filtered by the OS injected flags.
pub const JUMP_INPUT_TAG: usize = 0x4A55_4D50;

const SHARED_MAGIC: u32 = 0x4A43_4D31; // "JCM1"
const SHARED_LAYOUT_VERSION: u32 = 1;
const MAX_QUEUE: usize = 64;
const JOB_ID_MAX: usize = 64;
const QUEUE_POLL_MS: u32 = 15;
const INFINITE_WAIT_MS: u32 = u32::MAX;
const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;

const MOD_CTRL_L: u32 = 1 << 0;
const MOD_CTRL_R: u32 = 1 << 1;
const MOD_ALT_L: u32 = 1 << 2;
const MOD_ALT_R: u32 = 1 << 3;
const MOD_PAUSE: u32 = 1 << 4;
const CTRL_BITS: u32 = MOD_CTRL_L | MOD_CTRL_R;
const ALT_BITS: u32 = MOD_ALT_L | MOD_ALT_R;

// ---------------------------------------------------------------------------
// Shared memory layout (plain data, stable across processes with the same build)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct QueueEntry {
    ticket: u64,
    start: u64,
    pid: u32,
    in_use: u32,
}

#[repr(C)]
struct SharedState {
    // Lock-free atomics: safe for hook callbacks and fast cancellation checks.
    owner_active: AtomicU32,
    pause_manual: AtomicU32,
    takeover_pause: AtomicU32,
    emergency: AtomicU32,
    emergency_epoch: AtomicU64,
    pause_epoch: AtomicU64,
    owner_batch_epoch: AtomicU64,
    owner_live_ticket: AtomicU64,
    // Protected by the named mutex.
    magic: u32,
    version: u32,
    size: u32,
    _reserved: u32,
    next_ticket: u64,
    owner_ticket: u64,
    owner_start: u64,
    owner_pid: u32,
    owner_job_len: u32,
    owner_job: [u8; JOB_ID_MAX],
    queue: [QueueEntry; MAX_QUEUE],
}

const SHARED_BYTES: usize = size_of::<SharedState>();

// Raw volatile helpers avoid creating Rust references into memory shared with other processes.
unsafe fn read_u32(p: *const u32) -> u32 {
    unsafe { raw_ptr::read_volatile(p) }
}

unsafe fn write_u32(p: *mut u32, value: u32) {
    unsafe { raw_ptr::write_volatile(p, value) }
}

unsafe fn read_u64(p: *const u64) -> u64 {
    unsafe { raw_ptr::read_volatile(p) }
}

unsafe fn write_u64(p: *mut u64, value: u64) {
    unsafe { raw_ptr::write_volatile(p, value) }
}

unsafe fn read_job(p: *const [u8; JOB_ID_MAX]) -> [u8; JOB_ID_MAX] {
    unsafe { raw_ptr::read_volatile(p) }
}

unsafe fn write_job(p: *mut [u8; JOB_ID_MAX], value: [u8; JOB_ID_MAX]) {
    unsafe { raw_ptr::write_volatile(p, value) }
}

unsafe fn read_entry(p: *const QueueEntry) -> QueueEntry {
    unsafe { raw_ptr::read_volatile(p) }
}

/// Initializes a zeroed/new shared mapping or leaves an existing valid mapping untouched.
/// Caller must hold the shared mutex.
unsafe fn init_shared_if_needed(ptr: *mut SharedState) {
    unsafe {
        let magic = read_u32(addr_of!((*ptr).magic));
        let version = read_u32(addr_of!((*ptr).version));
        let size = read_u32(addr_of!((*ptr).size));
        if magic == SHARED_MAGIC && version == SHARED_LAYOUT_VERSION && size == SHARED_BYTES as u32
        {
            if read_u64(addr_of!((*ptr).next_ticket)) == 0 {
                write_u64(addr_of_mut!((*ptr).next_ticket), 1);
            }
            return;
        }
        raw_ptr::write_bytes(ptr as *mut u8, 0, SHARED_BYTES);
        (*ptr).owner_active.store(0, Ordering::Relaxed);
        (*ptr).pause_manual.store(0, Ordering::Relaxed);
        (*ptr).takeover_pause.store(0, Ordering::Relaxed);
        (*ptr).emergency.store(0, Ordering::Relaxed);
        (*ptr).emergency_epoch.store(0, Ordering::Relaxed);
        (*ptr).pause_epoch.store(0, Ordering::Relaxed);
        (*ptr).owner_batch_epoch.store(0, Ordering::Relaxed);
        (*ptr).owner_live_ticket.store(0, Ordering::Relaxed);
        write_u32(addr_of_mut!((*ptr).version), SHARED_LAYOUT_VERSION);
        write_u32(addr_of_mut!((*ptr).size), SHARED_BYTES as u32);
        write_u32(addr_of_mut!((*ptr).owner_pid), 0);
        write_u32(addr_of_mut!((*ptr).owner_job_len), 0);
        write_u64(addr_of_mut!((*ptr).next_ticket), 1);
        write_u64(addr_of_mut!((*ptr).owner_ticket), 0);
        write_u64(addr_of_mut!((*ptr).owner_start), 0);
        write_u32(addr_of_mut!((*ptr).magic), SHARED_MAGIC);
    }
}

// ---------------------------------------------------------------------------
// Queue / owner helpers (caller holds the shared mutex unless noted otherwise)
// ---------------------------------------------------------------------------

unsafe fn enqueue_locked(
    ptr: *mut SharedState,
    ticket: u64,
    pid: u32,
    start: u64,
) -> Result<(), String> {
    unsafe {
        for i in 0..MAX_QUEUE {
            let entry = read_entry(addr_of!((*ptr).queue[i]));
            if entry.in_use == 0 {
                // Publish the payload fields first and `in_use` last so a crash mid-write leaves
                // the slot free rather than a half-initialized waiter.
                let slot = addr_of_mut!((*ptr).queue[i]);
                write_u64(addr_of_mut!((*slot).ticket), ticket);
                write_u64(addr_of_mut!((*slot).start), start);
                write_u32(addr_of_mut!((*slot).pid), pid);
                write_u32(addr_of_mut!((*slot).in_use), 1);
                return Ok(());
            }
        }
    }
    Err(format!(
        "desktop control queue is full ({MAX_QUEUE} waiters)"
    ))
}

unsafe fn remove_ticket_locked(ptr: *mut SharedState, ticket: u64) -> bool {
    unsafe {
        for i in 0..MAX_QUEUE {
            let entry = read_entry(addr_of!((*ptr).queue[i]));
            if entry.in_use != 0 && entry.ticket == ticket {
                write_u32(addr_of_mut!((*ptr).queue[i].in_use), 0);
                return true;
            }
        }
    }
    false
}

unsafe fn has_ticket_locked(ptr: *mut SharedState, ticket: u64) -> bool {
    unsafe {
        for i in 0..MAX_QUEUE {
            let entry = read_entry(addr_of!((*ptr).queue[i]));
            if entry.in_use != 0 && entry.ticket == ticket {
                return true;
            }
        }
    }
    false
}

unsafe fn earliest_ticket_locked(ptr: *mut SharedState) -> Option<u64> {
    let mut earliest: Option<u64> = None;
    unsafe {
        for i in 0..MAX_QUEUE {
            let entry = read_entry(addr_of!((*ptr).queue[i]));
            if entry.in_use != 0 {
                earliest = Some(match earliest {
                    Some(current) => current.min(entry.ticket),
                    None => entry.ticket,
                });
            }
        }
    }
    earliest
}

unsafe fn queue_len_locked(ptr: *mut SharedState) -> usize {
    let mut count = 0usize;
    unsafe {
        for i in 0..MAX_QUEUE {
            if read_entry(addr_of!((*ptr).queue[i])).in_use != 0 {
                count += 1;
            }
        }
    }
    count
}

unsafe fn clear_all_waiters_locked(ptr: *mut SharedState) {
    unsafe {
        for i in 0..MAX_QUEUE {
            let entry = read_entry(addr_of!((*ptr).queue[i]));
            if entry.in_use != 0 {
                write_u32(addr_of_mut!((*ptr).queue[i].in_use), 0);
            }
        }
    }
}

fn validate_job_id(job_id: &str) -> Result<(), String> {
    if job_id.is_empty() || job_id.len() > JOB_ID_MAX || !job_id.is_ascii() {
        return Err(format!(
            "invalid control job id (must be 1..={JOB_ID_MAX} ASCII bytes)"
        ));
    }
    Ok(())
}

unsafe fn write_owner_job_locked(ptr: *mut SharedState, job_id: &str) -> Result<(), String> {
    validate_job_id(job_id)?;
    let bytes = job_id.as_bytes();
    let mut buffer = [0u8; JOB_ID_MAX];
    buffer[..bytes.len()].copy_from_slice(bytes);
    unsafe {
        write_job(addr_of_mut!((*ptr).owner_job), buffer);
        write_u32(addr_of_mut!((*ptr).owner_job_len), bytes.len() as u32);
    }
    Ok(())
}

unsafe fn read_owner_job_locked(ptr: *mut SharedState) -> String {
    unsafe {
        let len = (read_u32(addr_of!((*ptr).owner_job_len)) as usize).min(JOB_ID_MAX);
        let buffer = read_job(addr_of!((*ptr).owner_job));
        String::from_utf8_lossy(&buffer[..len]).into_owned()
    }
}

unsafe fn clear_owner_locked(ptr: *mut SharedState) {
    unsafe {
        (*ptr).owner_active.store(0, Ordering::Release);
        (*ptr).owner_live_ticket.store(0, Ordering::Release);
        (*ptr).owner_batch_epoch.store(0, Ordering::Release);
        write_u32(addr_of_mut!((*ptr).owner_pid), 0);
        write_u32(addr_of_mut!((*ptr).owner_job_len), 0);
        write_u64(addr_of_mut!((*ptr).owner_start), 0);
        write_u64(addr_of_mut!((*ptr).owner_ticket), 0);
        write_job(addr_of_mut!((*ptr).owner_job), [0u8; JOB_ID_MAX]);
    }
}

/// Grants ownership to `ticket` if it is the oldest waiter and no live owner is active.
/// Caller must hold the shared mutex and have reaped dead entries first.
unsafe fn grant_owner_locked(
    ptr: *mut SharedState,
    ticket: u64,
    pid: u32,
    start: u64,
    job_id: &str,
    batch_epoch: u64,
) -> Result<bool, String> {
    validate_job_id(job_id)?;
    unsafe {
        if (*ptr).owner_active.load(Ordering::Acquire) != 0 {
            return Ok(false);
        }
        if earliest_ticket_locked(ptr) != Some(ticket) {
            return Ok(false);
        }
        if !remove_ticket_locked(ptr, ticket) {
            return Err("control waiter entry disappeared from queue".to_string());
        }
        write_u32(addr_of_mut!((*ptr).owner_pid), pid);
        write_u64(addr_of_mut!((*ptr).owner_start), start);
        write_u64(addr_of_mut!((*ptr).owner_ticket), ticket);
        write_owner_job_locked(ptr, job_id)?;
        (*ptr).owner_live_ticket.store(ticket, Ordering::Release);
        (*ptr)
            .owner_batch_epoch
            .store(batch_epoch, Ordering::Release);
        (*ptr).owner_active.store(1, Ordering::Release);
    }
    Ok(true)
}

/// Removes dead owners and dead queue entries using the supplied liveness predicate.
/// Caller must hold the shared mutex.
unsafe fn reap_locked_with(ptr: *mut SharedState, is_alive: &dyn Fn(u32, u64) -> bool) {
    unsafe {
        if (*ptr).owner_active.load(Ordering::Acquire) != 0 {
            let pid = read_u32(addr_of!((*ptr).owner_pid));
            let start = read_u64(addr_of!((*ptr).owner_start));
            if !is_alive(pid, start) {
                clear_owner_locked(ptr);
            }
        }
        for i in 0..MAX_QUEUE {
            let entry = read_entry(addr_of!((*ptr).queue[i]));
            if entry.in_use != 0 && !is_alive(entry.pid, entry.start) {
                write_u32(addr_of_mut!((*ptr).queue[i].in_use), 0);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Lock-free pause / emergency state
// ---------------------------------------------------------------------------

unsafe fn is_paused_raw(ptr: *mut SharedState) -> bool {
    unsafe {
        (*ptr).pause_manual.load(Ordering::Acquire) != 0
            || (*ptr).takeover_pause.load(Ordering::Acquire) != 0
    }
}

unsafe fn is_emergency_raw(ptr: *mut SharedState) -> bool {
    unsafe { (*ptr).emergency.load(Ordering::Acquire) != 0 }
}

/// True while emergency stop is latched, or while the active owner belongs to a batch acquired
/// before an emergency stop (even after `rearm`, until that batch releases ownership).
unsafe fn cancelled_raw(ptr: *mut SharedState) -> bool {
    unsafe {
        if (*ptr).emergency.load(Ordering::Acquire) != 0 {
            return true;
        }
        if (*ptr).owner_active.load(Ordering::Acquire) != 0 {
            let current_epoch = (*ptr).emergency_epoch.load(Ordering::Acquire);
            let owner_epoch = (*ptr).owner_batch_epoch.load(Ordering::Acquire);
            if owner_epoch != current_epoch && (*ptr).owner_active.load(Ordering::Acquire) != 0 {
                return true;
            }
        }
    }
    false
}

unsafe fn request_manual_pause_raw(ptr: *mut SharedState) {
    unsafe {
        (*ptr).pause_manual.store(1, Ordering::Release);
        (*ptr).pause_epoch.fetch_add(1, Ordering::AcqRel);
    }
}

/// Latches a takeover pause only while a batch owns control. Returns true if the pause changed.
unsafe fn request_takeover_pause_raw(ptr: *mut SharedState) -> bool {
    unsafe {
        if (*ptr).owner_active.load(Ordering::Acquire) == 0 {
            return false;
        }
        if (*ptr).emergency.load(Ordering::Acquire) != 0 {
            return false;
        }
        if (*ptr)
            .takeover_pause
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        (*ptr).pause_epoch.fetch_add(1, Ordering::AcqRel);
        // Close the release-vs-hook race: do not leave an automatic pause latched after the owner
        // already finished. Manual pause is a separate flag and is never cleared here.
        if (*ptr).owner_active.load(Ordering::Acquire) == 0 {
            let _ =
                (*ptr)
                    .takeover_pause
                    .compare_exchange(1, 0, Ordering::AcqRel, Ordering::Acquire);
            return false;
        }
    }
    true
}

unsafe fn clear_pause_raw(ptr: *mut SharedState) {
    unsafe {
        (*ptr).pause_manual.store(0, Ordering::Release);
        (*ptr).takeover_pause.store(0, Ordering::Release);
    }
}

unsafe fn trigger_emergency_raw(ptr: *mut SharedState) {
    unsafe {
        (*ptr).emergency.store(1, Ordering::Release);
        (*ptr).emergency_epoch.fetch_add(1, Ordering::AcqRel);
    }
}

unsafe fn rearm_raw(ptr: *mut SharedState) {
    unsafe {
        (*ptr).emergency.store(0, Ordering::Release);
        clear_pause_raw(ptr);
    }
}

// ---------------------------------------------------------------------------
// Input event classification (pure helpers used by hooks and tests)
// ---------------------------------------------------------------------------

fn update_modifier_bits(mods: u32, vk: u32, down: bool) -> u32 {
    let vk = vk as u16;
    let bits = if vk == VK_LCONTROL.0 {
        MOD_CTRL_L
    } else if vk == VK_RCONTROL.0 {
        MOD_CTRL_R
    } else if vk == VK_CONTROL.0 {
        MOD_CTRL_L | MOD_CTRL_R
    } else if vk == VK_LMENU.0 {
        MOD_ALT_L
    } else if vk == VK_RMENU.0 {
        MOD_ALT_R
    } else if vk == VK_MENU.0 {
        MOD_ALT_L | MOD_ALT_R
    } else if vk == VK_PAUSE.0 {
        MOD_PAUSE
    } else {
        0
    };
    if bits == 0 {
        mods
    } else if down {
        mods | bits
    } else {
        mods & !bits
    }
}

fn is_emergency_hotkey(vk: u32, old_mods: u32, new_mods: u32, key_down: bool) -> bool {
    key_down
        && vk == VK_PAUSE.0 as u32
        && (old_mods & MOD_PAUSE) == 0
        && (new_mods & CTRL_BITS) != 0
        && (new_mods & ALT_BITS) != 0
}

fn is_injected_keyboard_event(flags: u32, extra_info: usize) -> bool {
    (flags & (LLKHF_INJECTED.0 | LLKHF_LOWER_IL_INJECTED.0)) != 0 || extra_info == JUMP_INPUT_TAG
}

fn is_injected_mouse_event(flags: u32, extra_info: usize) -> bool {
    (flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED)) != 0 || extra_info == JUMP_INPUT_TAG
}

fn is_mouse_button_message(msg: u32) -> bool {
    matches!(
        msg,
        WM_LBUTTONDOWN
            | WM_LBUTTONUP
            | WM_RBUTTONDOWN
            | WM_RBUTTONUP
            | WM_MBUTTONDOWN
            | WM_MBUTTONUP
            | WM_XBUTTONDOWN
            | WM_XBUTTONUP
    )
}

/// JUMP's decorative overlay and its native safety control panel are excluded from takeover
/// pauses so clicking Pause / Continue / Emergency / Reactivate does not re-trigger a physical
/// takeover on the same click.
fn is_jump_ui_class_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("JumpOverlayWindow") || name.eq_ignore_ascii_case("JumpControlWindow")
}

fn is_jump_ui_window(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    unsafe {
        let root = GetAncestor(hwnd, GA_ROOT);
        let target = if root.0.is_null() { hwnd } else { root };
        let mut buffer = [0u16; 64];
        let len = GetClassNameW(target, &mut buffer);
        if len <= 0 {
            return false;
        }
        let name = String::from_utf16_lossy(&buffer[..len as usize]);
        is_jump_ui_class_name(&name)
    }
}

fn overlay_blocks_click(point: POINT) -> bool {
    unsafe {
        let under = WindowFromPoint(point);
        if is_jump_ui_window(under) {
            return true;
        }
        is_jump_ui_window(GetForegroundWindow())
    }
}

fn foreground_window_id() -> isize {
    unsafe { GetForegroundWindow().0 as isize }
}

fn foreground_matches(expected: isize, current: isize) -> bool {
    expected == current
}

fn make_job_id(pid: u32, start: u64, ticket: u64) -> String {
    format!("job-{pid:08x}-{start:016x}-{ticket:016x}")
}

fn async_key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { ((GetAsyncKeyState(vk.0 as i32) as u16) & 0x8000) != 0 }
}

fn initial_modifier_bits() -> u32 {
    let mut mods = 0u32;
    if async_key_down(VK_LCONTROL) || async_key_down(VK_RCONTROL) {
        mods |= CTRL_BITS;
    }
    if async_key_down(VK_LMENU) || async_key_down(VK_RMENU) {
        mods |= ALT_BITS;
    }
    if async_key_down(VK_PAUSE) {
        mods |= MOD_PAUSE;
    }
    mods
}

// ---------------------------------------------------------------------------
// Low-level input hooks (one message-pump thread per process)
// ---------------------------------------------------------------------------

static HOOK_SHARED: AtomicPtr<SharedState> = AtomicPtr::new(raw_ptr::null_mut());
static HOOK_WAKE: AtomicIsize = AtomicIsize::new(0);
static HOOK_MODS: AtomicU32 = AtomicU32::new(0);
static HOOKS_ALIVE: AtomicBool = AtomicBool::new(false);

fn signal_wake_from_hook() {
    let raw = HOOK_WAKE.load(Ordering::Acquire);
    if raw == 0 {
        return;
    }
    let handle = HANDLE(raw as *mut c_void);
    unsafe {
        let _ = SetEvent(handle);
    }
}

fn trigger_emergency_from_hook() {
    let shared = HOOK_SHARED.load(Ordering::Acquire);
    if shared.is_null() {
        return;
    }
    unsafe {
        trigger_emergency_raw(shared);
    }
    signal_wake_from_hook();
}

fn request_takeover_from_hook() {
    let shared = HOOK_SHARED.load(Ordering::Acquire);
    if shared.is_null() {
        return;
    }
    if unsafe { request_takeover_pause_raw(shared) } {
        signal_wake_from_hook();
    }
}

unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        if !is_injected_keyboard_event(info.flags.0, info.dwExtraInfo) {
            let msg = wparam.0 as u32;
            let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
            if down || up {
                let vk = info.vkCode;
                let old_mods = HOOK_MODS.load(Ordering::Acquire);
                let new_mods = update_modifier_bits(old_mods, vk, down);
                HOOK_MODS.store(new_mods, Ordering::Release);
                if is_emergency_hotkey(vk, old_mods, new_mods, down) {
                    trigger_emergency_from_hook();
                    return LRESULT(1);
                }
                if down
                    && vk == VK_PAUSE.0 as u32
                    && (new_mods & CTRL_BITS) != 0
                    && (new_mods & ALT_BITS) != 0
                {
                    // Suppress auto-repeat of the held emergency chord.
                    return LRESULT(1);
                }
                if down && vk != VK_PAUSE.0 as u32 {
                    request_takeover_from_hook();
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        if !is_injected_mouse_event(info.flags, info.dwExtraInfo) {
            let msg = wparam.0 as u32;
            let excluded = is_mouse_button_message(msg) && overlay_blocks_click(info.pt);
            if !excluded {
                request_takeover_from_hook();
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn hook_thread_main(tx: mpsc::SyncSender<Result<(), String>>) {
    let keyboard =
        match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), None, 0) } {
            Ok(hook) => hook,
            Err(error) => {
                let _ = tx.send(Err(format!("keyboard hook install failed: {error}")));
                return;
            }
        };
    let mouse = match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), None, 0) } {
        Ok(hook) => hook,
        Err(error) => {
            let _ = unsafe { UnhookWindowsHookEx(keyboard) };
            let _ = tx.send(Err(format!("mouse hook install failed: {error}")));
            return;
        }
    };
    HOOKS_ALIVE.store(true, Ordering::Release);
    let _ = tx.send(Ok(()));

    let mut msg = MSG::default();
    loop {
        let result = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if result.0 <= 0 {
            break;
        }
        let _ = unsafe { TranslateMessage(&msg) };
        unsafe { DispatchMessageW(&msg) };
    }
    HOOKS_ALIVE.store(false, Ordering::Release);
    let _ = unsafe { UnhookWindowsHookEx(mouse) };
    let _ = unsafe { UnhookWindowsHookEx(keyboard) };
}

fn start_input_hooks(shared: *mut SharedState, wake: HANDLE) -> Result<(), String> {
    HOOK_SHARED.store(shared, Ordering::Release);
    HOOK_WAKE.store(wake.0 as isize, Ordering::Release);
    HOOK_MODS.store(initial_modifier_bits(), Ordering::Release);
    HOOKS_ALIVE.store(false, Ordering::Release);
    let (tx, rx) = mpsc::sync_channel::<Result<(), String>>(1);
    let spawned = thread::Builder::new()
        .name("jump-control-hooks".to_string())
        .spawn(move || hook_thread_main(tx));
    if let Err(error) = spawned {
        HOOK_SHARED.store(raw_ptr::null_mut(), Ordering::Release);
        HOOK_WAKE.store(0, Ordering::Release);
        return Err(format!("failed to start input hook thread: {error}"));
    }
    let result = match rx.recv_timeout(Duration::from_secs(3)) {
        Ok(result) => result,
        Err(_) => Err("timed out installing low-level input hooks".to_string()),
    };
    if result.is_err() {
        HOOK_SHARED.store(raw_ptr::null_mut(), Ordering::Release);
        HOOK_WAKE.store(0, Ordering::Release);
        HOOK_MODS.store(0, Ordering::Release);
    }
    result
}

// ---------------------------------------------------------------------------
// Process liveness
// ---------------------------------------------------------------------------

fn process_start_time(pid: u32) -> u64 {
    if pid == 0 {
        return 0;
    }
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return 0;
        };
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let ok = GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user).is_ok();
        let _ = CloseHandle(handle);
        if ok {
            ((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64
        } else {
            0
        }
    }
}

fn process_alive(self_pid: u32, self_start: u64, pid: u32, expected_start: u64) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == self_pid {
        return expected_start == 0 || self_start == 0 || expected_start == self_start;
    }
    unsafe {
        let access =
            PROCESS_ACCESS_RIGHTS(PROCESS_QUERY_LIMITED_INFORMATION.0 | SYNCHRONIZE_ACCESS);
        match OpenProcess(access, false, pid) {
            Ok(handle) => {
                let wait = WaitForSingleObject(handle, 0);
                let mut alive = wait != WAIT_OBJECT_0;
                if alive && expected_start != 0 {
                    let mut creation = FILETIME::default();
                    let mut exit = FILETIME::default();
                    let mut kernel = FILETIME::default();
                    let mut user = FILETIME::default();
                    if GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user)
                        .is_ok()
                    {
                        let actual = ((creation.dwHighDateTime as u64) << 32)
                            | creation.dwLowDateTime as u64;
                        if actual != 0 && actual != expected_start {
                            alive = false;
                        }
                    }
                }
                let _ = CloseHandle(handle);
                alive
            }
            Err(_) => {
                // ERROR_INVALID_PARAMETER means the PID does not exist. Access denied (e.g. an
                // elevated owner) means it may still be alive, so conservatively keep it.
                GetLastError().0 != ERROR_INVALID_PARAMETER.0
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Runtime (mapping + named kernel objects are process-lifetime singletons)
// ---------------------------------------------------------------------------

struct OwnedHandle(HANDLE);

unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct SharedPtr(*mut SharedState);

unsafe impl Send for SharedPtr {}
unsafe impl Sync for SharedPtr {}

impl SharedPtr {
    fn as_ptr(&self) -> *mut SharedState {
        self.0
    }
}

impl Drop for SharedPtr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.0 as *mut c_void,
                });
            }
        }
    }
}

struct Runtime {
    _mapping: OwnedHandle,
    _mutex: OwnedHandle,
    _wake: OwnedHandle,
    shared: SharedPtr,
    hook_error: Option<String>,
    self_pid: u32,
    self_start: u64,
}

struct SharedLock<'a> {
    rt: &'a Runtime,
}

impl Drop for SharedLock<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.rt._mutex.0);
        }
    }
}

impl Runtime {
    fn shared_ptr(&self) -> *mut SharedState {
        self.shared.as_ptr()
    }

    fn lock_timeout(&self, timeout_ms: u32) -> Result<SharedLock<'_>, String> {
        let result = unsafe { WaitForSingleObject(self._mutex.0, timeout_ms) };
        if result == WAIT_OBJECT_0 || result == WAIT_ABANDONED {
            Ok(SharedLock { rt: self })
        } else if result == WAIT_TIMEOUT {
            Err("timed out waiting for shared control state mutex".to_string())
        } else {
            Err(format!(
                "waiting for shared control state mutex failed: {}",
                windows::core::Error::from_thread()
            ))
        }
    }

    fn signal_wake(&self) {
        unsafe {
            let _ = SetEvent(self._wake.0);
        }
    }

    fn wait_wake(&self, timeout_ms: u32) {
        unsafe {
            let _ = WaitForSingleObject(self._wake.0, timeout_ms);
        }
    }

    fn hooks_ready(&self) -> Result<(), String> {
        if let Some(error) = &self.hook_error {
            return Err(format!("input safety hooks unavailable: {error}"));
        }
        if !HOOKS_ALIVE.load(Ordering::Acquire) {
            return Err("input safety hooks are not running".to_string());
        }
        Ok(())
    }

    unsafe fn reap_locked(&self, ptr: *mut SharedState) {
        unsafe {
            reap_locked_with(ptr, &|pid, start| {
                process_alive(self.self_pid, self.self_start, pid, start)
            });
        }
    }

    fn verify_owner(&self, ticket: u64) -> Result<(), String> {
        let ptr = self.shared_ptr();
        unsafe {
            let active = (*ptr).owner_active.load(Ordering::Acquire) != 0;
            let live_ticket = (*ptr).owner_live_ticket.load(Ordering::Acquire);
            if active && live_ticket == ticket {
                Ok(())
            } else {
                Err("batch is no longer the active desktop control owner".to_string())
            }
        }
    }

    fn release_owner(&self, ticket: u64) -> Result<(), String> {
        let _guard = self.lock_timeout(INFINITE_WAIT_MS)?;
        let ptr = self.shared_ptr();
        unsafe {
            if (*ptr).owner_active.load(Ordering::Acquire) != 0
                && read_u64(addr_of!((*ptr).owner_ticket)) == ticket
            {
                clear_owner_locked(ptr);
            }
        }
        self.signal_wake();
        Ok(())
    }
}

static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();

fn init_runtime() -> Result<Runtime, String> {
    let mapping = unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            None,
            PAGE_READWRITE,
            0,
            SHARED_BYTES as u32,
            w!("Local\\JUMP.Control.V1.Shared"),
        )
    }
    .map_err(|error| format!("CreateFileMappingW failed: {error}"))?;
    let mapping = OwnedHandle(mapping);
    let view = unsafe {
        MapViewOfFile(
            mapping.0,
            FILE_MAP_ALL_ACCESS,
            0,
            0,
            size_of::<SharedState>(),
        )
    };
    if view.Value.is_null() {
        return Err(format!(
            "MapViewOfFile failed: {}",
            (unsafe { GetLastError() }).0
        ));
    }
    let shared = SharedPtr(view.Value as *mut SharedState);
    let mutex = unsafe { CreateMutexW(None, false, w!("Local\\JUMP.Control.V1.Mutex")) }
        .map_err(|error| format!("CreateMutexW failed: {error}"))?;
    let wake = unsafe { CreateEventW(None, false, false, w!("Local\\JUMP.Control.V1.Wake")) }
        .map_err(|error| format!("CreateEventW failed: {error}"))?;
    let self_pid = unsafe { GetCurrentProcessId() };
    let self_start = process_start_time(self_pid);
    let mut rt = Runtime {
        _mapping: mapping,
        _mutex: OwnedHandle(mutex),
        _wake: OwnedHandle(wake),
        shared,
        hook_error: None,
        self_pid,
        self_start,
    };
    {
        let _guard = rt.lock_timeout(5000)?;
        unsafe { init_shared_if_needed(rt.shared_ptr()) };
    }
    let hook_result = start_input_hooks(rt.shared_ptr(), rt._wake.0);
    rt.hook_error = hook_result.err();
    Ok(rt)
}

fn runtime() -> Result<&'static Runtime, String> {
    RUNTIME
        .get_or_init(init_runtime)
        .as_ref()
        .map_err(|error| error.clone())
}

// ---------------------------------------------------------------------------
// Pause clock and batch
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct PauseClock {
    started: Option<Instant>,
    total: Duration,
}

impl PauseClock {
    fn start(&mut self, now: Instant) {
        if self.started.is_none() {
            self.started = Some(now);
        }
    }

    /// Stops a pause interval and returns true if a pause was active.
    fn stop(&mut self, now: Instant) -> bool {
        if let Some(start) = self.started.take() {
            self.total = self
                .total
                .saturating_add(now.saturating_duration_since(start));
            true
        } else {
            false
        }
    }

    fn elapsed(&self, now: Instant) -> Duration {
        let current = self
            .started
            .map(|start| now.saturating_duration_since(start))
            .unwrap_or_default();
        self.total.saturating_add(current)
    }
}

struct BatchInner {
    seen_pause_seq: u64,
    needs_revalidate: bool,
    clock: PauseClock,
}

/// Exclusive desktop-wide control ownership token.
///
/// Acquiring waits in a global FIFO queue (timing out after [`DEFAULT_QUEUE_TIMEOUT`] by default)
/// and captures the current foreground window as the baseline. Call [`Batch::checkpoint`] before
/// every JS host call. Dropping the batch releases ownership immediately; if the process crashes,
/// the next contender reaps the dead owner via native kernel objects and PID/start-time checks.
pub struct Batch {
    rt: &'static Runtime,
    ticket: u64,
    job_id: String,
    acquired_epoch: u64,
    expected_foreground: isize,
    inner: Mutex<BatchInner>,
}

impl std::fmt::Debug for Batch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Batch")
            .field("job_id", &self.job_id)
            .field("ticket", &self.ticket)
            .field(
                "expected_foreground",
                &format_args!("0x{:x}", self.expected_foreground),
            )
            .finish()
    }
}

struct WaiterGuard<'a> {
    rt: &'a Runtime,
    ticket: u64,
    armed: bool,
}

impl WaiterGuard<'_> {
    fn remove_and_disarm(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(_guard) = self.rt.lock_timeout(INFINITE_WAIT_MS) {
            unsafe {
                remove_ticket_locked(self.rt.shared_ptr(), self.ticket);
            }
        }
        self.armed = false;
        self.rt.signal_wake();
    }
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        self.remove_and_disarm();
    }
}

impl Batch {
    /// Acquires exclusive desktop control, waiting in FIFO order up to [`DEFAULT_QUEUE_TIMEOUT`].
    pub fn acquire() -> Result<Batch, String> {
        Self::acquire_timeout(DEFAULT_QUEUE_TIMEOUT)
    }

    /// Acquires exclusive desktop control with an explicit queue timeout.
    pub fn acquire_timeout(timeout: Duration) -> Result<Batch, String> {
        let rt = runtime()?;
        rt.hooks_ready()?;
        let ptr = rt.shared_ptr();
        let started = Instant::now();
        let started_epoch = unsafe { (*ptr).emergency_epoch.load(Ordering::Acquire) };
        if unsafe { is_emergency_raw(ptr) } {
            return Err(
                "control is suspended by emergency stop; call control::rearm() after verifying it is safe"
                    .to_string(),
            );
        }

        let ticket = {
            let _guard = rt.lock_timeout(5000)?;
            unsafe { rt.reap_locked(ptr) };
            if unsafe {
                is_emergency_raw(ptr)
                    || (*ptr).emergency_epoch.load(Ordering::Acquire) != started_epoch
            } {
                return Err("control acquire cancelled by emergency stop".to_string());
            }
            let mut next = unsafe { read_u64(addr_of!((*ptr).next_ticket)) };
            if next == 0 {
                next = 1;
            }
            let ticket = next;
            let following = next
                .checked_add(1)
                .ok_or_else(|| "control queue ticket space exhausted".to_string())?;
            unsafe {
                write_u64(addr_of_mut!((*ptr).next_ticket), following);
                enqueue_locked(ptr, ticket, rt.self_pid, rt.self_start)?;
            }
            ticket
        };
        let job_id = make_job_id(rt.self_pid, rt.self_start, ticket);
        let mut waiter = WaiterGuard {
            rt,
            ticket,
            armed: true,
        };

        loop {
            if let Err(error) = rt.hooks_ready() {
                waiter.remove_and_disarm();
                return Err(error);
            }
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                waiter.remove_and_disarm();
                return Err(format!(
                    "timed out after {timeout:?} waiting for desktop control queue"
                ));
            }
            if unsafe {
                is_emergency_raw(ptr)
                    || (*ptr).emergency_epoch.load(Ordering::Acquire) != started_epoch
            } {
                waiter.remove_and_disarm();
                return Err("control acquire cancelled by emergency stop".to_string());
            }

            let mut granted_foreground: Option<isize> = None;
            {
                let _guard = rt.lock_timeout(5000)?;
                unsafe { rt.reap_locked(ptr) };
                if unsafe {
                    is_emergency_raw(ptr)
                        || (*ptr).emergency_epoch.load(Ordering::Acquire) != started_epoch
                } {
                    unsafe {
                        remove_ticket_locked(ptr, ticket);
                    }
                    waiter.armed = false;
                    return Err("control acquire cancelled by emergency stop".to_string());
                }
                if unsafe { !has_ticket_locked(ptr, ticket) } {
                    waiter.armed = false;
                    return Err("control waiter entry disappeared from queue".to_string());
                }
                let owner_active = unsafe { (*ptr).owner_active.load(Ordering::Acquire) != 0 };
                if !owner_active && unsafe { earliest_ticket_locked(ptr) } == Some(ticket) {
                    let foreground = foreground_window_id();
                    let granted = unsafe {
                        grant_owner_locked(
                            ptr,
                            ticket,
                            rt.self_pid,
                            rt.self_start,
                            &job_id,
                            started_epoch,
                        )
                    }?;
                    if granted {
                        waiter.armed = false;
                        granted_foreground = Some(foreground);
                    }
                }
            }

            if let Some(expected_foreground) = granted_foreground {
                if unsafe {
                    is_emergency_raw(ptr)
                        || (*ptr).emergency_epoch.load(Ordering::Acquire) != started_epoch
                } {
                    let _ = rt.release_owner(ticket);
                    return Err("control acquire cancelled by emergency stop".to_string());
                }
                let seen_pause_seq = unsafe { (*ptr).pause_epoch.load(Ordering::Acquire) };
                return Ok(Batch {
                    rt,
                    ticket,
                    job_id,
                    acquired_epoch: started_epoch,
                    expected_foreground,
                    inner: Mutex::new(BatchInner {
                        seen_pause_seq,
                        needs_revalidate: false,
                        clock: PauseClock::default(),
                    }),
                });
            }

            let elapsed = started.elapsed();
            if elapsed >= timeout {
                waiter.remove_and_disarm();
                return Err(format!(
                    "timed out after {timeout:?} waiting for desktop control queue"
                ));
            }
            let remaining = timeout.saturating_sub(elapsed);
            let wait = remaining.min(Duration::from_millis(QUEUE_POLL_MS as u64));
            let wait_ms = wait.as_millis().clamp(1, QUEUE_POLL_MS as u128) as u32;
            rt.wait_wake(wait_ms);
        }
    }

    fn lock_inner(&self) -> MutexGuard<'_, BatchInner> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn finish_pause(&self) {
        let mut inner = self.lock_inner();
        inner.clock.stop(Instant::now());
    }

    /// Gates a host call. Blocks (keeping the calling thread alive) while paused, accumulates the
    /// paused time, revalidates the foreground window against the acquisition baseline when
    /// continuing after any pause, and fails permanently if an emergency stop cancelled this batch
    /// or ownership was lost.
    pub fn checkpoint(&self) -> Result<(), String> {
        self.rt.hooks_ready()?;
        self.rt.verify_owner(self.ticket)?;
        let ptr = self.rt.shared_ptr();
        let cancelled_reason = || -> Option<&'static str> {
            unsafe {
                if (*ptr).emergency.load(Ordering::Acquire) != 0 {
                    Some(
                        "control was cancelled by emergency stop; automation is suspended until manual rearm",
                    )
                } else if (*ptr).emergency_epoch.load(Ordering::Acquire) != self.acquired_epoch {
                    Some("control batch was cancelled by an emergency stop")
                } else {
                    None
                }
            }
        };

        loop {
            if let Err(error) = self.rt.hooks_ready() {
                self.finish_pause();
                return Err(error);
            }
            if let Some(reason) = cancelled_reason() {
                self.finish_pause();
                return Err(reason.to_string());
            }
            if unsafe { is_paused_raw(ptr) } {
                {
                    let mut inner = self.lock_inner();
                    inner.clock.start(Instant::now());
                    inner.needs_revalidate = true;
                }
                self.rt.wait_wake(QUEUE_POLL_MS);
                continue;
            }

            // Not paused: close the current pause interval (if any) and decide whether the
            // foreground baseline must be revalidated before continuing.
            let seq_now = unsafe { (*ptr).pause_epoch.load(Ordering::Acquire) };
            let need_revalidate = {
                let mut inner = self.lock_inner();
                if inner.clock.stop(Instant::now()) {
                    inner.needs_revalidate = true;
                }
                if inner.seen_pause_seq != seq_now {
                    inner.needs_revalidate = true;
                }
                inner.needs_revalidate
            };
            if need_revalidate {
                let current = foreground_window_id();
                if !foreground_matches(self.expected_foreground, current) {
                    self.finish_pause();
                    return Err(format!(
                        "foreground window changed while paused (expected 0x{:x}, found 0x{:x}); refusing to continue",
                        self.expected_foreground, current
                    ));
                }
                let mut inner = self.lock_inner();
                inner.seen_pause_seq = seq_now;
                inner.needs_revalidate = false;
            }

            // Close races where a new pause/cancel arrived during foreground validation.
            if let Some(reason) = cancelled_reason() {
                self.finish_pause();
                return Err(reason.to_string());
            }
            let seen_seq = self.lock_inner().seen_pause_seq;
            if unsafe {
                is_paused_raw(ptr) || (*ptr).pause_epoch.load(Ordering::Acquire) != seen_seq
            } {
                continue;
            }
            self.rt.verify_owner(self.ticket)?;
            if let Some(reason) = cancelled_reason() {
                self.finish_pause();
                return Err(reason.to_string());
            }
            return Ok(());
        }
    }

    /// Total time this batch has spent blocked in pause so far (including an ongoing pause).
    pub fn paused_duration(&self) -> Duration {
        self.lock_inner().clock.elapsed(Instant::now())
    }

    /// Unique job identifier for this batch (`job-<pid>-<process-start>-<ticket>`).
    pub fn job_id(&self) -> &str {
        &self.job_id
    }

    /// FIFO ticket assigned to this batch.
    pub fn ticket(&self) -> u64 {
        self.ticket
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        let _ = self.rt.release_owner(self.ticket);
    }
}

// ---------------------------------------------------------------------------
// Public control API
// ---------------------------------------------------------------------------

/// True while emergency stop is active, or while the active owner is a batch cancelled by an
/// emergency stop that has not released yet. Safe to call from tight native polling loops.
pub fn cancelled() -> bool {
    match RUNTIME.get() {
        Some(Ok(rt)) => unsafe { cancelled_raw(rt.shared_ptr()) },
        _ => false,
    }
}

/// Human-readable shared control status. Compatible with the overlay's conservative classifier:
/// only the active state contains the words `paused` / `emergency`, and running/idle contains
/// `running` / `idle`.
pub fn status() -> String {
    let rt = match runtime() {
        Ok(rt) => rt,
        Err(error) => {
            let clean = sanitize_one_line(&error);
            return format!("state=unavailable reason={clean}");
        }
    };
    let hooks = if rt.hooks_ready().is_ok() {
        "ready"
    } else {
        "unavailable"
    };
    let snapshot = {
        let ptr = rt.shared_ptr();
        match rt.lock_timeout(1000) {
            Ok(_guard) => unsafe {
                rt.reap_locked(ptr);
                let emergency = is_emergency_raw(ptr);
                let paused = is_paused_raw(ptr);
                let owner_active = (*ptr).owner_active.load(Ordering::Acquire) != 0;
                let owner_pid = read_u32(addr_of!((*ptr).owner_pid));
                let owner_job = if owner_active {
                    read_owner_job_locked(ptr)
                } else {
                    String::new()
                };
                Some((
                    emergency,
                    paused,
                    owner_active,
                    owner_pid,
                    owner_job,
                    queue_len_locked(ptr),
                ))
            },
            Err(_) => None,
        }
    };
    let (emergency, paused, owner_active, owner_pid, owner_job, queue_len) = match snapshot {
        Some(values) => values,
        None => unsafe {
            let ptr = rt.shared_ptr();
            (
                is_emergency_raw(ptr),
                is_paused_raw(ptr),
                (*ptr).owner_active.load(Ordering::Acquire) != 0,
                0,
                String::new(),
                0,
            )
        },
    };
    let owner = if owner_active && !owner_job.is_empty() {
        sanitize_one_line(&owner_job)
    } else {
        "none".to_string()
    };
    if emergency {
        format!(
            "state=emergency suspended-until-manual-rearm owner={owner} owner_pid={owner_pid} queue={queue_len} hooks={hooks}"
        )
    } else if paused {
        format!("state=paused owner={owner} owner_pid={owner_pid} queue={queue_len} hooks={hooks}")
    } else if owner_active {
        format!("state=running owner={owner} owner_pid={owner_pid} queue={queue_len} hooks={hooks}")
    } else {
        format!("state=idle owner=none owner_pid=0 queue={queue_len} hooks={hooks}")
    }
}

fn sanitize_one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Latches a global manual pause. Batches block at their next [`Batch::checkpoint`] until
/// [`resume`] is called; queued waiters keep their FIFO positions.
pub fn pause() {
    if let Ok(rt) = runtime() {
        unsafe {
            request_manual_pause_raw(rt.shared_ptr());
        }
        rt.signal_wake();
    }
}

/// Clears manual/takeover pause. Batches continue only after foreground revalidation passes.
pub fn resume() {
    if let Ok(rt) = runtime() {
        unsafe {
            clear_pause_raw(rt.shared_ptr());
        }
        rt.signal_wake();
    }
}

/// Emergency stop: latches suspension, cancels queued waiters, and permanently cancels the active
/// batch at its next checkpoint. New acquisitions fail until [`rearm`] is called explicitly.
pub fn emergency() {
    if let Ok(rt) = runtime() {
        let ptr = rt.shared_ptr();
        unsafe {
            trigger_emergency_raw(ptr);
        }
        if let Ok(_guard) = rt.lock_timeout(500) {
            unsafe {
                clear_all_waiters_locked(ptr);
            }
        }
        rt.signal_wake();
    }
}

/// Manual rearm after an emergency stop. Clears the emergency latch and pause flags, but never
/// revives a cancelled batch and never preempts a live owner that has not released yet.
pub fn rearm() {
    if let Ok(rt) = runtime() {
        let ptr = rt.shared_ptr();
        if let Ok(_guard) = rt.lock_timeout(500) {
            unsafe {
                let was_emergency = is_emergency_raw(ptr);
                rearm_raw(ptr);
                if was_emergency {
                    // Waiters queued before or during the emergency carry a cancelled epoch and
                    // are already required to fail. Removing their entries while the mutex is
                    // held keeps a suspended waiter from delaying new post-rearm tickets. New
                    // waiters cannot enqueue until this critical section is released.
                    clear_all_waiters_locked(ptr);
                }
            }
        } else {
            unsafe {
                rearm_raw(ptr);
            }
        }
        rt.signal_wake();
    }
}

// ---------------------------------------------------------------------------
// Safe unit tests (pure state helpers; no hooks, Win32 calls, or desktop operations)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::MaybeUninit;
    use windows::Win32::UI::WindowsAndMessaging::{WM_MOUSEMOVE, WM_MOUSEWHEEL};

    struct TestShared {
        storage: Box<MaybeUninit<SharedState>>,
    }

    impl TestShared {
        fn new() -> Self {
            let mut storage = Box::new(MaybeUninit::<SharedState>::zeroed());
            unsafe {
                init_shared_if_needed(storage.as_mut_ptr());
            }
            Self { storage }
        }

        fn ptr(&mut self) -> *mut SharedState {
            self.storage.as_mut_ptr()
        }
    }

    #[test]
    fn layout_fits_a_page_and_is_eight_byte_aligned() {
        assert!(SHARED_BYTES <= 4096);
        assert_eq!(std::mem::align_of::<SharedState>(), 8);
        assert_eq!(std::mem::size_of::<SharedState>() % 8, 0);
    }

    #[test]
    fn init_initializes_once_and_preserves_existing_state() {
        let mut shared = TestShared::new();
        let ptr = shared.ptr();
        unsafe {
            assert_eq!(read_u32(addr_of!((*ptr).magic)), SHARED_MAGIC);
            assert_eq!(read_u32(addr_of!((*ptr).version)), SHARED_LAYOUT_VERSION);
            assert_eq!(read_u32(addr_of!((*ptr).size)), SHARED_BYTES as u32);
            assert_eq!(read_u64(addr_of!((*ptr).next_ticket)), 1);
            write_u64(addr_of_mut!((*ptr).next_ticket), 42);
            init_shared_if_needed(ptr);
            assert_eq!(read_u64(addr_of!((*ptr).next_ticket)), 42);
        }
    }

    #[test]
    fn queue_is_fifo_and_grant_is_unique() {
        let mut shared = TestShared::new();
        let ptr = shared.ptr();
        unsafe {
            assert!(enqueue_locked(ptr, 1, 100, 11).is_ok());
            assert!(enqueue_locked(ptr, 2, 200, 22).is_ok());
            assert!(enqueue_locked(ptr, 3, 300, 33).is_ok());
            assert_eq!(earliest_ticket_locked(ptr), Some(1));

            // A later ticket cannot jump the queue.
            assert_eq!(grant_owner_locked(ptr, 2, 200, 22, "job-b", 0), Ok(false));
            assert_eq!(grant_owner_locked(ptr, 1, 100, 11, "job-a", 0), Ok(true));
            assert_eq!((*ptr).owner_active.load(Ordering::Acquire), 1);
            assert_eq!(read_owner_job_locked(ptr), "job-a");
            assert_eq!(earliest_ticket_locked(ptr), Some(2));

            // While an owner is active nobody else can be granted.
            assert_eq!(grant_owner_locked(ptr, 2, 200, 22, "job-b", 0), Ok(false));
            clear_owner_locked(ptr);
            assert_eq!((*ptr).owner_active.load(Ordering::Acquire), 0);
            assert_eq!(grant_owner_locked(ptr, 2, 200, 22, "job-b", 0), Ok(true));
            assert_eq!(read_owner_job_locked(ptr), "job-b");
            assert_eq!(read_u64(addr_of!((*ptr).owner_ticket)), 2);
            assert_eq!(earliest_ticket_locked(ptr), Some(3));
        }
    }

    #[test]
    fn grant_rejects_long_job_id_without_removing_waiter() {
        let mut shared = TestShared::new();
        let ptr = shared.ptr();
        let too_long = "x".repeat(JOB_ID_MAX + 1);
        unsafe {
            assert!(enqueue_locked(ptr, 7, 100, 11).is_ok());
            assert!(grant_owner_locked(ptr, 7, 100, 11, &too_long, 0).is_err());
            assert!(has_ticket_locked(ptr, 7));
            assert_eq!((*ptr).owner_active.load(Ordering::Acquire), 0);
        }
    }

    #[test]
    fn queue_is_bounded_and_cancellation_removes_only_own_ticket() {
        let mut shared = TestShared::new();
        let ptr = shared.ptr();
        unsafe {
            for i in 0..MAX_QUEUE {
                assert!(enqueue_locked(ptr, i as u64 + 1, 1000 + i as u32, i as u64).is_ok());
            }
            assert_eq!(queue_len_locked(ptr), MAX_QUEUE);
            let overflow = enqueue_locked(ptr, 999, 999, 999);
            assert!(overflow.is_err());
            assert!(overflow.unwrap_err().contains("full"));

            assert!(remove_ticket_locked(ptr, 5));
            assert!(!has_ticket_locked(ptr, 5));
            assert!(has_ticket_locked(ptr, 4));
            assert!(has_ticket_locked(ptr, 6));
            assert!(enqueue_locked(ptr, 1000, 1, 1).is_ok());
            assert_eq!(queue_len_locked(ptr), MAX_QUEUE);
        }
    }

    #[test]
    fn reap_clears_dead_owner_and_dead_waiters_but_keeps_live_entries() {
        let mut shared = TestShared::new();
        let ptr = shared.ptr();
        unsafe {
            assert!(enqueue_locked(ptr, 1, 100, 1).is_ok());
            assert!(enqueue_locked(ptr, 2, 200, 2).is_ok());
            assert_eq!(grant_owner_locked(ptr, 1, 100, 1, "job-1", 0), Ok(true));

            // Owner alive, waiter alive: nothing is reaped.
            reap_locked_with(ptr, &|pid, _| pid == 100 || pid == 200);
            assert_eq!((*ptr).owner_active.load(Ordering::Acquire), 1);
            assert_eq!(earliest_ticket_locked(ptr), Some(2));

            // Owner died, waiter alive: owner is cleared, waiter remains.
            reap_locked_with(ptr, &|pid, _| pid == 200);
            assert_eq!((*ptr).owner_active.load(Ordering::Acquire), 0);
            assert_eq!(read_u64(addr_of!((*ptr).owner_ticket)), 0);
            assert_eq!(earliest_ticket_locked(ptr), Some(2));

            // Waiter also died: queue is empty.
            reap_locked_with(ptr, &|_, _| false);
            assert_eq!(earliest_ticket_locked(ptr), None);
            assert_eq!(queue_len_locked(ptr), 0);
        }
    }

    #[test]
    fn emergency_latch_epoch_and_manual_rearm() {
        let mut shared = TestShared::new();
        let ptr = shared.ptr();
        unsafe {
            assert!(!is_emergency_raw(ptr));
            assert!(!cancelled_raw(ptr));

            trigger_emergency_raw(ptr);
            assert!(is_emergency_raw(ptr));
            assert!(cancelled_raw(ptr));
            assert_eq!((*ptr).emergency_epoch.load(Ordering::Acquire), 1);

            trigger_emergency_raw(ptr);
            assert_eq!((*ptr).emergency_epoch.load(Ordering::Acquire), 2);

            rearm_raw(ptr);
            assert!(!is_emergency_raw(ptr));
            assert!(!cancelled_raw(ptr));
            // Rearm never rewinds the epoch, so old batches stay cancelled.
            assert_eq!((*ptr).emergency_epoch.load(Ordering::Acquire), 2);
        }
    }

    #[test]
    fn cancelled_tracks_owner_batch_epoch_until_owner_releases() {
        let mut shared = TestShared::new();
        let ptr = shared.ptr();
        unsafe {
            (*ptr).owner_active.store(1, Ordering::Release);
            (*ptr).owner_batch_epoch.store(0, Ordering::Release);
            trigger_emergency_raw(ptr);
            rearm_raw(ptr);
            assert!(!is_emergency_raw(ptr));
            assert!(cancelled_raw(ptr));

            (*ptr).owner_active.store(0, Ordering::Release);
            assert!(!cancelled_raw(ptr));

            // A new batch acquired after rearm uses the current epoch and is not cancelled.
            (*ptr).owner_batch_epoch.store(1, Ordering::Release);
            (*ptr).owner_active.store(1, Ordering::Release);
            assert!(!cancelled_raw(ptr));
        }
    }

    #[test]
    fn pause_flags_takeover_requires_active_owner_and_resume_clears() {
        let mut shared = TestShared::new();
        let ptr = shared.ptr();
        unsafe {
            // Idle control: physical takeover does not latch a pause.
            assert!(!request_takeover_pause_raw(ptr));
            assert!(!is_paused_raw(ptr));
            assert_eq!((*ptr).pause_epoch.load(Ordering::Acquire), 0);

            request_manual_pause_raw(ptr);
            assert!(is_paused_raw(ptr));
            assert_eq!((*ptr).pause_epoch.load(Ordering::Acquire), 1);

            (*ptr).owner_active.store(1, Ordering::Release);
            assert!(request_takeover_pause_raw(ptr));
            assert_eq!((*ptr).pause_epoch.load(Ordering::Acquire), 2);
            // A second hook event while already takeover-paused does not bump the epoch again.
            assert!(!request_takeover_pause_raw(ptr));
            assert_eq!((*ptr).pause_epoch.load(Ordering::Acquire), 2);

            clear_pause_raw(ptr);
            assert!(!is_paused_raw(ptr));
            // Emergency latched skips new takeover pauses.
            trigger_emergency_raw(ptr);
            assert!(!request_takeover_pause_raw(ptr));
            assert!(!is_paused_raw(ptr));

            rearm_raw(ptr);
            assert!(!is_emergency_raw(ptr));
            assert!(!is_paused_raw(ptr));
            (*ptr).owner_active.store(0, Ordering::Release);
        }
    }

    #[test]
    fn takeover_pause_race_does_not_stick_after_owner_active_clears() {
        let mut shared = TestShared::new();
        let ptr = shared.ptr();
        unsafe {
            // Simulate an owner that is already inactive when the hook runs.
            assert!(!request_takeover_pause_raw(ptr));
            assert_eq!((*ptr).takeover_pause.load(Ordering::Acquire), 0);

            // Manual pause survives a rejected takeover.
            request_manual_pause_raw(ptr);
            assert!(!request_takeover_pause_raw(ptr));
            assert!(is_paused_raw(ptr));
            clear_pause_raw(ptr);
            assert!(!is_paused_raw(ptr));
        }
    }

    #[test]
    fn modifier_tracking_and_emergency_hotkey() {
        let lctrl = VK_LCONTROL.0 as u32;
        let rctrl = VK_RCONTROL.0 as u32;
        let lalt = VK_LMENU.0 as u32;
        let ralt = VK_RMENU.0 as u32;
        let generic_ctrl = VK_CONTROL.0 as u32;
        let pause = VK_PAUSE.0 as u32;

        let ctrl = update_modifier_bits(0, lctrl, true);
        assert_eq!(ctrl & CTRL_BITS, MOD_CTRL_L);
        let ctrl_alt = update_modifier_bits(ctrl, lalt, true);
        assert_eq!(ctrl_alt & ALT_BITS, MOD_ALT_L);

        assert!(is_emergency_hotkey(
            pause,
            ctrl_alt,
            ctrl_alt | MOD_PAUSE,
            true
        ));
        // Repeat keydown of Pause while already held does not retrigger.
        assert!(!is_emergency_hotkey(
            pause,
            ctrl_alt | MOD_PAUSE,
            ctrl_alt | MOD_PAUSE,
            true
        ));
        // Key-up is never a trigger.
        assert!(!is_emergency_hotkey(
            pause,
            ctrl_alt | MOD_PAUSE,
            ctrl_alt,
            false
        ));
        // Missing Alt or Ctrl is not the emergency chord.
        assert!(!is_emergency_hotkey(pause, ctrl, ctrl | MOD_PAUSE, true));
        assert!(!is_emergency_hotkey(
            pause,
            update_modifier_bits(0, ralt, true),
            update_modifier_bits(0, ralt, true) | MOD_PAUSE,
            true
        ));

        let both_ctrl = update_modifier_bits(0, generic_ctrl, true);
        assert_eq!(both_ctrl & CTRL_BITS, CTRL_BITS);
        assert_eq!(
            update_modifier_bits(both_ctrl, lctrl, false) & CTRL_BITS,
            MOD_CTRL_R
        );
        assert_eq!(
            update_modifier_bits(both_ctrl, generic_ctrl, false) & CTRL_BITS,
            0
        );
        let ctrl_ralt = update_modifier_bits(update_modifier_bits(0, rctrl, true), ralt, true);
        assert_eq!(ctrl_ralt & CTRL_BITS, MOD_CTRL_R);
        assert_eq!(ctrl_ralt & ALT_BITS, MOD_ALT_R);
        // Releasing the opposite side modifier does not clear a held one.
        assert_eq!(
            update_modifier_bits(ctrl_ralt, lctrl, false) & CTRL_BITS,
            MOD_CTRL_R
        );
        assert_eq!(
            update_modifier_bits(ctrl_ralt, lalt, false) & ALT_BITS,
            MOD_ALT_R
        );
        assert_eq!(update_modifier_bits(ctrl_ralt, rctrl, false) & CTRL_BITS, 0);
        assert_eq!(update_modifier_bits(ctrl_ralt, ralt, false) & ALT_BITS, 0);
        let ctrl_lalt = update_modifier_bits(ctrl, lalt, true);
        assert_eq!(
            update_modifier_bits(ctrl_lalt, lalt, true) & ALT_BITS,
            MOD_ALT_L
        );
        assert_eq!(
            update_modifier_bits(ctrl_lalt, pause, true) & MOD_PAUSE,
            MOD_PAUSE
        );
        assert_eq!(update_modifier_bits(MOD_PAUSE, pause, false) & MOD_PAUSE, 0);
    }

    #[test]
    fn injected_events_and_input_tag_are_ignored() {
        assert!(!is_injected_keyboard_event(0, 0));
        assert!(is_injected_keyboard_event(LLKHF_INJECTED.0, 0));
        assert!(is_injected_keyboard_event(LLKHF_LOWER_IL_INJECTED.0, 0));
        assert!(is_injected_keyboard_event(0, JUMP_INPUT_TAG));
        assert!(!is_injected_keyboard_event(0, 1234));

        assert!(!is_injected_mouse_event(0, 0));
        assert!(is_injected_mouse_event(LLMHF_INJECTED, 0));
        assert!(is_injected_mouse_event(LLMHF_LOWER_IL_INJECTED, 0));
        assert!(is_injected_mouse_event(0, JUMP_INPUT_TAG));
        assert!(!is_injected_mouse_event(0, 1234));
    }

    #[test]
    fn jump_overlay_and_control_panel_clicks_are_excluded() {
        assert!(is_jump_ui_class_name("JumpOverlayWindow"));
        assert!(is_jump_ui_class_name("JumpControlWindow"));
        assert!(is_jump_ui_class_name("jumpcontrolwindow"));
        assert!(!is_jump_ui_class_name("Notepad"));
        assert!(!is_jump_ui_class_name(""));

        assert!(is_mouse_button_message(WM_LBUTTONDOWN));
        assert!(is_mouse_button_message(WM_LBUTTONUP));
        assert!(is_mouse_button_message(WM_RBUTTONDOWN));
        assert!(is_mouse_button_message(WM_MBUTTONDOWN));
        assert!(is_mouse_button_message(WM_XBUTTONDOWN));
        assert!(is_mouse_button_message(WM_XBUTTONUP));
        assert!(!is_mouse_button_message(WM_MOUSEMOVE));
        assert!(!is_mouse_button_message(WM_MOUSEWHEEL));
    }

    #[test]
    fn foreground_revalidation_requires_exact_window_match() {
        assert!(foreground_matches(0, 0));
        assert!(foreground_matches(0x1234, 0x1234));
        assert!(!foreground_matches(0x1234, 0x5678));
        assert!(!foreground_matches(0, 0x1234));
        assert!(!foreground_matches(0x1234, 0));
    }

    #[test]
    fn pause_clock_accumulates_only_while_paused() {
        let mut clock = PauseClock::default();
        let t0 = Instant::now();
        assert_eq!(clock.elapsed(t0), Duration::ZERO);
        assert!(!clock.stop(t0));

        clock.start(t0);
        clock.start(t0); // idempotent while already paused
        let t1 = t0 + Duration::from_millis(100);
        let running = clock.elapsed(t1);
        assert!(running >= Duration::from_millis(100));
        assert!(running < Duration::from_millis(200));

        let t2 = t0 + Duration::from_millis(250);
        assert!(clock.stop(t2));
        assert!(!clock.stop(t2));
        let stopped = clock.elapsed(t0 + Duration::from_millis(900));
        assert!(stopped >= Duration::from_millis(250));
        assert!(stopped < Duration::from_millis(350));

        let t3 = t0 + Duration::from_millis(1000);
        clock.start(t3);
        let t4 = t0 + Duration::from_millis(1100);
        assert!(clock.stop(t4));
        let total = clock.elapsed(t4);
        assert!(total >= Duration::from_millis(350));
        assert!(total < Duration::from_millis(450));
    }

    #[test]
    fn job_ids_are_unique_and_fit_in_shared_state() {
        let a = make_job_id(10, 1000, 1);
        let b = make_job_id(10, 1000, 2);
        let c = make_job_id(11, 1000, 1);
        let d = make_job_id(10, 1001, 1);
        assert!(a.starts_with("job-"));
        assert!(a.len() <= JOB_ID_MAX);
        assert!(a.is_ascii());
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
        assert_ne!(b, c);
        assert_ne!(b, d);
        assert_ne!(c, d);
        assert!(validate_job_id(&a).is_ok());
        assert!(validate_job_id("").is_err());
        assert!(validate_job_id(&"x".repeat(JOB_ID_MAX + 1)).is_err());
    }
}
