//! A detached Ed25519 signature checked over a file fed to it in pieces, so a whole disk image is never held
//! in memory.

use ring::digest;

use super::key::{self, Key};
use super::packet::packets;
use super::sig::{self, Signature, Value};
use super::{Refusal, signature_bytes};

/// One signature still being checked: its digest so far, and the last byte fed, for text line endings.
struct Pending {
    signature: Signature,
    value: [u8; 64],
    context: digest::Context,
    last: u8,
}

/// A check of a detached signature over data that arrives in pieces: make it with [`Verifier::new`], give it
/// every piece in order with [`Verifier::update`], then [`Verifier::finish`] says whether the key signed them.
///
/// Only Ed25519 keys can be checked this way. An Ed25519 key signs the digest of the data, which can be
/// computed a piece at a time; `ring` checks an RSA signature only over the whole message, so an RSA key is
/// refused here and is checked with [`super::verify_detached`].
pub struct Verifier {
    point: [u8; 32],
    pending: Vec<Pending>,
}

impl Verifier {
    /// Starts checking `signature` (ASCII-armored or binary) by the key whose packet is `key_packet`, if that
    /// key's fingerprint is `fingerprint` (40 lowercase hex digits) and it is an Ed25519 key.
    pub fn new(key_packet: &[u8], fingerprint: &str, signature: &[u8]) -> Result<Self, Refusal> {
        let key = key::pinned(key_packet, fingerprint).ok_or(Refusal::Key)?;
        let Key::Ed25519 { point, .. } = key else { return Err(Refusal::Key) };
        let mut pending = Vec::new();
        let bytes = signature_bytes(signature)?;
        for body in packets(&bytes, 2) {
            let Some(signature) = Signature::parse(body).filter(|found| found.fits(&key)) else { continue };
            let (Value::Ed25519(value), Some(algorithm)) =
                (&signature.value, sig::digest_algorithm(signature.hash))
            else {
                continue;
            };
            let (value, context) = (*value, digest::Context::new(algorithm));
            pending.push(Pending { signature, value, context, last: 0 });
        }
        if pending.is_empty() {
            return Err(Refusal::Signature);
        }
        Ok(Self { point, pending })
    }

    /// Adds the next piece of the data.
    pub fn update(&mut self, piece: &[u8]) {
        for one in &mut self.pending {
            if one.signature.kind == sig::TEXT {
                sig::canonical_text(piece, &mut one.last, |part| one.context.update(part));
            } else {
                one.context.update(piece);
            }
        }
    }

    /// Whether the key signed all the data given.
    pub fn finish(self) -> Result<(), Refusal> {
        let mut last = Refusal::Signature;
        for mut one in self.pending {
            one.context.update(&one.signature.trailer);
            match sig::check_ed25519(&self.point, one.context, &one.value) {
                Ok(()) => return Ok(()),
                Err(refusal) => last = refusal,
            }
        }
        Err(last)
    }
}
