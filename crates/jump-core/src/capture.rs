use std::ffi::c_void;
use std::mem::size_of;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{HMODULE, POINT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1,
    IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleBitmap,
    CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, GetObjectW, HDC,
    HGDIOBJ, HBITMAP, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetCursorPos, GetIconInfo,
    ICONINFO,
};
use windows::core::Interface;

use crate::error::{JumError, Result, Win32Ext};
use crate::types::Rect;

/// Fotograma crudo en formato BGRA (top-down, 4 bytes por píxel).
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Captura una región física de pantalla usando GDI BitBlt (con composición opcional del cursor).
pub fn capture_gdi(region: Rect, include_cursor: bool) -> Result<RawFrame> {
    if region.width <= 0 || region.height <= 0 {
        return Err(JumError::invalid(format!(
            "invalid capture region {}x{}",
            region.width, region.height
        )));
    }
    let w = region.width;
    let h = region.height;
    let stride = (w as usize) * 4;
    let mut buf = vec![0u8; stride * (h as usize)];

    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.0.is_null() {
            return Err(JumError::msg(
                "GetDC(NULL) failed: no interactive desktop available",
            ));
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.0.is_null() {
            ReleaseDC(None, screen_dc);
            return Err(JumError::msg("CreateCompatibleDC failed"));
        }
        let bmp = CreateCompatibleBitmap(screen_dc, w, h);
        if bmp.0.is_null() {
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            return Err(JumError::msg("CreateCompatibleBitmap failed"));
        }

        let old = SelectObject(mem_dc, HGDIOBJ(bmp.0));
        let blt = BitBlt(
            mem_dc,
            0,
            0,
            w,
            h,
            Some(screen_dc),
            region.x,
            region.y,
            SRCCOPY | CAPTUREBLT,
        );

        let mut blt_ok = true;
        let mut blt_err: Option<windows::core::Error> = None;
        if let Err(e) = blt {
            blt_ok = false;
            blt_err = Some(e);
        }

        if blt_ok && include_cursor {
            draw_cursor(mem_dc, region);
        }

        // El bitmap no puede seguir seleccionado en el DC para GetDIBits.
        SelectObject(mem_dc, old);

        let mut lines = 0i32;
        if blt_ok {
            let mut bi = BITMAPINFO::default();
            bi.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            };
            lines = GetDIBits(
                mem_dc,
                bmp,
                0,
                h as u32,
                Some(buf.as_mut_ptr() as *mut c_void),
                &mut bi,
                DIB_RGB_COLORS,
            );
        }

        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);

        if !blt_ok {
            return Err(match blt_err {
                Some(e) => JumError::Win32 {
                    context: "BitBlt(screen)".into(),
                    source: e,
                },
                None => JumError::msg("BitBlt(screen) failed"),
            });
        }
        if lines != h {
            return Err(JumError::msg(format!(
                "GetDIBits returned {lines} scanlines (expected {h}); desktop may be locked or inaccessible"
            )));
        }
    }

    Ok(RawFrame {
        width: w as u32,
        height: h as u32,
        bgra: buf,
    })
}

/// Dibuja el cursor actual sobre el DC de memoria, si está visible y dentro de la región.
unsafe fn draw_cursor(mem_dc: HDC, region: Rect) {
    unsafe {
        let mut ci = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if GetCursorInfo(&mut ci).is_err() {
            return;
        }
        if (ci.flags.0 & CURSOR_SHOWING.0) == 0 || ci.hCursor.0.is_null() {
            return;
        }
        let mut ii = ICONINFO::default();
        if GetIconInfo(ci.hCursor.into(), &mut ii).is_err() {
            return;
        }
        let px = ci.ptScreenPos.x;
        let py = ci.ptScreenPos.y;
        if px >= region.x && px < region.right() && py >= region.y && py < region.bottom() {
            let dx = px - region.x - ii.xHotspot as i32;
            let dy = py - region.y - ii.yHotspot as i32;
            let _ = DrawIconEx(mem_dc, dx, dy, ci.hCursor.into(), 0, 0, 0, None, DI_NORMAL);
        }
        if !ii.hbmMask.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(ii.hbmMask.0));
        }
        if !ii.hbmColor.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(ii.hbmColor.0));
        }
    }
}

/// Posición actual del cursor en píxeles físicos.
pub fn cursor_pos() -> Result<(i32, i32)> {
    let mut p = POINT::default();
    unsafe { GetCursorPos(&mut p).ctx("GetCursorPos")? };
    Ok((p.x, p.y))
}

