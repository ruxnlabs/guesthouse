//! The video part of the adapter block: one record for each video engine instance, and their
//! count. The guest's driver offers no hardware decoder and finds no encoder while the count or
//! the record is left zero, and it builds its decode and encode commands for the engine version
//! the record names. Filled in only when the video ring is offered: see [`crate::video`].
//!
//! AMD's kernel driver fills a record from the card's IP discovery table for the video engine
//! (major version at +0, minor at +4, revision at +0x10), and the dword at +8 from a query of its
//! own for that engine. That is from reading the kernel driver; what the query returns isn't known,
//! so +8 gets the host's video firmware version, as the closest thing amdgpu reports. Seen on an
//! R9700 (VCN 5.0.0): with +8 left zero the driver fails to make a Direct3D 12 device and lists no
//! decoder; any value but zero there works. On a Phoenix and a Strix (VCN 4) the guest offered
//! video with +8 zero and the major alone.

use super::bytes::put_dword;
use crate::info::DeviceInfo;

/// The first video engine's record.
const RECORD: usize = 0x366C;
/// Its major version, as IP discovery has it.
const MAJOR: usize = RECORD;
/// The dword AMD's driver fills from its own query: see the module documentation.
const QUERIED: usize = RECORD + 8;
/// How many video engine records there are.
pub const INSTANCES: usize = 0x36EC;
/// What a Radeon 890M's own driver has in the record, VCN 4: the major given to a card that doesn't
/// say its own.
const MAJOR_IF_UNKNOWN: u32 = 4;
/// The guest is told of one instance, as it is given one node for video: amdgpu spreads the work
/// over the card's instances itself (see [`crate::video`]).
const ONE_INSTANCE: u32 = 1;

/// Writes the video records for `info`'s card into `block`.
pub fn fill(block: &mut [u8], info: &DeviceInfo) {
    let major = match info.video_version.0 {
        0 => MAJOR_IF_UNKNOWN,
        major => major,
    };
    put_dword(block, MAJOR, major);
    put_dword(block, QUERIED, info.details.firmware.vcn);
    put_dword(block, INSTANCES, ONE_INSTANCE);
}

/// The places [`fill`] writes, for the block's tests.
#[cfg(test)]
pub const PLACES: [usize; 3] = [MAJOR, QUERIED, INSTANCES];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::info::{CardDetails, Firmware};

    fn dword_at(block: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(block[at..at + 4].try_into().unwrap())
    }

    fn card(version: (u32, u32), vcn_firmware: u32) -> DeviceInfo {
        let firmware = Firmware { vcn: vcn_firmware, ..Firmware::default() };
        DeviceInfo {
            video_version: version,
            details: CardDetails { firmware, ..CardDetails::default() },
            ..DeviceInfo::default()
        }
    }

    #[test]
    fn an_rdna4_card_is_told_vcn_5_its_firmware_and_one_instance() {
        let mut block = vec![0u8; 0x4000];
        fill(&mut block, &card((5, 0), 0x0910_D021));
        assert_eq!(dword_at(&block, 0x366C), 5);
        assert_eq!(dword_at(&block, 0x3670), 0, "the minor stays zero, as it always was");
        assert_eq!(dword_at(&block, 0x3674), 0x0910_D021);
        assert_eq!(dword_at(&block, 0x36EC), 1);
        let written: Vec<usize> =
            (0..block.len()).step_by(4).filter(|&at| dword_at(&block, at) != 0).collect();
        assert_eq!(written, PLACES);
    }

    #[test]
    fn a_vcn_4_apu_is_told_what_its_own_driver_has_and_a_card_that_does_not_say_gets_4() {
        let mut block = vec![0u8; 0x4000];
        fill(&mut block, &card((4, 0), 0x0911_8037));
        assert_eq!((dword_at(&block, 0x366C), dword_at(&block, 0x36EC)), (4, 1));
        fill(&mut block, &card((0, 0), 0));
        assert_eq!((dword_at(&block, 0x366C), dword_at(&block, 0x3674)), (4, 0));
    }
}
