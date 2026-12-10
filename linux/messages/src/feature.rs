//! Whether a feature of the guest's graphics kernel is on, asked of the host.

use crate::wire::{Malformed, put_u32, u32_at};
use crate::{HEADER_SIZE, Status};

/// The first of the guest kernel's own features. With it on, Windows counts an adapter's engines,
/// and Task Manager lists an adapter only when it can count them.
pub const STATISTICS_EXTENSIONS: u32 = 0x1000_0000;

const SUPPORTED: u32 = 1;
const GLOBAL: u32 = 1 << 4;
const ENABLED: u32 = 1;
const KNOWN: u32 = 1 << 1;

/// The feature the guest asks about.
pub fn asked(message: &[u8]) -> Result<u32, Malformed> {
    u32_at(message, HEADER_SIZE)
}

/// A status, the feature's description (its lowest and highest version, then what kind it is, 16
/// bits each) and the answer (its version, then whether it is on, 16 bits each), padded to 16
/// bytes. A feature this host doesn't describe is answered with zeros, which the guest reads as
/// not known, as it does of every feature when it doesn't ask.
pub fn answer(feature: u32, out: &mut Vec<u8>) {
    put_u32(out, Status::SUCCESS.0);
    if feature == STATISTICS_EXTENSIONS {
        put_u32(out, 1 | 1 << 16);
        put_u32(out, (SUPPORTED | GLOBAL) | 1 << 16);
        put_u32(out, ENABLED | KNOWN);
    } else {
        put_u32(out, 0);
        put_u32(out, 0);
        put_u32(out, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::u32_at;

    #[test]
    fn only_the_statistics_extensions_are_on() {
        let mut out = Vec::new();
        answer(STATISTICS_EXTENSIONS, &mut out);
        assert_eq!(out.len(), 16);
        assert_eq!(u32_at(&out, 0), Ok(0));
        assert_eq!(u32_at(&out, 8), Ok(0x0001_0011));
        assert_eq!(u32_at(&out, 12), Ok(3));
        let mut other = Vec::new();
        answer(STATISTICS_EXTENSIONS + 1, &mut other);
        assert_eq!(other, [0; 16]);
    }
}