// ---------------------------------------------------------------------------
// Captura con DXGI Desktop Duplication (con caché de fotograma y fallback a GDI)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureMode {
    Auto,
    Gdi,
    Dxgi,
}

static CAPTURE_MODE: OnceLock<CaptureMode> = OnceLock::new();

fn capture_mode() -> CaptureMode {
    *CAPTURE_MODE.get_or_init(|| {
        match std::env::var("JUMP_CAPTURE")
            .unwrap_or_default()
            .trim()
            .to_lowercase()
            .as_str()
        {
            "gdi" => CaptureMode::Gdi,
            "dxgi" => CaptureMode::Dxgi,
            _ => CaptureMode::Auto,
        }
    })
}

/// Captura una región usando DXGI Desktop Duplication si está disponible (y `JUMP_CAPTURE` no
/// fuerza `gdi`); si falla en modo auto, cae a GDI BitBlt. Devuelve el fotograma y el backend.
pub fn capture_frame(region: Rect, include_cursor: bool) -> Result<(RawFrame, &'static str)> {
    match capture_mode() {
        CaptureMode::Gdi => Ok((capture_gdi(region, include_cursor)?, "gdi")),
        CaptureMode::Dxgi => match dxgi_capture(region, include_cursor) {
            Ok(frame) => Ok((frame, "dxgi")),
            Err(e) => Err(JumError::msg(format!("DXGI capture failed: {e}"))),
        },
        CaptureMode::Auto => match dxgi_capture(region, include_cursor) {
            Ok(frame) => Ok((frame, "dxgi")),
            Err(_) => Ok((capture_gdi(region, include_cursor)?, "gdi")),
        },
    }
}

struct DxgiOutput {
    rect: Rect,
    width: u32,
    height: u32,
    dupl: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    /// Último fotograma completo del monitor en BGRA empaquetado (top-down, stride = width*4).
    cached: Vec<u8>,
    valid: bool,
}

struct DxgiState {
    device: Option<ID3D11Device>,
    context: Option<ID3D11DeviceContext>,
    outputs: Vec<DxgiOutput>,
    /// Motivo si la inicialización falló (adaptador/sesión sin soporte): no reintentar.
    unavailable: Option<String>,
}

static DXGI_STATE: OnceLock<Mutex<DxgiState>> = OnceLock::new();

fn create_dxgi_state(
) -> std::result::Result<(ID3D11Device, ID3D11DeviceContext, Vec<DxgiOutput>), String> {
    unsafe {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let levels: [D3D_FEATURE_LEVEL; 3] = [
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_10_0,
        ];
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|e| format!("D3D11CreateDevice: {e}"))?;
        let device = device.ok_or_else(|| "D3D11CreateDevice returned no device".to_string())?;
        let context =
            context.ok_or_else(|| "D3D11CreateDevice returned no context".to_string())?;

        let dxgi_device: IDXGIDevice = device
            .cast()
            .map_err(|e| format!("ID3D11Device->IDXGIDevice: {e}"))?;
        let adapter: IDXGIAdapter1 = dxgi_device
            .GetAdapter()
            .and_then(|a| a.cast())
            .map_err(|e| format!("GetAdapter: {e}"))?;
        let _factory: IDXGIFactory1 = adapter
            .GetParent()
            .map_err(|e| format!("GetParent(IDXGIFactory1): {e}"))?;

        let mut outputs: Vec<DxgiOutput> = Vec::new();
        let mut idx = 0u32;
        loop {
            let Ok(output) = adapter.EnumOutputs(idx) else {
                break;
            };
            idx += 1;
            let Ok(desc) = output.GetDesc() else {
                continue;
            };
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY
                && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED
            {
                // Monitores rotados: el frame de duplicación viene sin rotar; usar GDI para ellos.
                continue;
            }
            let Ok(output1) = output.cast::<IDXGIOutput1>() else {
                continue;
            };
            let Ok(dupl) = output1.DuplicateOutput(&device) else {
                continue;
            };
            let ddesc = dupl.GetDesc();
            let w = ddesc.ModeDesc.Width;
            let h = ddesc.ModeDesc.Height;
            if w == 0 || h == 0 {
                continue;
            }
            let tdesc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging: Option<ID3D11Texture2D> = None;
            if device.CreateTexture2D(&tdesc, None, Some(&mut staging)).is_err() {
                continue;
            }
            let Some(staging) = staging else {
                continue;
            };
            let r = desc.DesktopCoordinates;
            outputs.push(DxgiOutput {
                rect: Rect {
                    x: r.left,
                    y: r.top,
                    width: r.right - r.left,
                    height: r.bottom - r.top,
                },
                width: w,
                height: h,
                dupl,
                staging,
                cached: vec![0u8; (w as usize) * (h as usize) * 4],
                valid: false,
            });
        }
        if outputs.is_empty() {
            return Err("no output supports Desktop Duplication".to_string());
        }
        Ok((device, context, outputs))
    }
}

