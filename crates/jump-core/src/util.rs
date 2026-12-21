/// Converts a &str to NUL-terminated UTF-16 (for Win32 `*W` APIs).
pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Reads a NUL-terminated UTF-16 string from a buffer.
pub fn wide_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Reads a NUL-terminated UTF-16 string from a fixed-size array.
pub fn wide_array_to_string<const N: usize>(buf: &[u16; N]) -> String {
    wide_to_string(buf)
}

/// Decodes a NUL-terminated UTF-16 buffer (e.g. clipboard) up to the first NUL.
pub fn utf16z_to_string(buf: &[u16]) -> String {
    wide_to_string(buf)
}

pub fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}
