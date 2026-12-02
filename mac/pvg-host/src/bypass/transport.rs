// SPDX-License-Identifier: GPL-2.0-or-later
//! Kosmodrom's words on QEMU's socket, beside the ones in `wire` (QEMU's patch 0012 to `pvg-fwd`).
//!
//! - READY's third number says that this process takes Kosmodrom (bit 0). QEMU then gives the guest BAR
//!   4 and four MSI vectors, and sends DOORBELL at once, with the read end of the doorbell's
//!   eventfd (a pipe on macOS) as ancillary data.
//! - SETUP comes when the guest's kernel has written its kernel block's and device page's
//!   addresses into BAR 4 and asked for it. It is not answered.
//! - CLOCK follows each SETUP: the Mac's counter less the guest's virtual counter (hvf's vtimer
//!   offset), for the device page's clock line.
//! - Vector 2 is raised with `wire`'s INTERRUPT, as the device's vectors are.

use crate::wire::MESSAGE_BYTES;

const READY: u32 = 0x82;
const DOORBELL: u32 = 6;
const SETUP: u32 = 7;
const CLOCK: u32 = 8;
/// READY's third number: this process takes Kosmodrom.
const READY_KOSM: u64 = 1;
/// Kosmodrom's MSI vector.
pub const VECTOR: u32 = 2;

/// Where the guest's kernel put its two pages, in guest physical addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setup {
    pub kernel_block: u64,
    pub kernel_block_bytes: u64,
    pub device_page: u64,
}

fn word32(message: &[u8; MESSAGE_BYTES], at: usize) -> u32 {
    u32::from_le_bytes(message[at..at + 4].try_into().expect("four bytes"))
}

fn word64(message: &[u8; MESSAGE_BYTES], at: usize) -> u64 {
    u64::from_le_bytes(message[at..at + 8].try_into().expect("eight bytes"))
}

/// READY, with the Kosmodrom bit when this process takes it.
pub fn ready(device_bytes: u64, mapper_bytes: u64, kosm: bool) -> [u8; MESSAGE_BYTES] {
    let mut bytes = [0; MESSAGE_BYTES];
    bytes[0..4].copy_from_slice(&READY.to_le_bytes());
    bytes[8..16].copy_from_slice(&device_bytes.to_le_bytes());
    bytes[16..24].copy_from_slice(&mapper_bytes.to_le_bytes());
    bytes[24..32].copy_from_slice(&(if kosm { READY_KOSM } else { 0 }).to_le_bytes());
    bytes
}

/// Whether a message is DOORBELL (its file comes with it).
pub fn is_doorbell(message: &[u8; MESSAGE_BYTES]) -> bool {
    word32(message, 0) == DOORBELL
}

/// SETUP's three numbers, or `None` for another message.
pub fn setup(message: &[u8; MESSAGE_BYTES]) -> Option<Setup> {
    (word32(message, 0) == SETUP).then(|| Setup {
        kernel_block: word64(message, 8),
        device_page: word64(message, 16),
        kernel_block_bytes: word64(message, 24),
    })
}

/// CLOCK's number, or `None` for another message.
pub fn clock(message: &[u8; MESSAGE_BYTES]) -> Option<u64> {
    (word32(message, 0) == CLOCK).then(|| word64(message, 8))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_reads_as_qemu_writes_it() {
        let mut message = [0u8; MESSAGE_BYTES];
        message[0..4].copy_from_slice(&SETUP.to_le_bytes());
        message[8..16].copy_from_slice(&0x1_2345_c000u64.to_le_bytes());
        message[16..24].copy_from_slice(&0x1_0000_4000u64.to_le_bytes());
        message[24..32].copy_from_slice(&0x8000u64.to_le_bytes());
        assert_eq!(
            setup(&message),
            Some(Setup {
                kernel_block: 0x1_2345_c000,
                kernel_block_bytes: 0x8000,
                device_page: 0x1_0000_4000
            })
        );
        assert!(!is_doorbell(&message));
        assert_eq!(word64(&ready(1, 2, true), 24), 1);
        assert_eq!(word64(&ready(1, 2, false), 24), 0);
    }
}
