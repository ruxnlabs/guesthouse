//! What the guest is told about the card, from the card's own readings.

use crate::card_name;
use crate::info::DeviceInfo;
use crate::ioctl::AMD_VENDOR;
use guesthouse_backend::{AdapterEngines, AdapterFacts, PciCard};

/// Builds the facts the guest is told from the card's own readings.
///
/// An APU has no memory of its own: its video memory is a carve-out of system RAM, often 512 MiB
/// to 2 GiB, and amdgpu places what doesn't fit there in system RAM through the GART. So an APU
/// offers the carve-out and the GART's reach together, which amdgpu sizes at half of RAM unless
/// told otherwise. That is about what Windows on the same PC gives its integrated card: the
/// carve-out as dedicated memory and half of RAM as shared. Counting the carve-out alone, a 2 GiB
/// one left a guest's game a budget of nothing once the host's share was taken out.
pub(crate) fn facts_from(info: &DeviceInfo) -> AdapterFacts {
    AdapterFacts {
        card: PciCard { vendor: AMD_VENDOR, device: info.device_id, revision: info.pci_revision },
        name: card_name::card_name(info.device_id, info.pci_revision)
            .unwrap_or_else(|| format!("AMD GPU {:#06x}", info.device_id)),
        video_memory: video_memory(info),
        gtt_memory: info.gtt_total,
        bar_size: info.visible_vram_total,
        node_count: info.engines.count(),
        engines: AdapterEngines {
            graphics: info.engines.graphics,
            compute: info.engines.compute,
            copy: info.engines.dma,
            video: info.engines.video,
        },
        guest_driver_version: 0,
    }
}

/// The video memory the guest is offered: a card's own, or an APU's carve-out and GART together.
fn video_memory(info: &DeviceInfo) -> u64 {
    if info.is_apu { info.vram_total.saturating_add(info.gtt_total) } else { info.vram_total }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn a_card_with_its_own_memory_offers_that() {
        // A discrete card's GART reaches half of RAM too, which is not the card's.
        let card = DeviceInfo { vram_total: 16 * GIB, gtt_total: 46 * GIB, ..DeviceInfo::default() };
        assert_eq!(facts_from(&card).video_memory, 16 * GIB);
    }

    #[test]
    fn an_apu_offers_its_carve_out_and_what_the_gart_reaches() {
        // As amdgpu reads a Radeon 610M on a PC with 91 GiB of RAM.
        let apu = DeviceInfo {
            is_apu: true,
            vram_total: 2_147_483_648,
            visible_vram_total: 2_147_483_648,
            gtt_total: 49_082_294_272,
            ..DeviceInfo::default()
        };
        let facts = facts_from(&apu);
        assert_eq!(facts.video_memory, 2_147_483_648 + 49_082_294_272);
        assert_eq!((facts.gtt_memory, facts.bar_size), (49_082_294_272, 2_147_483_648));
    }
}