fn dxgi_capture(region: Rect, include_cursor: bool) -> std::result::Result<RawFrame, String> {
    if region.width <= 0 || region.height <= 0 {
        return Err(format!("invalid capture region {}x{}", region.width, region.height));
    }
    let mutex = DXGI_STATE.get_or_init(|| {
        Mutex::new(DxgiState {
            device: None,
            context: None,
            outputs: Vec::new(),
            unavailable: None,
        })
    });
    let mut st = mutex.lock().map_err(|_| "DXGI state poisoned".to_string())?;
    if let Some(reason) = &st.unavailable {
        return Err(reason.clone());
    }
    if st.device.is_none() {
        match create_dxgi_state() {
            Ok((device, context, outputs)) => {
                st.device = Some(device);
                st.context = Some(context);
                st.outputs = outputs;
            }
            Err(e) => {
                st.unavailable = Some(e.clone());
                return Err(e);
            }
        }
    }
    let Some(out_idx) = st.outputs.iter().position(|o| {
        region.x >= o.rect.x
            && region.y >= o.rect.y
            && region.right() <= o.rect.right()
            && region.bottom() <= o.rect.bottom()
    }) else {
        return Err("region is not contained in a single DXGI output".to_string());
    };
    let ctx = st
        .context
        .as_ref()
        .ok_or_else(|| "DXGI context missing".to_string())?
        .clone();
    let refresh = {
        let out = &mut st.outputs[out_idx];
        refresh_output(&ctx, out)
    };
    if let Err(e) = refresh {
        // ACCESS_LOST / cambio de resolución / bloqueo: reinicializar en la próxima llamada.
        st.device = None;
        st.context = None;
        st.outputs.clear();
        return Err(e);
    }
    let out = &mut st.outputs[out_idx];
    if !out.valid {
        // Aún no llegó ningún frame real de escritorio (solo frames de puntero): sembramos la caché
        // con una captura GDI única del monitor completo. Los siguientes frames DXGI la sustituyen.
        let full = capture_gdi(out.rect, false)
            .map_err(|e| format!("DXGI seed via GDI failed: {e}"))?;
        let expected = out.width as usize * out.height as usize * 4;
        if full.bgra.len() != expected || out.cached.len() != expected {
            return Err(format!(
                "DXGI seed size mismatch: cached={} gdi={} expected={expected}",
                out.cached.len(),
                full.bgra.len()
            ));
        }
        out.cached.copy_from_slice(&full.bgra);
        out.valid = true;
    }
    let ox = (region.x - out.rect.x) as usize;
    let oy = (region.y - out.rect.y) as usize;
    let rw = region.width as usize;
    let rh = region.height as usize;
    if ox + rw > out.width as usize || oy + rh > out.height as usize {
        return Err("capture region exceeds DXGI output bounds".to_string());
    }
    let src_stride = out.width as usize * 4;
    let mut buf = vec![0u8; rw * rh * 4];
    for y in 0..rh {
        let src_off = (oy + y) * src_stride + ox * 4;
        let dst_off = y * rw * 4;
        buf[dst_off..dst_off + rw * 4].copy_from_slice(&out.cached[src_off..src_off + rw * 4]);
    }
    let mut frame = RawFrame {
        width: region.width as u32,
        height: region.height as u32,
        bgra: buf,
    };
    if include_cursor {
        composite_cursor(&mut frame.bgra, frame.width as i32, frame.height as i32, region);
    }
    Ok(frame)
}

