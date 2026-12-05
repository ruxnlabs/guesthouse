//! The framing around OpenPGP data: ASCII armor, packets and the numbers inside them.

/// A big-endian 16-bit count.
pub(super) fn be16(bytes: &[u8]) -> Option<usize> {
    Some(usize::from(u16::from_be_bytes(bytes.get(..2)?.try_into().ok()?)))
}

/// A multi-precision integer: a bit count, then the bytes it takes.
pub(super) fn mpi(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let size = be16(bytes)?.div_ceil(8);
    let value = bytes.get(2..2 + size)?;
    Some((value, &bytes[2 + size..]))
}

/// Whether `bytes` begin as ASCII armor does, rather than as a binary packet.
pub(super) fn is_armored(bytes: &[u8]) -> bool {
    bytes.trim_ascii_start().starts_with(b"-----BEGIN")
}

/// The bytes inside an ASCII-armored signature: its base64 lines, without the header lines and the
/// checksum line.
pub(super) fn dearmor(text: &str) -> Option<Vec<u8>> {
    let mut lines = text.lines();
    if lines.next()?.trim() != "-----BEGIN PGP SIGNATURE-----" {
        return None;
    }
    let mut out = Vec::new();
    let (mut bits, mut have) = (0u32, 0u32);
    let mut in_body = false;
    for line in lines {
        let line = line.trim();
        if line.starts_with("-----END") {
            return Some(out);
        }
        if !in_body {
            in_body = line.is_empty();
            continue;
        }
        if line.starts_with('=') {
            continue;
        }
        for byte in line.bytes().take_while(|byte| *byte != b'=') {
            let value = match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return None,
            };
            bits = bits << 6 | u32::from(value);
            have += 6;
            if have >= 8 {
                have -= 8;
                out.push((bits >> have) as u8);
                bits &= (1 << have) - 1;
            }
        }
    }
    None
}

/// A big-endian count `width` bytes wide at the start of `bytes`, and what follows it.
fn count(bytes: &[u8], width: usize) -> Option<(usize, &[u8])> {
    let size = bytes.get(..width)?;
    Some((size.iter().fold(0, |all, byte| all << 8 | usize::from(*byte)), &bytes[width..]))
}

/// The bodies of the packets in `bytes` whose tag is `wanted`. A packet cut short, or one of indeterminate or
/// partial length, ends the list.
pub(super) fn packets(mut bytes: &[u8], wanted: u8) -> Vec<&[u8]> {
    let mut found = Vec::new();
    while let Some((&tag, rest)) = bytes.split_first() {
        let header = if tag & 0x40 != 0 {
            match rest.split_first() {
                Some((&first @ 0..=191, more)) => Some((usize::from(first), more)),
                Some((&first @ 192..=223, more)) => count(more, 1)
                    .map(|(second, more)| (((usize::from(first) - 192) << 8) + second + 192, more)),
                Some((255, more)) => count(more, 4),
                _ => None,
            }
            .map(|(length, rest)| (tag & 0x3f, length, rest))
        } else {
            match tag & 3 {
                3 => None,
                width => count(rest, 1 << width),
            }
            .map(|(length, rest)| ((tag >> 2) & 0xf, length, rest))
        };
        let Some((kind, length, rest)) = header else { break };
        let Some(body) = rest.get(..length) else { break };
        if kind == wanted {
            found.push(body);
        }
        bytes = &rest[length..];
    }
    found
}
