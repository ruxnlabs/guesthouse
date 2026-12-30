//! Cryptographic building blocks: HMAC-SHA256, ChaCha20, hex coding and constant-time equality.

use chacha20::ChaCha20;
use chacha20::cipher::KeyIvInit;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::hint::black_box;

pub type HmacSha256 = Hmac<Sha256>;

/// Length of an HMAC-SHA256 tag or derived key in bytes.
pub const MAC_BYTES: usize = 32;
/// Length of a connection nonce in raw bytes.
pub const NONCE_BYTES: usize = 16;
/// Length of a connection nonce in lowercase hex digits.
pub const NONCE_HEX_LEN: usize = NONCE_BYTES * 2;
/// Length of a 32-byte tag in lowercase hex digits.
pub const TAG_HEX_LEN: usize = MAC_BYTES * 2;
/// Shortest and longest token accepted for sealed requests, in bytes.
pub const MIN_TOKEN_BYTES: usize = 32;
pub const MAX_TOKEN_BYTES: usize = 128;
/// Fixed 96-bit ChaCha20 nonce: safe because each derived key seals at most one frame.
pub(crate) const ZERO_NONCE: [u8; 12] = [0; 12];

/// Whether a token's byte length is in the range accepted by sealed requests.
pub fn token_fits(token: &[u8]) -> bool {
    (MIN_TOKEN_BYTES..=MAX_TOKEN_BYTES).contains(&token.len())
}

/// Whether `text` is a valid connection nonce: 32 lowercase ASCII hex digits.
pub fn is_nonce(text: &str) -> bool {
    text.len() == NONCE_HEX_LEN && text.bytes().all(is_lower_hex)
}

/// HMAC-SHA256 of `text` under `key`.
pub fn hmac_sha256(key: &[u8], text: &[u8]) -> [u8; MAC_BYTES] {
    let mut mac = new_hmac(key);
    mac.update(text);
    mac.finalize().into_bytes().into()
}

/// Verifies `expected` against HMAC-SHA256(`key`, `text`) in constant time.
pub fn hmac_verify(key: &[u8], text: &[u8], expected: &[u8]) -> bool {
    let mut mac = new_hmac(key);
    mac.update(text);
    mac.verify_slice(expected).is_ok()
}

/// Starts a streaming HMAC-SHA256 instance under `key`.
pub(crate) fn new_hmac(key: &[u8]) -> HmacSha256 {
    HmacSha256::new_from_slice(key).expect("HMAC accepts keys of any length")
}

/// Starts a ChaCha20 stream cipher (RFC 8439) at block counter 0 with the zero nonce.
pub(crate) fn new_cipher(key: &[u8; MAC_BYTES]) -> ChaCha20 {
    ChaCha20::new(key.into(), &ZERO_NONCE.into())
}

/// Whether two slices hold the same bytes, in a time that does not reveal where they differ.
pub fn same(given: &[u8], wanted: &[u8]) -> bool {
    if given.len() != wanted.len() {
        return false;
    }
    let differ = given.iter().zip(wanted).fold(0u8, |found, (&a, &b)| black_box(found | (a ^ b)));
    differ == 0
}

/// Encodes `bytes` as lowercase ASCII hex.
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Decodes exactly `2 * N` lowercase ASCII hex digits into `N` bytes.
pub fn decode_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let bytes = text.as_bytes();
    if bytes.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    let (pairs, _) = bytes.as_chunks::<2>();
    for (slot, pair) in out.iter_mut().zip(pairs) {
        let high = hex_nibble(pair[0])?;
        let low = hex_nibble(pair[1])?;
        *slot = (high << 4) | low;
    }
    Some(out)
}

fn is_lower_hex(byte: u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'a'..=b'f')
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}