/// Adquiere el siguiente fotograma si lo hay (timeout 0) y actualiza `out.cached`.
/// Si no hay cambios desde el último, conserva el fotograma cacheado.
fn refresh_output(
    ctx: &ID3D11DeviceContext,
    out: &mut DxgiOutput,
) -> std::result::Result<(), String> {
    unsafe {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        let mut acquired = false;
        match out.dupl.AcquireNextFrame(0, &mut info, &mut resource) {
            Ok(()) => acquired = true,
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                // Primer fotograma tras crear la duplicación: esperar brevemente una vez.
                if !out.valid
                    && out
                        .dupl
                        .AcquireNextFrame(25, &mut info, &mut resource)
                        .is_ok()
                {
                    acquired = true;
                }
            }
            Err(e) => return Err(format!("AcquireNextFrame: {e}")),
        }
        if std::env::var("JUMP_DXGI_DEBUG").is_ok() {
            eprintln!(
                "[dxgi-debug] acquired={acquired} valid={} lastPresent={} accum={} rectsCoalesced={} ptrPos=({},{}) ptrVisible={} ptrShapeBytes={} metaBytes={}",
                out.valid,
                info.LastPresentTime,
                info.AccumulatedFrames,
                info.RectsCoalesced.as_bool(),
                info.PointerPosition.Position.x,
                info.PointerPosition.Position.y,
                info.PointerPosition.Visible.as_bool(),
                info.PointerShapeBufferSize,
                info.TotalMetadataBufferSize
            );
        }
        if !acquired {
            return Ok(());
        }
        if info.LastPresentTime == 0 {
            // Frame solo de actualización de puntero (típico en el primer AcquireNextFrame tras
            // DuplicateOutput): la superficie de escritorio no es válida; conservamos la caché.
            let _ = out.dupl.ReleaseFrame();
            return Ok(());
        }
        let staging_res: ID3D11Resource = match out.staging.cast() {
            Ok(r) => r,
            Err(e) => {
                let _ = out.dupl.ReleaseFrame();
                return Err(format!("cast staging resource: {e}"));
            }
        };
        let copy_res = (|| -> std::result::Result<(), String> {
            let r = resource.ok_or_else(|| "AcquireNextFrame returned no resource".to_string())?;
            let tex: ID3D11Texture2D = r
                .cast()
                .map_err(|e| format!("IDXGIResource->ID3D11Texture2D: {e}"))?;
            let src: ID3D11Resource = tex.cast().map_err(|e| format!("texture cast: {e}"))?;
            ctx.CopyResource(&staging_res, &src);
            let mut mapped = windows::Win32::Graphics::Direct3D11::D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&staging_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("Map staging texture: {e}"))?;
            let map_res = (|| -> std::result::Result<(), String> {
                let pitch = mapped.RowPitch as usize;
                let row_bytes = out.width as usize * 4;
                let p = mapped.pData as *const u8;
                if p.is_null() {
                    return Err("mapped staging pointer is null".to_string());
                }
                if pitch < row_bytes {
                    return Err(format!("unexpected staging RowPitch {pitch} < {row_bytes}"));
                }
                for y in 0..out.height as usize {
                    let src_row = std::slice::from_raw_parts(p.add(y * pitch), row_bytes);
                    let dst_off = y * row_bytes;
                    out.cached[dst_off..dst_off + row_bytes].copy_from_slice(src_row);
                }
                Ok(())
            })();
            ctx.Unmap(&staging_res, 0);
            map_res?;
            out.valid = true;
            Ok(())
        })();
        let _ = out.dupl.ReleaseFrame();
        copy_res
    }
}

// ---------------------------------------------------------------------------
// Composición manual del cursor para el backend DXGI (GetCursorInfo + ICONINFO)
// ---------------------------------------------------------------------------

unsafe fn bitmap_to_bgra(hbm: HBITMAP) -> Option<(i32, i32, Vec<u8>)> {
    unsafe {
        let mut bmp = BITMAP::default();
        let got = GetObjectW(
            HGDIOBJ(hbm.0),
            size_of::<BITMAP>() as i32,
            Some(&mut bmp as *mut BITMAP as *mut c_void),
        );
        if got == 0 {
            return None;
        }
        let w = bmp.bmWidth;
        let h = bmp.bmHeight.abs();
        if w <= 0 || h <= 0 || w > 256 || h > 512 {
            return None;
        }
        let screen_dc = GetDC(None);
        if screen_dc.0.is_null() {
            return None;
        }
        let mut bi = BITMAPINFO::default();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
        let lines = GetDIBits(
            screen_dc,
            hbm,
            0,
            h as u32,
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut bi,
            DIB_RGB_COLORS,
        );
        let _ = ReleaseDC(None, screen_dc);
        if lines != h {
            return None;
        }
        Some((w, h, buf))
    }
}

