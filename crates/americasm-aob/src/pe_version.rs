//! Version string from a PE's version resource, found by its UTF-16 key without parsing the
//! resource tree. Shared by the launcher and the mod.

/// Finds the `ProductVersion` (else `FileVersion`) string in a PE's version resource by its
/// UTF-16 key, without parsing the resource tree.
pub fn version_from_pe_bytes(bytes: &[u8]) -> Option<String> {
    for key in ["ProductVersion", "FileVersion"] {
        let mut needle: Vec<u8> = key.encode_utf16().flat_map(u16::to_le_bytes).collect();
        needle.extend_from_slice(&[0, 0]);
        let Some(pos) = bytes
            .windows(needle.len())
            .position(|w| w == needle.as_slice())
        else {
            continue;
        };
        // Value follows after padding to a 4-byte boundary (relative to the struct, which is
        // itself 4-aligned in the file).
        let mut at = pos + needle.len();
        while !at.is_multiple_of(4) {
            at += 1;
        }
        let mut out = String::new();
        while at + 1 < bytes.len() && out.len() < 32 {
            let ch = u16::from_le_bytes([bytes[at], bytes[at + 1]]);
            if ch == 0 {
                break;
            }
            match char::from_u32(u32::from(ch)) {
                Some(c) if !c.is_control() => out.push(c),
                _ => break,
            }
            at += 2;
        }
        let out = out.trim().to_owned();
        if !out.is_empty() && out.chars().any(|c| c.is_ascii_digit()) {
            return Some(out);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::version_from_pe_bytes;

    #[test]
    fn reads_product_version() {
        let mut pe = b"MZ....".to_vec();
        while !pe.len().is_multiple_of(4) {
            pe.push(0);
        }
        pe.extend("ProductVersion".encode_utf16().flat_map(u16::to_le_bytes));
        pe.extend([0, 0]);
        while !pe.len().is_multiple_of(4) {
            pe.push(0);
        }
        pe.extend("1.2.3".encode_utf16().flat_map(u16::to_le_bytes));
        pe.extend([0, 0]);
        assert_eq!(version_from_pe_bytes(&pe).as_deref(), Some("1.2.3"));
        assert_eq!(version_from_pe_bytes(b"MZ nothing"), None);
    }
}
