// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Strict RFC-4648 standard Base64 decoder and redacted wrapper for `mcp-agent` `stdin_base64`.

use std::fmt;

/// Maximum decoded byte length accepted for `mcp-agent` `exec` `stdin_base64` (128 KiB).
pub(crate) const MAX_STDIN_BYTES: usize = 131_072;

pub(crate) const INVALID_BASE64_MESSAGE: &str = "stdin_base64 has to be valid base64 text.";
pub(crate) const STDIN_TOO_LARGE_MESSAGE: &str =
    "stdin_base64 is too large: at most 131072 bytes are allowed.";

/// Redacted wrapper around decoded stdin bytes so `Debug` never prints raw input contents.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RedactedStdin(Vec<u8>);

impl RedactedStdin {
    pub(crate) fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.0
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for RedactedStdin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<{} bytes>", self.0.len())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StdinBase64Error {
    InvalidBase64,
    TooLarge,
}

impl StdinBase64Error {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::InvalidBase64 => INVALID_BASE64_MESSAGE,
            Self::TooLarge => STDIN_TOO_LARGE_MESSAGE,
        }
    }
}

fn decode_sextet(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Strictly decodes RFC-4648 standard Base64 (`+`, `/`, `=` padding, no whitespace, canonical
/// trailing bits) up to [`MAX_STDIN_BYTES`] raw bytes.
pub(crate) fn decode_stdin_base64(input: &str) -> Result<RedactedStdin, StdinBase64Error> {
    if input.is_empty() {
        return Ok(RedactedStdin::new(Vec::new()));
    }
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err(StdinBase64Error::InvalidBase64);
    }
    let pad = if bytes.ends_with(b"==") {
        2
    } else if bytes.ends_with(b"=") {
        1
    } else {
        0
    };
    let total_out = (bytes.len() / 4) * 3 - pad;
    let mut out = if total_out <= MAX_STDIN_BYTES { Some(Vec::with_capacity(total_out)) } else { None };
    let (chunks, _) = bytes.as_chunks::<4>();
    let last_idx = chunks.len() - 1;
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx == last_idx;
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return Err(StdinBase64Error::InvalidBase64);
            }
            let v0 = decode_sextet(chunk[0]).ok_or(StdinBase64Error::InvalidBase64)?;
            let v1 = decode_sextet(chunk[1]).ok_or(StdinBase64Error::InvalidBase64)?;
            if v1 & 0x0f != 0 {
                return Err(StdinBase64Error::InvalidBase64);
            }
            if let Some(buf) = out.as_mut() {
                buf.push((v0 << 2) | (v1 >> 4));
            }
        } else if chunk[3] == b'=' {
            if !is_last {
                return Err(StdinBase64Error::InvalidBase64);
            }
            let v0 = decode_sextet(chunk[0]).ok_or(StdinBase64Error::InvalidBase64)?;
            let v1 = decode_sextet(chunk[1]).ok_or(StdinBase64Error::InvalidBase64)?;
            let v2 = decode_sextet(chunk[2]).ok_or(StdinBase64Error::InvalidBase64)?;
            if v2 & 0x03 != 0 {
                return Err(StdinBase64Error::InvalidBase64);
            }
            if let Some(buf) = out.as_mut() {
                buf.push((v0 << 2) | (v1 >> 4));
                buf.push((v1 << 4) | (v2 >> 2));
            }
        } else {
            let v0 = decode_sextet(chunk[0]).ok_or(StdinBase64Error::InvalidBase64)?;
            let v1 = decode_sextet(chunk[1]).ok_or(StdinBase64Error::InvalidBase64)?;
            let v2 = decode_sextet(chunk[2]).ok_or(StdinBase64Error::InvalidBase64)?;
            let v3 = decode_sextet(chunk[3]).ok_or(StdinBase64Error::InvalidBase64)?;
            if let Some(buf) = out.as_mut() {
                buf.push((v0 << 2) | (v1 >> 4));
                buf.push((v1 << 4) | (v2 >> 2));
                buf.push((v2 << 6) | v3);
            }
        }
    }
    match out {
        Some(buf) => Ok(RedactedStdin::new(buf)),
        None => Err(StdinBase64Error::TooLarge),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    fn encode_b64(raw: &[u8]) -> String {
        let mut out = String::with_capacity(raw.len().div_ceil(3) * 4);
        for chunk in raw.chunks(3) {
            let b0 = chunk[0];
            let b1 = *chunk.get(1).unwrap_or(&0);
            let b2 = *chunk.get(2).unwrap_or(&0);
            out.push(ALPHABET[(b0 >> 2) as usize] as char);
            out.push(ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
            if chunk.len() >= 2 {
                out.push(ALPHABET[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() == 3 {
                out.push(ALPHABET[(b2 & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    #[test]
    fn decodes_empty_ascii_and_all_byte_values() {
        let empty = decode_stdin_base64("").unwrap();
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
        assert_eq!(empty.into_bytes(), Vec::<u8>::new());

        for (encoded, expected) in [
            ("Zg==", b"f".as_slice()),
            ("Zm8=", b"fo".as_slice()),
            ("Zm9v", b"foo".as_slice()),
            ("Zm9vYg==", b"foob".as_slice()),
            ("Zm9vYmE=", b"fooba".as_slice()),
            ("Zm9vYmFy", b"foobar".as_slice()),
        ] {
            let decoded = decode_stdin_base64(encoded).unwrap();
            assert_eq!(decoded.len(), expected.len());
            assert!(!decoded.is_empty());
            assert_eq!(decoded.into_bytes(), expected);
        }

        let all_bytes: Vec<u8> = (0..=255).collect();
        let encoded = encode_b64(&all_bytes);
        assert_eq!(decode_stdin_base64(&encoded).unwrap().into_bytes(), all_bytes);
    }

    #[test]
    fn enforces_max_size_and_validates_invalid_huge_input_first() {
        let exact: Vec<u8> = (0..MAX_STDIN_BYTES).map(|i| (i % 251) as u8).collect();
        let exact_b64 = encode_b64(&exact);
        assert_eq!(exact_b64.len(), 174_764);
        assert_eq!(decode_stdin_base64(&exact_b64).unwrap().into_bytes(), exact);

        let too_large = vec![b'x'; MAX_STDIN_BYTES + 1];
        let too_large_b64 = encode_b64(&too_large);
        assert_eq!(decode_stdin_base64(&too_large_b64), Err(StdinBase64Error::TooLarge));
        assert_eq!(StdinBase64Error::TooLarge.message(), STDIN_TOO_LARGE_MESSAGE);

        let mut invalid_huge = "AAAA".repeat(45_000);
        invalid_huge.push_str("AAA!");
        assert_eq!(decode_stdin_base64(&invalid_huge), Err(StdinBase64Error::InvalidBase64));

        let mut invalid_huge_tail_bits = "AAAA".repeat(45_000);
        invalid_huge_tail_bits.push_str("AAB=");
        assert_eq!(decode_stdin_base64(&invalid_huge_tail_bits), Err(StdinBase64Error::InvalidBase64));

        let mut invalid_huge_mid_pad = "AA==".to_owned();
        invalid_huge_mid_pad.push_str(&"AAAA".repeat(45_000));
        assert_eq!(decode_stdin_base64(&invalid_huge_mid_pad), Err(StdinBase64Error::InvalidBase64));
    }

    #[test]
    fn rejects_non_strict_base64_and_non_canonical_trailing_bits() {
        assert_eq!(StdinBase64Error::InvalidBase64.message(), INVALID_BASE64_MESSAGE);
        for bad in [
            " ", "Zm9v\n", "Zm9v\r\n", "Zm 9v", "\tZm9v", "Zm9v ", "--__", "ab-c", "ab_c", "Zg", "Zm8", "A",
            "===", "====", "A===", "AB=C", "=AAA", "A=AA", "AA==AAAA", "AAA=AAAA", "Zm9v====", "Zg==!",
            // Non-canonical trailing bits for 2-pad (low 4 bits of second sextet must be 0).
            "AB==", "AP==",
            // Non-canonical trailing bits for 1-pad (low 2 bits of third sextet must be 0).
            "AAB=", "AAD=",
        ] {
            assert_eq!(
                decode_stdin_base64(bad),
                Err(StdinBase64Error::InvalidBase64),
                "expected InvalidBase64 for {bad:?}"
            );
        }
    }

    #[test]
    fn debug_redacts_decoded_contents() {
        let secret = b"super-secret-password-123";
        let redacted = decode_stdin_base64(&encode_b64(secret)).unwrap();
        let formatted = format!("{redacted:?}");
        assert_eq!(formatted, format!("<{} bytes>", secret.len()));
        assert!(!formatted.contains("super-secret"));
    }
}