/// Dibuja el cursor actual sobre un fotograma BGRA (para capturas DXGI, que no incluyen cursor).
fn composite_cursor(bgra: &mut [u8], width: i32, _height: i32, region: Rect) {
    unsafe {
        let mut ci = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if GetCursorInfo(&mut ci).is_err() {
            return;
        }
        if (ci.flags.0 & CURSOR_SHOWING.0) == 0 || ci.hCursor.0.is_null() {
            return;
        }
        let mut ii = ICONINFO::default();
        if GetIconInfo(ci.hCursor.into(), &mut ii).is_err() {
            return;
        }
        let mask = if !ii.hbmMask.0.is_null() {
            bitmap_to_bgra(ii.hbmMask)
        } else {
            None
        };
        let color = if !ii.hbmColor.0.is_null() {
            bitmap_to_bgra(ii.hbmColor)
        } else {
            None
        };
        if !ii.hbmMask.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(ii.hbmMask.0));
        }
        if !ii.hbmColor.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(ii.hbmColor.0));
        }
        let (cw, ch) = match (&color, &mask) {
            (Some((w, h, _)), _) => (*w, *h),
            (None, Some((w, h, _))) => (*w, h / 2),
            _ => return,
        };
        if cw <= 0 || ch <= 0 {
            return;
        }
        let has_alpha = color
            .as_ref()
            .map(|(_, _, buf)| buf.chunks_exact(4).any(|p| p[3] != 0))
            .unwrap_or(false);
        let left = ci.ptScreenPos.x - ii.xHotspot as i32;
        let top = ci.ptScreenPos.y - ii.yHotspot as i32;
        let mask_bit = |data: &Option<(i32, i32, Vec<u8>)>, cx: i32, cy: i32, lower: bool| -> bool {
            let Some((mw, mh, buf)) = data else {
                return false;
            };
            let row = if lower { cy + mh / 2 } else { cy };
            if row < 0 || row >= *mh || cx < 0 || cx >= *mw {
                return false;
            }
            let idx = (row as usize * *mw as usize + cx as usize) * 4;
            idx + 2 < buf.len() && (buf[idx] | buf[idx + 1] | buf[idx + 2]) != 0
        };
        for cy in 0..ch {
            let sy = top + cy;
            if sy < region.y || sy >= region.bottom() {
                continue;
            }
            for cx in 0..cw {
                let sx = left + cx;
                if sx < region.x || sx >= region.right() {
                    continue;
                }
                let di = (((sy - region.y) as usize) * width as usize + (sx - region.x) as usize) * 4;
                if di + 4 > bgra.len() {
                    continue;
                }
                let dst = &mut bgra[di..di + 4];
                if let Some((cwd, chd, cbuf)) = &color {
                    if cy >= *chd || cx >= *cwd {
                        continue;
                    }
                    let si = (cy as usize * *cwd as usize + cx as usize) * 4;
                    if has_alpha {
                        let a = cbuf[si + 3] as u32;
                        if a == 0 {
                            continue;
                        }
                        let inv = 255 - a;
                        dst[0] = ((cbuf[si] as u32 * a + dst[0] as u32 * inv) / 255) as u8;
                        dst[1] = ((cbuf[si + 1] as u32 * a + dst[1] as u32 * inv) / 255) as u8;
                        dst[2] = ((cbuf[si + 2] as u32 * a + dst[2] as u32 * inv) / 255) as u8;
                        dst[3] = 255;
                    } else {
                        let and_b = mask_bit(&mask, cx, cy, false);
                        let xor_b = mask_bit(&mask, cx, cy, true);
                        if and_b {
                            if xor_b {
                                for k in 0..3 {
                                    dst[k] = 255 - dst[k];
                                }
                            }
                        } else if xor_b {
                            for k in 0..3 {
                                dst[k] = 255 - cbuf[si + k];
                            }
                        } else {
                            dst[0] = cbuf[si];
                            dst[1] = cbuf[si + 1];
                            dst[2] = cbuf[si + 2];
                            dst[3] = 255;
                        }
                    }
                } else {
                    // Cursor monocromo: dst = (dst AND mascara) XOR mascara_inferior.
                    let and_b = mask_bit(&mask, cx, cy, false);
                    let xor_b = mask_bit(&mask, cx, cy, true);
                    if and_b && !xor_b {
                        // transparente: conservar destino
                    } else if !and_b && !xor_b {
                        dst[0] = 0;
                        dst[1] = 0;
                        dst[2] = 0;
                    } else if !and_b && xor_b {
                        dst[0] = 255;
                        dst[1] = 255;
                        dst[2] = 255;
                    } else {
                        for k in 0..3 {
                            dst[k] = 255 - dst[k];
                        }
                    }
                }
            }
        }
    }
}
