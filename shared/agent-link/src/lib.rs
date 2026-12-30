//! Sealed request and answer framing and mutual token proofs for the guest's agent and helpers.
//!
//! Both ends prove they hold the machine's token with fresh per-connection nonces before any script
//! or output is sent. Each direction gets its own one-use encryption and authentication keys, so
//! sealing or opening a frame consumes its key and a single nonce is never reused. This crate holds
//! no sockets and no random source, so every host and guest builds and tests the same wire format.

#![forbid(unsafe_code)]

mod crypto;
mod frame;
mod session;
#[cfg(test)]
mod tests;

use std::fmt;
use std::io;

pub use crypto::{
    MAC_BYTES, MAX_TOKEN_BYTES, MIN_TOKEN_BYTES, NONCE_BYTES, NONCE_HEX_LEN, TAG_HEX_LEN, decode_hex, hex,
    hmac_sha256, hmac_verify, is_nonce, same, token_fits,
};
pub use frame::{
    Frame, MAX_ANSWER_BYTES, MAX_HEAD_BYTES, MAX_SCRIPT_BYTES, Opener, Sealer, VerifiedHead, WORD_FAILED,
    WORD_RUN, WORD_SAID, truncate_utf8,
};
pub use session::{
    Answer, GuestSession, HostSession, PREFIX, PROTOCOL, ReadHelloError, format_guest_hello,
    format_host_hello, parse_guest_hello, parse_host_hello, read_guest_hello,
};

/// Why a sealed exchange failed. Never carries tokens, keys, scripts or answers.
#[derive(Debug)]
pub enum Error {
    /// Token length is outside the accepted range for sealed sessions.
    BadToken,
    /// Nonce is not 32 lowercase hex digits.
    BadNonce,
    /// Handshake line did not match the protocol format.
    BadLine,
    /// The peer's proof did not match the token and nonces.
    BadProof,
    /// Frame header syntax or header authentication check failed.
    BadHead,
    /// Frame word is not valid for this step.
    BadWord,
    /// Frame length exceeds the bound for this step.
    TooLong,
    /// Frame body authentication check failed.
    BadBody,
    /// The stream ended before the expected bytes arrived.
    UnexpectedEof,
    /// Underlying read or write error.
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadToken => f.write_str("token length is out of range for sealed requests"),
            Self::BadNonce => f.write_str("nonce must be 32 lowercase hex digits"),
            Self::BadLine => f.write_str("invalid protocol line"),
            Self::BadProof => f.write_str("peer proof did not match"),
            Self::BadHead => f.write_str("frame header check failed"),
            Self::BadWord => f.write_str("unexpected frame word"),
            Self::TooLong => f.write_str("frame exceeds the size limit"),
            Self::BadBody => f.write_str("frame authentication check failed"),
            Self::UnexpectedEof => f.write_str("connection ended early"),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
