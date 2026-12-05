//! A version 4 signature packet, and whether a key made it over some bytes.

use std::borrow::Cow;

use ring::{digest, signature};

use super::Refusal;
use super::key::Key;
use super::packet::{be16, mpi};

/// A signature over the bytes as they are.
pub(super) const BINARY: u8 = 0x00;
/// A signature over text with its line endings made CR LF.
pub(super) const TEXT: u8 = 0x01;

/// The signature's value, as its key's algorithm writes it.
#[derive(Clone)]
pub(super) enum Value {
    /// An RSA signature, without the leading zeros the packet leaves out.
    Rsa(Vec<u8>),
    /// An Ed25519 signature: R then S, 32 bytes each.
    Ed25519([u8; 64]),
}

/// What a signature packet says.
#[derive(Clone)]
pub(super) struct Signature {
    /// Whether it covers bytes ([`BINARY`]) or text ([`TEXT`]).
    pub(super) kind: u8,
    /// The public-key algorithm that made it.
    pub(super) algorithm: u8,
    /// The hash algorithm it signs a digest of.
    pub(super) hash: u8,
    /// The trailer hashed after the data: the packet's start through its hashed subpackets, then the version 4
    /// marker and that start's length.
    pub(super) trailer: Vec<u8>,
    pub(super) value: Value,
}

/// A 32-byte half of an Ed25519 signature from an MPI, which leaves out leading zeros.
fn half(value: &[u8]) -> Option<[u8; 32]> {
    let mut out = [0; 32];
    out.get_mut(32usize.checked_sub(value.len())?..)?.copy_from_slice(value);
    Some(out)
}

impl Signature {
    /// The signature in a signature packet's body, if it is a version 4 one of a document's bytes or text.
    pub(super) fn parse(body: &[u8]) -> Option<Self> {
        let &[4, kind @ (BINARY | TEXT), algorithm, hash, ref rest @ ..] = body else { return None };
        let header = 6 + be16(rest)?;
        let after = body.get(header..)?;
        let unhashed = be16(after)?;
        // After the unhashed subpackets come the digest's first two bytes, then the value.
        let value = after.get(2 + unhashed + 2..)?;
        let value = match algorithm {
            1 => Value::Rsa(mpi(value)?.0.to_vec()),
            22 => {
                let (r, rest) = mpi(value)?;
                let (s, _) = mpi(rest)?;
                let mut both = [0; 64];
                both[..32].copy_from_slice(&half(r)?);
                both[32..].copy_from_slice(&half(s)?);
                Value::Ed25519(both)
            }
            27 => Value::Ed25519(value.get(..64)?.try_into().ok()?),
            _ => return None,
        };
        let mut trailer = body[..header].to_vec();
        trailer.extend([4, 0xff]);
        trailer.extend(u32::try_from(header).ok()?.to_be_bytes());
        Some(Self { kind, algorithm, hash, trailer, value })
    }

    /// Whether `key` could have made this signature: the same algorithm, with a digest this can compute.
    pub(super) fn fits(&self, key: &Key) -> bool {
        let algorithm = match key {
            Key::Rsa { .. } => 1,
            Key::Ed25519 { algorithm, .. } => *algorithm,
        };
        algorithm == self.algorithm && digest_algorithm(self.hash).is_some()
    }
}

/// The digest an OpenPGP hash algorithm number names, of those a signature may use here.
pub(super) fn digest_algorithm(hash: u8) -> Option<&'static digest::Algorithm> {
    match hash {
        8 => Some(&digest::SHA256),
        9 => Some(&digest::SHA384),
        10 => Some(&digest::SHA512),
        _ => None,
    }
}

/// The name a clearsigned message's `Hash:` header gives an OpenPGP hash algorithm number.
pub(super) fn hash_name(hash: u8) -> Option<&'static str> {
    match hash {
        8 => Some("SHA256"),
        9 => Some("SHA384"),
        10 => Some("SHA512"),
        _ => None,
    }
}

/// Passes `chunk` to `sink` with each line ending made CR LF. `last` is the byte before the chunk, and is left
/// as the chunk's last byte, so a CR LF split between two chunks stays as it is.
pub(super) fn canonical_text(chunk: &[u8], last: &mut u8, mut sink: impl FnMut(&[u8])) {
    let mut start = 0;
    for (at, byte) in chunk.iter().enumerate() {
        if *byte == b'\n' {
            let before = if at == 0 { *last } else { chunk[at - 1] };
            sink(&chunk[start..at]);
            sink(if before == b'\r' { b"\n" } else { b"\r\n" });
            start = at + 1;
        }
    }
    sink(&chunk[start..]);
    if let Some(byte) = chunk.last() {
        *last = *byte;
    }
}

/// Checks an Ed25519 signature over the digest of the data and the signature's trailer, which `context` holds
/// once the trailer is in it.
pub(super) fn check_ed25519(
    point: &[u8; 32],
    context: digest::Context,
    value: &[u8; 64],
) -> Result<(), Refusal> {
    let digest = context.finish();
    let key = signature::UnparsedPublicKey::new(&signature::ED25519, point);
    key.verify(digest.as_ref(), value).map_err(|_| Refusal::Mismatch)
}

/// Checks `sig` over `data`, which is already text with CR LF line endings when `canonical` is set.
pub(super) fn check(key: &Key, sig: &Signature, data: &[u8], canonical: bool) -> Result<(), Refusal> {
    if !sig.fits(key) {
        return Err(Refusal::Signature);
    }
    let data = if sig.kind == TEXT && !canonical {
        let mut text = Vec::with_capacity(data.len());
        canonical_text(data, &mut 0, |piece| text.extend(piece));
        Cow::Owned(text)
    } else {
        Cow::Borrowed(data)
    };
    match (key, &sig.value) {
        (Key::Rsa { der, width }, Value::Rsa(value)) => {
            let algorithm: &'static signature::RsaParameters = match sig.hash {
                8 => &signature::RSA_PKCS1_2048_8192_SHA256,
                9 => &signature::RSA_PKCS1_2048_8192_SHA384,
                10 => &signature::RSA_PKCS1_2048_8192_SHA512,
                _ => return Err(Refusal::Signature),
            };
            // `ring` hashes the message itself, so it is given the data and the trailer as one.
            let mut message = data.into_owned();
            message.extend(&sig.trailer);
            // The signature is as long as the modulus, with the leading zeros the packet leaves out.
            let mut padded = vec![0; width.saturating_sub(value.len())];
            padded.extend(value);
            let key = signature::UnparsedPublicKey::new(algorithm, der);
            key.verify(&message, &padded).map_err(|_| Refusal::Mismatch)
        }
        (Key::Ed25519 { point, .. }, Value::Ed25519(value)) => {
            let algorithm = digest_algorithm(sig.hash).ok_or(Refusal::Signature)?;
            let mut context = digest::Context::new(algorithm);
            context.update(&data);
            context.update(&sig.trailer);
            check_ed25519(point, context, value)
        }
        _ => Err(Refusal::Signature),
    }
}
