//! A version 4 public key packet: its fingerprint, and the key in the form `ring` checks with.

use ring::digest;

use super::packet::mpi;

/// The Ed25519 curve's object identifier, as a legacy EdDSA key names it.
const ED25519_OID: &[u8] = &[0x2b, 0x06, 0x01, 0x04, 0x01, 0xda, 0x47, 0x0f, 0x01];

/// A public key this can check signatures with.
pub(super) enum Key {
    /// An RSA key (algorithm 1), as DER, with its modulus' length in bytes.
    Rsa { der: Vec<u8>, width: usize },
    /// An Ed25519 key, either the legacy EdDSA form (algorithm 22) or the version 4 Ed25519 one (27), and
    /// the algorithm its signatures name.
    Ed25519 { point: [u8; 32], algorithm: u8 },
}

/// An ASN.1 length.
fn der_length(length: usize) -> Vec<u8> {
    match u8::try_from(length) {
        Ok(short) if short < 0x80 => vec![short],
        _ => {
            let long = u16::try_from(length).unwrap_or(u16::MAX).to_be_bytes();
            vec![0x82, long[0], long[1]]
        }
    }
}

/// An ASN.1 INTEGER holding the unsigned `value`.
fn der_integer(value: &[u8]) -> Vec<u8> {
    let value = strip_zeros(value);
    let pad = value.first().is_some_and(|byte| byte & 0x80 != 0);
    let mut out = vec![0x02];
    out.extend(der_length(value.len() + usize::from(pad)));
    out.extend(pad.then_some(0));
    out.extend(value);
    out
}

fn strip_zeros(value: &[u8]) -> &[u8] {
    let start = value.iter().position(|byte| *byte != 0).unwrap_or(value.len());
    &value[start..]
}

/// The RSA key in a key packet's algorithm-specific part.
fn rsa(rest: &[u8]) -> Option<Key> {
    let (modulus, rest) = mpi(rest)?;
    let (exponent, rest) = mpi(rest)?;
    if !rest.is_empty() {
        return None;
    }
    let body = [der_integer(modulus), der_integer(exponent)].concat();
    let mut der = vec![0x30];
    der.extend(der_length(body.len()));
    der.extend(body);
    Some(Key::Rsa { der, width: strip_zeros(modulus).len() })
}

/// The legacy EdDSA key in a key packet's algorithm-specific part: the curve's identifier, then the point as
/// an MPI with the 0x40 prefix that marks a native point.
fn eddsa_legacy(rest: &[u8]) -> Option<Key> {
    let (&size, rest) = rest.split_first()?;
    let (oid, rest) = rest.split_at_checked(usize::from(size))?;
    if oid != ED25519_OID {
        return None;
    }
    let (point, rest) = mpi(rest)?;
    let [0x40, point @ ..] = point else { return None };
    if !rest.is_empty() {
        return None;
    }
    Some(Key::Ed25519 { point: point.try_into().ok()?, algorithm: 22 })
}

/// The key packet's lowercase hex fingerprint, and its key. The packet may be a primary key's (tag 6) or a
/// subkey's (tag 14): their bodies are alike, and each has its own fingerprint.
pub(super) fn parse(packet: &[u8]) -> Option<(String, Key)> {
    let [4, _, _, _, _, algorithm, rest @ ..] = packet else { return None };
    let key = match algorithm {
        1 => rsa(rest)?,
        22 => eddsa_legacy(rest)?,
        27 => Key::Ed25519 { point: rest.try_into().ok()?, algorithm: 27 },
        _ => return None,
    };
    let mut hashed = vec![0x99];
    hashed.extend(u16::try_from(packet.len()).ok()?.to_be_bytes());
    hashed.extend(packet);
    let sum = digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, &hashed);
    let fingerprint = sum.as_ref().iter().map(|byte| format!("{byte:02x}")).collect();
    Some((fingerprint, key))
}

/// The key in `packet`, if its fingerprint is `fingerprint`.
pub(super) fn pinned(packet: &[u8], fingerprint: &str) -> Option<Key> {
    parse(packet).filter(|(found, _)| found == fingerprint).map(|(_, key)| key)
}
