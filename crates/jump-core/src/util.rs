/// Convierte un &str a UTF-16 con terminador NUL (para APIs Win32 `*W`).
pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Lee una cadena UTF-16 terminada en NUL desde un buffer.
pub fn wide_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Lee una cadena UTF-16 terminada en NUL desde un array de tamaño fijo.
pub fn wide_array_to_string<const N: usize>(buf: &[u16; N]) -> String {
    wide_to_string(buf)
}

/// Decodifica un buffer UTF-16 terminado en NUL (p. ej. portapapeles) hasta el primer NUL.
pub fn utf16z_to_string(buf: &[u16]) -> String {
    wide_to_string(buf)
}

pub fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}
