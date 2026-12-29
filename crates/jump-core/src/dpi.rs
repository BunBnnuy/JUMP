use std::sync::OnceLock;

use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};

/// Result of attempting to enable Per-Monitor V2 DPI awareness in this process.
#[derive(Debug, Clone, Copy)]
pub struct DpiInit {
    pub aware_v2: bool,
    pub error: Option<i32>,
}

static DPI_INIT: OnceLock<DpiInit> = OnceLock::new();

/// Enables Per-Monitor V2 DPI awareness once per process.
/// If it was already set (e.g. by manifest), returns the error without failing.
pub fn ensure_dpi_awareness() -> DpiInit {
    *DPI_INIT.get_or_init(|| unsafe {
        match SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) {
            Ok(()) => DpiInit {
                aware_v2: true,
                error: None,
            },
            Err(e) => DpiInit {
                aware_v2: false,
                error: Some(e.code().0),
            },
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::HiDpi::{AreDpiAwarenessContextsEqual, GetThreadDpiAwarenessContext};

    #[test]
    fn awareness_is_idempotent_and_applies_to_new_threads() {
        let first = ensure_dpi_awareness();
        let second = ensure_dpi_awareness();
        assert_eq!(first.aware_v2, second.aware_v2);
        assert_eq!(first.error, second.error);
        if first.aware_v2 {
            // The hook and overlay threads are spawned after initialization and inherit it.
            let matches = std::thread::spawn(|| unsafe {
                AreDpiAwarenessContextsEqual(
                    GetThreadDpiAwarenessContext(),
                    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                )
                .as_bool()
            })
            .join()
            .expect("query thread awareness");
            assert!(matches);
        }
    }
}
