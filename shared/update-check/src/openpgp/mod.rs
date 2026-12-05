//! Whether a pinned OpenPGP key signed a file, as a distribution signs the list of its images' checksums.
//! Only the one key it is given is trusted, named by its fingerprint, so no keyring or `gpg` is needed on any
//! host.
//!
//! The key is a version 4 RSA key or an Ed25519 key, in its legacy EdDSA form or the version 4 Ed25519 one.
//! A signature is a version 4 one over a document's bytes or its text, hashed with SHA-256, SHA-384 or
//! SHA-512. It comes detached, ASCII-armored as Ubuntu's `SHA256SUMS.gpg` and Debian's `SHA256SUMS.sign` are
//! or binary as Arch's `.sig` is, or around the text it signs, as Fedora's clearsigned `CHECKSUM` is.
//! [`Verifier`] checks a detached Ed25519 signature over a file given in pieces, as Arch signs its image
//! itself rather than a list of checksums.

mod clearsign;
mod key;
mod packet;
mod sig;
mod stream;

use std::borrow::Cow;

use clearsign::Clearsigned;
use key::Key;
use packet::{dearmor, is_armored, packets};
use sig::Signature;

pub use stream::Verifier;

/// What a check says when it fails.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The key isn't the one pinned, or isn't a kind this check takes.
    Key,
    /// The signature isn't a kind this check takes, or is cut short, or the text around it isn't framed as a
    /// clearsigned message is.
    Signature,
    /// The key didn't sign these bytes.
    Mismatch,
}

/// The packets in a detached signature, from its armor when it is ASCII-armored.
fn signature_bytes(signature: &[u8]) -> Result<Cow<'_, [u8]>, Refusal> {
    if !is_armored(signature) {
        return Ok(Cow::Borrowed(signature));
    }
    let text = std::str::from_utf8(signature).map_err(|_| Refusal::Signature)?;
    dearmor(text.trim_start()).map(Cow::Owned).ok_or(Refusal::Signature)
}

/// Checks each signature packet in `packets_bytes` that `takes` allows over `data`, until one checks out.
fn check_any(
    key: &Key,
    packets_bytes: &[u8],
    data: &[u8],
    canonical: bool,
    takes: impl Fn(&Signature) -> bool,
) -> Result<(), Refusal> {
    let mut last = Refusal::Signature;
    for body in packets(packets_bytes, 2) {
        let result = match Signature::parse(body).filter(&takes) {
            Some(signature) => sig::check(key, &signature, data, canonical),
            None => Err(Refusal::Signature),
        };
        match result {
            Ok(()) => return Ok(()),
            Err(refusal) => last = refusal,
        }
    }
    Err(last)
}

/// Whether `signature` (ASCII-armored) is a signature of `data` by the key whose packet is
/// `key_packet`, and that key's fingerprint is `fingerprint` (40 lowercase hex digits).
///
/// This takes only an RSA key and a signature of a document's bytes, as it always has; the Linux host checks
/// Ubuntu's list with it. [`verify_detached`] takes the other kinds.
pub fn verify(key_packet: &[u8], fingerprint: &str, data: &[u8], signature: &[u8]) -> Result<(), Refusal> {
    let key = key::pinned(key_packet, fingerprint).ok_or(Refusal::Key)?;
    if !matches!(key, Key::Rsa { .. }) {
        return Err(Refusal::Key);
    }
    let signature = std::str::from_utf8(signature).ok().and_then(dearmor).ok_or(Refusal::Signature)?;
    check_any(&key, &signature, data, false, |found| found.kind == sig::BINARY)
}

/// Whether `signature`, detached and either ASCII-armored or binary, is a signature of `data` by the key whose
/// packet is `key_packet`, and that key's fingerprint is `fingerprint` (40 lowercase hex digits).
///
/// The key may be RSA or Ed25519, and the packet a primary key's or a subkey's, each named by its own
/// fingerprint. A signature of text is checked over `data` with its line endings made CR LF.
pub fn verify_detached(
    key_packet: &[u8],
    fingerprint: &str,
    data: &[u8],
    signature: &[u8],
) -> Result<(), Refusal> {
    let key = key::pinned(key_packet, fingerprint).ok_or(Refusal::Key)?;
    let signature = signature_bytes(signature)?;
    check_any(&key, &signature, data, false, |_| true)
}

