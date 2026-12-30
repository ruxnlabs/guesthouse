//! Handshake lines and session key derivation for the host and guest roles of `gh-agent-2`.

use crate::Error;
use crate::crypto::{MAC_BYTES, decode_hex, hex, hmac_sha256, hmac_verify, is_nonce, token_fits};
use crate::frame::{
    MAX_ANSWER_BYTES, MAX_HEAD_BYTES, MAX_SCRIPT_BYTES, Opener, Sealer, WORD_FAILED, WORD_RUN, WORD_SAID,
};
use std::io::{ErrorKind, Read, Write};

/// Protocol name carried on both handshake lines.
pub const PROTOCOL: &str = "gh-agent-2";
/// Prefix that distinguishes a `gh-agent-2` opening line from a legacy request line.
pub const PREFIX: &str = "gh-agent-2 ";

/// Why reading the guest's handshake line failed.
#[derive(Debug)]
pub enum ReadHelloError {
    /// The connection ended or reset before a single byte arrived.
    EmptyClose,
    /// Any other failure: partial line, line too long, timeout or I/O error.
    Other(Error),
}

/// Formats line 1 (`gh-agent-2 H\n`) sent by the host.
pub fn format_host_hello(host_nonce: &str) -> Result<String, Error> {
    if !is_nonce(host_nonce) {
        return Err(Error::BadNonce);
    }
    Ok(format!("{PROTOCOL} {host_nonce}\n"))
}

/// Parses line 1 (`gh-agent-2 H\n`) received by the guest and returns `H`.
pub fn parse_host_hello(line: &[u8]) -> Result<&str, Error> {
    if line.len() > MAX_HEAD_BYTES {
        return Err(Error::BadLine);
    }
    let body = line.strip_suffix(b"\n").ok_or(Error::BadLine)?;
    let text = std::str::from_utf8(body).map_err(|_| Error::BadLine)?;
    let nonce = text.strip_prefix(PREFIX).ok_or(Error::BadLine)?;
    if !is_nonce(nonce) {
        return Err(Error::BadLine);
    }
    Ok(nonce)
}

/// Formats line 2 (`gh-agent-2 G P\n`) sent by the guest.
pub fn format_guest_hello(guest_nonce: &str, proof: &[u8; MAC_BYTES]) -> Result<String, Error> {
    if !is_nonce(guest_nonce) {
        return Err(Error::BadNonce);
    }
    Ok(format!("{PROTOCOL} {guest_nonce} {}\n", hex(proof)))
}

/// Parses line 2 (`gh-agent-2 G P\n`) received by the host and returns `(G, P)`.
pub fn parse_guest_hello(line: &[u8]) -> Result<(&str, [u8; MAC_BYTES]), Error> {
    if line.len() > MAX_HEAD_BYTES {
        return Err(Error::BadLine);
    }
    let body = line.strip_suffix(b"\n").ok_or(Error::BadLine)?;
    let text = std::str::from_utf8(body).map_err(|_| Error::BadLine)?;
    let rest = text.strip_prefix(PREFIX).ok_or(Error::BadLine)?;
    let (guest_nonce, proof_hex) = rest.split_once(' ').ok_or(Error::BadLine)?;
    if !is_nonce(guest_nonce) {
        return Err(Error::BadLine);
    }
    let proof = decode_hex::<MAC_BYTES>(proof_hex).ok_or(Error::BadLine)?;
    Ok((guest_nonce, proof))
}

/// Reads the guest's handshake line one byte at a time, distinguishing a close before any byte
/// arrives from a partial line, timeout or other error.
pub fn read_guest_hello(reader: &mut impl Read) -> Result<Vec<u8>, ReadHelloError> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => {
                return Err(if line.is_empty() {
                    ReadHelloError::EmptyClose
                } else {
                    ReadHelloError::Other(Error::UnexpectedEof)
                });
            }
            Ok(_) => {
                line.push(byte[0]);
                if byte[0] == b'\n' {
                    return Ok(line);
                }
                if line.len() == MAX_HEAD_BYTES {
                    return Err(ReadHelloError::Other(Error::BadLine));
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) if line.is_empty() && error.kind() == ErrorKind::ConnectionReset => {
                return Err(ReadHelloError::EmptyClose);
            }
            Err(error) => return Err(ReadHelloError::Other(Error::Io(error))),
        }
    }
}

/// A verified answer from the guest. Intentionally lacks `Debug` so output is never logged.
pub enum Answer {
    /// The script ran and produced these UTF-8 bytes (possibly empty).
    Said(Vec<u8>),
    /// Nothing ran (the token changed before its turn or PowerShell ended).
    Failed,
}

