//! Resolves a host GPU choice for Guesthouse's own VMM and converts it into the types that
//! `guesthouse-gpupv`'s starter expects.

use crate::native_vmm::{GpuCard, GpuVendor};
use crate::settings::GpuChoice;
use crate::windows::chosen_card;
use guesthouse_gpupv::{Place, Vendor, Which, pipe::Kernel};
use guesthouse_hcs::gpu::Card;

/// Result of resolving a host [`GpuChoice`] for Guesthouse's own VMM.
#[derive(Default)]
pub(super) struct Resolved {
    pub(super) card: Option<Card>,
    pub(super) gpu_card: Option<GpuCard>,
    pub(super) no_gpu_card: Option<String>,
}

/// Resolves `choice` into the host [`Card`] (for driver copy and encoder selection), the
/// [`GpuCard`] descriptor for the VMM CLI (when supported), or a refusal message explaining why
/// Guesthouse's own VMM cannot use that card.
pub(super) fn resolve(choice: &GpuChoice) -> Result<Resolved, String> {
    if *choice == GpuChoice::None {
        return Ok(Resolved::default());
    }
    let Some(card) = chosen_card(choice)? else {
        return Ok(Resolved::default());
    };
    let vendor_id = card.vendor_id();
    let Some(vendor) = vendor_id.and_then(GpuVendor::from_pci_vendor) else {
        let why = match vendor_id {
            Some(id) => {
                format!("{} (PCI vendor {id:#06x}) isn't supported on Guesthouse's own VMM yet", card.name)
            }
            None => format!("{} has no PCI vendor ID for Guesthouse's own VMM", card.name),
        };
        return Ok(Resolved { card: Some(card), gpu_card: None, no_gpu_card: Some(why) });
    };
    if card.driver_folder.is_none() {
        let why = format!("the driver folder of {} couldn't be found", card.name);
        return Ok(Resolved { card: Some(card), gpu_card: None, no_gpu_card: Some(why) });
    }
    let gpu = GpuCard { vendor, at: card.pci_bdf };
    Ok(Resolved { card: Some(card), gpu_card: Some(gpu), no_gpu_card: None })
}

/// Converts a [`GpuCard`] to the [`Which`] descriptor sent to `guesthouse-gpupv`'s starter.
pub(super) fn to_which(card: GpuCard) -> Which {
    let vendor = match card.vendor {
        GpuVendor::Amd => Vendor::Amd,
        GpuVendor::Nvidia => Vendor::Nvidia,
        GpuVendor::Intel => Vendor::Intel,
    };
    let at = card.at.map(|(bus, device, function)| Place {
        bus: u32::from(bus),
        device: u32::from(device),
        function: u32::from(function),
    });
    Which { kernel: Kernel::Windows, vendor, at }
}
