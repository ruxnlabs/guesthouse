//! Authenticated, encrypted one-shot frames for requests and answers.
//!
//! Wire layout:
//! ```text
//! WORD " " LENGTH " " HEAD_MAC_HEX "\n"   LENGTH bytes ciphertext   32 bytes raw body MAC
//! ```
//! Sealing and opening consume their key values so a derived key and fixed nonce are never reused.

use crate::Error;
use crate::crypto::{MAC_BYTES, decode_hex, hex, hmac_sha256, hmac_verify, new_cipher, new_hmac};
use chacha20::cipher::StreamCipher;
use hmac::Mac;
use std::io::{ErrorKind, Read, Write};

/// Maximum length of a frame header or handshake line, including its trailing `\n`.
pub const MAX_HEAD_BYTES: usize = 128;
/// Maximum decimal digits in a frame length field.
const MAX_LENGTH_DIGITS: usize = 8;
/// Largest script a sealed request may carry (48 MiB, matching 64 MiB Base64).
pub const MAX_SCRIPT_BYTES: usize = 48 << 20;
/// Largest answer a sealed reply may carry (4 MiB).
pub const MAX_ANSWER_BYTES: usize = 4 << 20;
/// Piecewise read/write chunk size so neither end reserves the declared length upfront.
const CHUNK_BYTES: usize = 64 << 10;

pub const WORD_RUN: &str = "run";
pub const WORD_SAID: &str = "said";
pub const WORD_FAILED: &str = "failed";

/// One-use key pair for sealing a single frame in one direction. Intentionally lacks `Debug` and
/// `Clone`.
pub struct Sealer {
    enc: [u8; MAC_BYTES],
    mac: [u8; MAC_BYTES],
}

impl Sealer {
    pub(crate) fn new(enc: [u8; MAC_BYTES], mac: [u8; MAC_BYTES]) -> Self {
        Self { enc, mac }
    }

    #[cfg(test)]
    pub(crate) fn keys(&self) -> ([u8; MAC_BYTES], [u8; MAC_BYTES]) {
        (self.enc, self.mac)
    }

    /// Seals `plaintext` under `word` and writes header, ciphertext and raw tag to `writer`.
    /// Consumes `self` so the key is never reused with the fixed nonce.
    pub fn seal_to(self, writer: &mut impl Write, word: &str, plaintext: &[u8]) -> Result<(), Error> {
        if !is_word(word) {
            return Err(Error::BadWord);
        }
        let len_text = plaintext.len().to_string();
        if len_text.len() > MAX_LENGTH_DIGITS {
            return Err(Error::TooLong);
        }
        let head_tag = hmac_sha256(&self.mac, format!("head {word} {len_text}").as_bytes());
        let head_line = format!("{word} {len_text} {}\n", hex(&head_tag));
        if head_line.len() > MAX_HEAD_BYTES {
            return Err(Error::BadHead);
        }
        writer.write_all(head_line.as_bytes())?;

        let mut cipher = new_cipher(&self.enc);
        let mut body_mac = new_hmac(&self.mac);
        body_mac.update(format!("body {word} {len_text}\n").as_bytes());

        if !plaintext.is_empty() {
            let mut buf = vec![0u8; CHUNK_BYTES.min(plaintext.len())];
            for chunk in plaintext.chunks(buf.len()) {
                let slice = &mut buf[..chunk.len()];
                slice.copy_from_slice(chunk);
                cipher.apply_keystream(slice);
                body_mac.update(slice);
                writer.write_all(slice)?;
            }
        }

        let tag = body_mac.finalize().into_bytes();
        writer.write_all(&tag)?;
        flush_retry(writer)?;
        Ok(())
    }
}

/// One-use key pair for reading and opening a single frame in one direction. Intentionally lacks
/// `Debug` and `Clone`.
pub struct Opener {
    enc: [u8; MAC_BYTES],
    mac: [u8; MAC_BYTES],
}

impl Opener {
    pub(crate) fn new(enc: [u8; MAC_BYTES], mac: [u8; MAC_BYTES]) -> Self {
        Self { enc, mac }
    }

    #[cfg(test)]
    pub(crate) fn keys(&self) -> ([u8; MAC_BYTES], [u8; MAC_BYTES]) {
        (self.enc, self.mac)
    }

    /// Reads and authenticates only the frame header, without reading any body bytes.
    ///
    /// Order of checks: header syntax and header MAC first, then allowed word and length bound.
    /// Consumes `self` so an opener cannot be reused.
    pub fn read_head(
        self,
        reader: &mut impl Read,
        allowed_words: &[&str],
        max_len: usize,
    ) -> Result<VerifiedHead, Error> {
        let line = read_bounded_line(reader, MAX_HEAD_BYTES)?;
        let (word, len_text, len, head_tag) = parse_head_line(&line)?;
        if !hmac_verify(&self.mac, format!("head {word} {len_text}").as_bytes(), &head_tag) {
            return Err(Error::BadHead);
        }
        if !allowed_words.contains(&word) {
            return Err(Error::BadWord);
        }
        if len > max_len || (word == WORD_FAILED && len != 0) {
            return Err(Error::TooLong);
        }
        Ok(VerifiedHead { opener: self, word: word.to_owned(), len })
    }

