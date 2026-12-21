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
