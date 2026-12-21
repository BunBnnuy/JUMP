use std::sync::OnceLock;

use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};

/// Resultado de intentar activar Per-Monitor V2 DPI awareness en este proceso.
#[derive(Debug, Clone, Copy)]
pub struct DpiInit {
    pub aware_v2: bool,
    pub error: Option<i32>,
}

static DPI_INIT: OnceLock<DpiInit> = OnceLock::new();

/// Activa Per-Monitor V2 DPI awareness una sola vez por proceso.
/// Si ya estaba fijado (p. ej. por manifest), devuelve el error sin fallar.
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
