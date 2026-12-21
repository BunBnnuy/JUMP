use fast_image_resize::images::Image;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use jpeg_encoder::{Encoder, SamplingFactor};

use crate::capture::RawFrame;
use crate::error::{JumError, Result};

pub struct EncodedFrame {
    pub width: u32,
    pub height: u32,
    pub jpeg: Vec<u8>,
    pub resize_ms: f64,
}

/// BGRA → RGB, reescala (si `max_width > 0` y la imagen es más ancha) y codifica en JPEG.
pub fn encode_jpeg(frame: &RawFrame, quality: u8, max_width: u32) -> Result<EncodedFrame> {
    let quality = quality.clamp(1, 100);
    let src_w = frame.width;
    let src_h = frame.height;

    // 1) BGRA → RGB empaquetado.
    let mut rgb = vec![0u8; (src_w as usize) * (src_h as usize) * 3];
    for (src, dst) in frame.bgra.chunks_exact(4).zip(rgb.chunks_exact_mut(3)) {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
    }

    // 2) Reescalado opcional.
    let resize_start = std::time::Instant::now();
    let (pixels, out_w, out_h) = if max_width > 0 && src_w > max_width {
        let new_w = max_width.max(1);
        let new_h = (((src_h as f64) * (new_w as f64) / (src_w as f64)).round() as u32).max(1);
        let src_img = Image::from_vec_u8(src_w, src_h, rgb, PixelType::U8x3)
            .map_err(|e| JumError::msg(format!("resize source: {e}")))?;
        let mut dst_img = Image::new(new_w, new_h, PixelType::U8x3);
        let mut resizer = Resizer::new();
        let options =
            ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::CatmullRom));
        resizer
            .resize(&src_img, &mut dst_img, &options)
            .map_err(|e| JumError::msg(format!("resize: {e}")))?;
        (dst_img.into_vec(), new_w, new_h)
    } else {
        (rgb, src_w, src_h)
    };
    let resize_ms = resize_start.elapsed().as_secs_f64() * 1000.0;

    // 3) JPEG.
    let mut out = Vec::with_capacity((out_w as usize) * (out_h as usize) / 8 + 4096);
    {
        let mut encoder = Encoder::new(&mut out, quality);
        encoder.set_sampling_factor(SamplingFactor::F_2_2);
        encoder
            .encode(
                &pixels,
                out_w as u16,
                out_h as u16,
                jpeg_encoder::ColorType::Rgb,
            )
            .map_err(|e| JumError::msg(format!("JPEG encode: {e}")))?;
    }

    Ok(EncodedFrame {
        width: out_w,
        height: out_h,
        jpeg: out,
        resize_ms,
    })
}