/// The text of the clearsigned `message`, if the key whose packet is `key_packet`, and whose fingerprint is
/// `fingerprint` (40 lowercase hex digits), signed it.
///
/// The text comes back as it was signed: dash-escaping undone, each line's trailing spaces and tabs left out,
/// lines joined by LF, and without the line ending before the signature. Nothing outside the signed text is
/// returned.
pub fn verify_clearsigned(key_packet: &[u8], fingerprint: &str, message: &[u8]) -> Result<String, Refusal> {
    let key = key::pinned(key_packet, fingerprint).ok_or(Refusal::Key)?;
    let message = std::str::from_utf8(message).map_err(|_| Refusal::Signature)?;
    let parts = Clearsigned::parse(message).ok_or(Refusal::Signature)?;
    let signature = dearmor(parts.armor).ok_or(Refusal::Signature)?;
    let takes = |found: &Signature| found.kind == sig::TEXT && parts.allows(found.hash);
    check_any(&key, &signature, &parts.signed, true, takes)?;
    Ok(parts.text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &[u8] = include_bytes!("../../../catalog/src/ubuntu_cd_signing_key.bin");
    const FINGERPRINT: &str = "843938df228d22f7b3742bc0d94aa3f0efe21092";
    const SUMS: &[u8] =
        include_bytes!("../../../../linux/app-core/tests/catalog/releases-ubuntu-26.04-SHA256SUMS");
    const SIGNATURE: &[u8] =
        include_bytes!("../../../../linux/app-core/tests/catalog/releases-ubuntu-26.04-SHA256SUMS.gpg");

    #[test]
    fn ubuntu_s_own_list_and_signature_check_out() {
        assert_eq!(verify(KEY, FINGERPRINT, SUMS, SIGNATURE), Ok(()));
        assert_eq!(verify_detached(KEY, FINGERPRINT, SUMS, SIGNATURE), Ok(()));
    }

    #[test]
    fn a_changed_list_a_changed_signature_or_another_key_is_refused() {
        let mut list = SUMS.to_vec();
        list[0] ^= 1;
        assert_eq!(verify(KEY, FINGERPRINT, &list, SIGNATURE), Err(Refusal::Mismatch));
        let mut signature = SIGNATURE.to_vec();
        signature[0x80] = if signature[0x80] == b'A' { b'B' } else { b'A' };
        assert_eq!(verify(KEY, FINGERPRINT, SUMS, &signature), Err(Refusal::Mismatch));
        assert_eq!(verify(KEY, &"0".repeat(40), SUMS, SIGNATURE), Err(Refusal::Key));
        assert_eq!(verify(&KEY[..100], FINGERPRINT, SUMS, SIGNATURE), Err(Refusal::Key));
        assert_eq!(verify(KEY, FINGERPRINT, SUMS, b""), Err(Refusal::Signature));
        assert_eq!(verify(KEY, FINGERPRINT, SUMS, &SIGNATURE[..100]), Err(Refusal::Signature));
    }

    /// A version 4 Ed25519 key (algorithm 27) and a binary signature by it over `data`, made here with `ring`
    /// as no tool at hand writes that form yet.
    fn ed25519_v4(data: &[u8]) -> (Vec<u8>, String, Vec<u8>) {
        use ring::signature::{Ed25519KeyPair, KeyPair};
        let pair = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let key_packet = [&[4, 0x65, 0x00, 0x00, 0x00, 27][..], pair.public_key().as_ref()].concat();
        let (fingerprint, _) = key::parse(&key_packet).unwrap();
        // Version 4, a binary document, Ed25519, SHA-512, and no subpackets.
        let header = [4, 0x00, 27, 10, 0, 0];
        let trailer = [&header[..], &[4, 0xff, 0, 0, 0, 6]].concat();
        let digest = ring::digest::digest(&ring::digest::SHA512, &[data, &trailer].concat());
        let value = pair.sign(digest.as_ref());
        let body = [&header[..], &[0, 0], &digest.as_ref()[..2], value.as_ref()].concat();
        let packet = [&[0xc2, u8::try_from(body.len()).unwrap()][..], &body].concat();
        (key_packet, fingerprint, packet)
    }

    #[test]
    fn a_version_4_ed25519_key_s_signature_checks_out_whole_and_in_pieces() {
        let data = b"a file that arrives in pieces";
        let (key_packet, fingerprint, signature) = ed25519_v4(data);
        assert_eq!(verify_detached(&key_packet, &fingerprint, data, &signature), Ok(()));
        let mut verifier = Verifier::new(&key_packet, &fingerprint, &signature).unwrap();
        data.chunks(4).for_each(|piece| verifier.update(piece));
        assert_eq!(verifier.finish(), Ok(()));
        assert_eq!(
            verify_detached(&key_packet, &fingerprint, b"another file", &signature),
            Err(Refusal::Mismatch)
        );
    }
}