    /// Reads, authenticates and decrypts one complete frame.
    pub fn open_from(
        self,
        reader: &mut impl Read,
        allowed_words: &[&str],
        max_len: usize,
    ) -> Result<Frame, Error> {
        self.read_head(reader, allowed_words, max_len)?.read_body(reader)
    }
}

/// A frame whose header MAC, word and length bound have been checked, ready to read its body.
pub struct VerifiedHead {
    opener: Opener,
    word: String,
    len: usize,
}

impl VerifiedHead {
    pub fn word(&self) -> &str {
        &self.word
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Reads the declared body piecewise (never reserving `len` upfront), verifies the body MAC in
    /// constant time, and only then decrypts.
    pub fn read_body(self, reader: &mut impl Read) -> Result<Frame, Error> {
        let mut body_mac = new_hmac(&self.opener.mac);
        body_mac.update(format!("body {} {}\n", self.word, self.len).as_bytes());

        let mut body = Vec::new();
        if self.len > 0 {
            let mut chunk = vec![0u8; CHUNK_BYTES.min(self.len)];
            let mut remaining = self.len;
            while remaining > 0 {
                let want = remaining.min(chunk.len());
                let got = read_some_retry(reader, &mut chunk[..want])?;
                if got == 0 {
                    return Err(Error::UnexpectedEof);
                }
                body.extend_from_slice(&chunk[..got]);
                body_mac.update(&chunk[..got]);
                remaining -= got;
            }
        }

        let mut tag = [0u8; MAC_BYTES];
        read_exact_eof(reader, &mut tag)?;
        if body_mac.verify_slice(&tag).is_err() {
            return Err(Error::BadBody);
        }

        let mut cipher = new_cipher(&self.opener.enc);
        cipher.apply_keystream(&mut body);
        Ok(Frame { word: self.word, body })
    }
}

/// A verified, decrypted frame. Intentionally lacks `Debug` so callers cannot accidentally log the
/// body.
pub struct Frame {
    pub word: String,
    pub body: Vec<u8>,
}

/// Shortens `text` to at most `max_bytes` bytes without cutting through a UTF-8 character.
pub fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes { text } else { &text[..text.floor_char_boundary(max_bytes)] }
}

/// Reads a single `\n`-terminated line up to `max_bytes` (including `\n`), one byte at a time so
/// nothing after `\n` is consumed.
pub(crate) fn read_bounded_line(reader: &mut impl Read, max_bytes: usize) -> Result<Vec<u8>, Error> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match read_some_retry(reader, &mut byte)? {
            0 => return Err(Error::UnexpectedEof),
            _ => {
                line.push(byte[0]);
                if byte[0] == b'\n' {
                    return Ok(line);
                }
                if line.len() == max_bytes {
                    return Err(Error::BadHead);
                }
            }
        }
    }
}

fn parse_head_line(line: &[u8]) -> Result<(&str, &str, usize, [u8; MAC_BYTES]), Error> {
    if line.len() > MAX_HEAD_BYTES {
        return Err(Error::BadHead);
    }
    let body = line.strip_suffix(b"\n").ok_or(Error::BadHead)?;
    let text = std::str::from_utf8(body).map_err(|_| Error::BadHead)?;
    let (word, rest) = text.split_once(' ').ok_or(Error::BadHead)?;
    let (len_text, tag_hex) = rest.split_once(' ').ok_or(Error::BadHead)?;
    if !is_word(word) || !is_decimal_length(len_text) {
        return Err(Error::BadHead);
    }
    let len = len_text.parse::<usize>().map_err(|_| Error::BadHead)?;
    let tag = decode_hex::<MAC_BYTES>(tag_hex).ok_or(Error::BadHead)?;
    Ok((word, len_text, len, tag))
}

fn is_word(word: &str) -> bool {
    !word.is_empty() && word.bytes().all(|byte| byte.is_ascii_lowercase())
}

fn is_decimal_length(text: &str) -> bool {
    match text.as_bytes() {
        [b'0'] => true,
        [b'1'..=b'9', rest @ ..] => rest.len() < MAX_LENGTH_DIGITS && rest.iter().all(u8::is_ascii_digit),
        _ => false,
    }
}

pub(crate) fn read_some_retry(reader: &mut impl Read, buf: &mut [u8]) -> Result<usize, Error> {
    loop {
        match reader.read(buf) {
            Ok(n) => return Ok(n),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(Error::Io(error)),
        }
    }
}

fn read_exact_eof(reader: &mut impl Read, mut buf: &mut [u8]) -> Result<(), Error> {
    while !buf.is_empty() {
        let got = read_some_retry(reader, buf)?;
        if got == 0 {
            return Err(Error::UnexpectedEof);
        }
        buf = &mut buf[got..];
    }
    Ok(())
}

fn flush_retry(writer: &mut impl Write) -> Result<(), Error> {
    loop {
        match writer.flush() {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(Error::Io(error)),
        }
    }
}
