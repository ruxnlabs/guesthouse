//! Whether the guest is told that the kernel runs work for the graphics and the compute engine as
//! one piece. AMD's Windows driver offers task shaders, and with them mesh shaders, only when told
//! so, and a task shader draw then arrives as such a pair: see `submit::submit_with_compute`.
//!
//! The pair needs amdgpu's gang submit, and firmware that runs a task shader's dispatch. The firmware
//! limits are the ones AMD's public Linux driver goes by. Drawn here on a GFX12 card (task and mesh)
//! and a GFX10.3 APU (mesh alone); the other rows are as read.

use crate::info::DeviceInfo;

/// amdgpu takes a gang submit from this version on.
const GANG_SUBMIT_FROM: (u32, u32) = (3, 49);
/// The first graphics block with mesh shaders.
const MESH_SHADERS_FROM: (u32, u32) = (10, 3);

// amdgpu's family numbers for the parts with a firmware limit.
/// RX 5000 and RX 6000 cards. Only the RX 6000 ones are GFX10.3.
const FAMILY_NAVI: u32 = 143;
/// RX 7000 cards.
const FAMILY_NAVI_3X: u32 = 145;
/// Ryzen 6000 APUs (Rembrandt).
const FAMILY_REMBRANDT: u32 = 146;

const NAVI_2X_PFP_FROM: u32 = 95;
const NAVI_3X_PFP_FROM: u32 = 1549;
const REMBRANDT_ME_FEATURE_FROM: u32 = 42;

/// Whether this card and kernel run a task shader draw, so the guest may be offered them.
pub fn offered(info: &DeviceInfo) -> bool {
    let firmware = &info.details.firmware;
    let firmware_runs_them = match info.family {
        FAMILY_NAVI => firmware.pfp >= NAVI_2X_PFP_FROM,
        FAMILY_NAVI_3X => firmware.pfp >= NAVI_3X_PFP_FROM,
        FAMILY_REMBRANDT => firmware.me_feature >= REMBRANDT_ME_FEATURE_FROM,
        _ => true,
    };
    info.engines.graphics
        && info.engines.compute
        && info.details.gfx_version >= MESH_SHADERS_FROM
        && info.driver_version >= GANG_SUBMIT_FROM
        && firmware_runs_them
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::info::{CardDetails, EngineSet, Firmware};

    fn card(family: u32, gfx_version: (u32, u32), firmware: Firmware) -> DeviceInfo {
        DeviceInfo {
            family,
            driver_version: (3, 64),
            engines: EngineSet { graphics: true, compute: true, dma: true, video: false },
            details: CardDetails { gfx_version, firmware, ..CardDetails::default() },
            ..DeviceInfo::default()
        }
    }

    #[test]
    fn a_gfx12_card_on_a_kernel_with_gang_submit_is_offered_them() {
        assert!(offered(&card(152, (12, 0), Firmware::default())));
    }

    #[test]
    fn a_kernel_without_gang_submit_is_not() {
        let mut info = card(152, (12, 0), Firmware::default());
        info.driver_version = (3, 48);
        assert!(!offered(&info));
        info.driver_version = (0, 0);
        assert!(!offered(&info));
    }

    #[test]
    fn a_card_before_gfx10_3_is_not() {
        assert!(!offered(&card(FAMILY_NAVI, (10, 1), Firmware { pfp: 200, ..Firmware::default() })));
    }

    #[test]
    fn a_card_without_a_compute_ring_is_not() {
        let mut info = card(152, (12, 0), Firmware::default());
        info.engines.compute = false;
        assert!(!offered(&info));
    }

    #[test]
    fn firmware_under_its_family_limit_is_not() {
        let pfp = |pfp| Firmware { pfp, ..Firmware::default() };
        let me_feature = |me_feature| Firmware { me_feature, ..Firmware::default() };
        assert!(!offered(&card(FAMILY_NAVI, (10, 3), pfp(94))));
        assert!(offered(&card(FAMILY_NAVI, (10, 3), pfp(95))));
        assert!(!offered(&card(FAMILY_NAVI_3X, (11, 0), pfp(1548))));
        assert!(offered(&card(FAMILY_NAVI_3X, (11, 0), pfp(1549))));
        assert!(!offered(&card(FAMILY_REMBRANDT, (10, 3), me_feature(41))));
        assert!(offered(&card(FAMILY_REMBRANDT, (10, 3), me_feature(42))));
    }

    #[test]
    fn an_apu_with_no_limit_of_its_own_is_offered_them() {
        assert!(offered(&card(151, (10, 3), me_feature_38())));
    }

    fn me_feature_38() -> Firmware {
        Firmware { me_feature: 38, pfp: 18, ..Firmware::default() }
    }
}
