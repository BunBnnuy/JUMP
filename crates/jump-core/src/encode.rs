use std::io::{self, Write};

use fast_image_resize::images::Image;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use jpeg_encoder::{Encoder, SamplingFactor};

use crate::capture::{RawFrame, validate_dimensions};
use crate::error::{JumError, Result};

/// Maximum encoded JPEG size produced by one screenshot call.
pub const MAX_JPEG_BYTES: usize = 32 * 1024 * 1024;
/// Maximum temporary working memory (RGB buffers plus JPEG output budget).
const MAX_ENCODE_TEMP_BYTES: usize = 256 * 1024 * 1024;

pub struct EncodedFrame {
    pub width: u32,
    pub height: u32,
    pub jpeg: Vec<u8>,
    pub resize_ms: f64,
}

struct LimitedVecWriter {
    buf: Vec<u8>,
    max: usize,
}

impl LimitedVecWriter {
    fn new(capacity: usize, max: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity.min(max)),
            max,
        }
    }
}

impl Write for LimitedVecWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let next = self.buf.len().saturating_add(data.len());
        if next > self.max {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("JPEG output exceeds the {} byte limit", self.max),
            ));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn check_cancelled() -> Result<()> {
    if crate::control::cancelled() {
        return Err(JumError::msg("encode operation cancelled"));
    }
    Ok(())
}

fn checked_rgb_len(width: u32, height: u32) -> Result<usize> {
    let bgra_len = validate_dimensions(width, height)?;
    let pixels = bgra_len / 4;
    pixels
        .checked_mul(3)
        .ok_or_else(|| JumError::invalid("RGB buffer size overflow"))
}

