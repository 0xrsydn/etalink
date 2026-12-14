//! Lowercase hexadecimal encoding for identifiers and digests.
//!
//! This module encodes and decodes hex text. It implements no cryptographic
//! primitive: hashing itself belongs to `etalink-store` (task B3) and must use a
//! maintained library.

/// Encodes bytes as lowercase hexadecimal.
pub(crate) fn encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Decodes exactly `expected` bytes from lowercase hexadecimal text.
///
/// Returns `None` for any deviation: wrong length, uppercase, or non-hex
/// characters. Callers must treat `None` as a rejection, never as a value to
/// repair.
pub(crate) fn decode_exact(text: &str, expected: usize) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if bytes.len() != expected * 2 {
        return None;
    }
    let mut out = Vec::with_capacity(expected);
    for pair in bytes.chunks_exact(2) {
        let hi = hex_value(pair[0])?;
        let lo = hex_value(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}