/// The host's half of a verified `gh-agent-2` session. Intentionally lacks `Debug` and `Clone`.
pub struct HostSession {
    run: Sealer,
    answer: Opener,
}

impl HostSession {
    /// Checks the guest's line 2 proof in constant time and derives the session's one-use keys.
    pub fn verify(token: &[u8], host_nonce: &str, guest_line: &[u8]) -> Result<Self, Error> {
        if !token_fits(token) {
            return Err(Error::BadToken);
        }
        if !is_nonce(host_nonce) {
            return Err(Error::BadNonce);
        }
        let (guest_nonce, given_proof) = parse_guest_hello(guest_line)?;
        let proof_input = format!("gh-agent-2 guest {host_nonce} {guest_nonce}");
        if !hmac_verify(token, proof_input.as_bytes(), &given_proof) {
            return Err(Error::BadProof);
        }
        let (run_enc, run_mac, answer_enc, answer_mac) = derive_keys(token, host_nonce, guest_nonce);
        Ok(Self { run: Sealer::new(run_enc, run_mac), answer: Opener::new(answer_enc, answer_mac) })
    }

    /// Seals and sends the `run` frame, returning the one-use opener for the guest's answer.
    pub fn send_run(self, writer: &mut impl Write, script: &[u8]) -> Result<AnswerOpener, Error> {
        if script.len() > MAX_SCRIPT_BYTES {
            return Err(Error::TooLong);
        }
        self.run.seal_to(writer, WORD_RUN, script)?;
        Ok(AnswerOpener(self.answer))
    }

    #[cfg(test)]
    pub(crate) fn into_parts(self) -> (Sealer, Opener) {
        (self.run, self.answer)
    }
}

/// One-use opener for the guest's `said` or `failed` answer frame.
pub struct AnswerOpener(Opener);

impl AnswerOpener {
    /// Reads, authenticates and decrypts the guest's answer frame.
    pub fn open_answer(self, reader: &mut impl Read) -> Result<Answer, Error> {
        let frame = self.0.open_from(reader, &[WORD_SAID, WORD_FAILED], MAX_ANSWER_BYTES)?;
        match frame.word.as_str() {
            WORD_SAID => Ok(Answer::Said(frame.body)),
            WORD_FAILED => Ok(Answer::Failed),
            _ => Err(Error::BadWord),
        }
    }
}

/// The guest's half of a `gh-agent-2` session. Intentionally lacks `Debug` and `Clone`.
pub struct GuestSession {
    run: Opener,
    answer: Sealer,
}

impl GuestSession {
    /// Parses the host's line 1, builds line 2 with the guest's proof, and derives the one-use
    /// keys for reading the request and sealing the answer.
    pub fn start(token: &[u8], host_line: &[u8], guest_nonce: &str) -> Result<(String, Self), Error> {
        if !token_fits(token) {
            return Err(Error::BadToken);
        }
        let host_nonce = parse_host_hello(host_line)?;
        if !is_nonce(guest_nonce) {
            return Err(Error::BadNonce);
        }
        let proof = hmac_sha256(token, format!("gh-agent-2 guest {host_nonce} {guest_nonce}").as_bytes());
        let line2 = format_guest_hello(guest_nonce, &proof)?;
        let (run_enc, run_mac, answer_enc, answer_mac) = derive_keys(token, host_nonce, guest_nonce);
        let session =
            Self { run: Opener::new(run_enc, run_mac), answer: Sealer::new(answer_enc, answer_mac) };
        Ok((line2, session))
    }

    /// Splits into the one-use request opener and one-use answer sealer.
    pub fn into_parts(self) -> (Opener, Sealer) {
        (self.run, self.answer)
    }
}

fn derive_keys(
    token: &[u8],
    host_nonce: &str,
    guest_nonce: &str,
) -> ([u8; MAC_BYTES], [u8; MAC_BYTES], [u8; MAC_BYTES], [u8; MAC_BYTES]) {
    let session = hmac_sha256(token, format!("gh-agent-2 session {host_nonce} {guest_nonce}").as_bytes());
    let run_enc = hmac_sha256(&session, b"run key");
    let run_mac = hmac_sha256(&session, b"run mac");
    let answer_enc = hmac_sha256(&session, b"answer key");
    let answer_mac = hmac_sha256(&session, b"answer mac");
    (run_enc, run_mac, answer_enc, answer_mac)
}