/// BGRA → RGB, resizes (if `max_width > 0` and the image is wider) and encodes as JPEG.
pub fn encode_jpeg(frame: &RawFrame, quality: u8, max_width: u32) -> Result<EncodedFrame> {
    check_cancelled()?;
    let quality = quality.clamp(1, 100);
    let src_w = frame.width;
    let src_h = frame.height;
    let src_bgra_bytes = validate_dimensions(src_w, src_h)?;
    if frame.bgra.len() != src_bgra_bytes {
        return Err(JumError::invalid(format!(
            "raw frame buffer size {} does not match {}x{} BGRA size {src_bgra_bytes}",
            frame.bgra.len(),
            src_w,
            src_h
        )));
    }
    let src_rgb_len = checked_rgb_len(src_w, src_h)?;

    // 1) BGRA → packed RGB.
    let (out_w, out_h) = if max_width > 0 && src_w > max_width {
        let new_w = max_width.max(1);
        let new_h = (((src_h as f64) * (new_w as f64) / (src_w as f64)).round() as u32).max(1);
        validate_dimensions(new_w, new_h)?;
        (new_w, new_h)
    } else {
        (src_w, src_h)
    };
    let dst_rgb_len = if (out_w, out_h) == (src_w, src_h) {
        0
    } else {
        checked_rgb_len(out_w, out_h)?
    };
    let temp_bytes = src_rgb_len
        .checked_add(dst_rgb_len)
        .and_then(|n| n.checked_add(MAX_JPEG_BYTES))
        .ok_or_else(|| JumError::invalid("encode working memory size overflow"))?;
    if temp_bytes > MAX_ENCODE_TEMP_BYTES {
        return Err(JumError::invalid(format!(
            "encode working memory estimate {temp_bytes} exceeds the {MAX_ENCODE_TEMP_BYTES} byte limit"
        )));
    }

    let mut rgb = vec![0u8; src_rgb_len];
    for (idx, (src, dst)) in frame
        .bgra
        .chunks_exact(4)
        .zip(rgb.chunks_exact_mut(3))
        .enumerate()
    {
        if idx & 0xFFFFF == 0 && crate::control::cancelled() {
            return Err(JumError::msg("encode operation cancelled"));
        }
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
    }

    // 2) Optional resize.
    let resize_start = std::time::Instant::now();
    let (pixels, out_w, out_h) = if (out_w, out_h) != (src_w, src_h) {
        check_cancelled()?;
        let src_img = Image::from_vec_u8(src_w, src_h, rgb, PixelType::U8x3)
            .map_err(|e| JumError::msg(format!("resize source: {e}")))?;
        let mut dst_img = Image::new(out_w, out_h, PixelType::U8x3);
        let mut resizer = Resizer::new();
        let options =
            ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::CatmullRom));
        resizer
            .resize(&src_img, &mut dst_img, &options)
            .map_err(|e| JumError::msg(format!("resize: {e}")))?;
        (dst_img.into_vec(), out_w, out_h)
    } else {
        (rgb, out_w, out_h)
    };
    let resize_ms = resize_start.elapsed().as_secs_f64() * 1000.0;
    check_cancelled()?;
    if pixels.len() != out_w as usize * out_h as usize * 3 {
        return Err(JumError::msg("resized RGB buffer size mismatch"));
    }
    let out_w_u16 = u16::try_from(out_w)
        .map_err(|_| JumError::invalid(format!("JPEG width {out_w} exceeds u16 range")))?;
    let out_h_u16 = u16::try_from(out_h)
        .map_err(|_| JumError::invalid(format!("JPEG height {out_h} exceeds u16 range")))?;

    // 3) JPEG with bounded output memory.
    let capacity = (out_w as usize) * (out_h as usize) / 8 + 4096;
    let mut writer = LimitedVecWriter::new(capacity, MAX_JPEG_BYTES);
    {
        let mut encoder = Encoder::new(&mut writer, quality);
        encoder.set_sampling_factor(SamplingFactor::F_2_2);
        encoder
            .encode(&pixels, out_w_u16, out_h_u16, jpeg_encoder::ColorType::Rgb)
            .map_err(|e| JumError::msg(format!("JPEG encode: {e}")))?;
    }

    Ok(EncodedFrame {
        width: out_w,
        height: out_h,
        jpeg: writer.buf,
        resize_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u32, height: u32) -> RawFrame {
        RawFrame {
            width,
            height,
            bgra: vec![0u8; (width as usize) * (height as usize) * 4],
        }
    }

    #[test]
    fn rejects_mismatched_or_invalid_frames() {
        let bad = RawFrame {
            width: 2,
            height: 2,
            bgra: vec![0u8; 3],
        };
        assert!(encode_jpeg(&bad, 80, 0).is_err());
        let zero = RawFrame {
            width: 0,
            height: 2,
            bgra: Vec::new(),
        };
        assert!(encode_jpeg(&zero, 80, 0).is_err());
        let huge = RawFrame {
            width: 100_000,
            height: 100_000,
            bgra: Vec::new(),
        };
        assert!(encode_jpeg(&huge, 80, 0).is_err());
    }

    #[test]
    fn encodes_small_frame_and_resizes_to_max_width() {
        let enc = encode_jpeg(&frame(4, 2), 80, 2).expect("small JPEG");
        assert_eq!((enc.width, enc.height), (2, 1));
        assert!(!enc.jpeg.is_empty());
        assert_eq!(&enc.jpeg[..2], &[0xFF, 0xD8]);
        let enc = encode_jpeg(&frame(4, 2), 80, 0).expect("unresized JPEG");
        assert_eq!((enc.width, enc.height), (4, 2));
    }

    #[test]
    fn limited_writer_enforces_output_cap() {
        let mut writer = LimitedVecWriter::new(0, 4);
        assert_eq!(writer.write(&[1, 2, 3]).expect("within cap"), 3);
        assert!(writer.write(&[4, 5]).is_err());
        assert_eq!(writer.buf, vec![1, 2, 3]);
    }

    #[test]
    fn rgb_buffer_size_is_checked() {
        assert_eq!(checked_rgb_len(4, 2).expect("small"), 24);
        assert!(checked_rgb_len(0, 2).is_err());
        assert!(checked_rgb_len(20_000, 10).is_err());
    }
}
