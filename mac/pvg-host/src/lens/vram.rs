// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Metal video-memory sampling and process footprint lookup for host L0 telemetry.

use crate::own::MetalMemoryStats;
use guesthouse_helper_mac::lens_log::LensEvent;

#[derive(Clone, Copy, PartialEq, Eq)]
struct VramSample {
    used_bytes: Option<u64>,
    recommended_max_bytes: Option<u64>,
    footprint_bytes: Option<u64>,
    hostmem_bytes: u64,
}

pub(super) struct VramSampler {
    first_sample: bool,
    last_sample: Option<VramSample>,
}

impl VramSampler {
    pub(super) fn new() -> Self {
        Self { first_sample: true, last_sample: None }
    }

    pub(super) fn sample(
        &mut self,
        was_active: bool,
        hostmem_bytes: u64,
        metal_stats: impl FnOnce() -> Option<MetalMemoryStats>,
        phys_footprint: impl FnOnce() -> Option<u64>,
        mut emit: impl FnMut(LensEvent),
    ) {
        let metal = metal_stats();
        let used_bytes = metal.map(|m| m.current_allocated_bytes);
        let recommended_max_bytes = metal.map(|m| m.recommended_max_working_set_bytes).filter(|&b| b > 0);
        let metal_or_hostmem_changed = self.last_sample.is_none_or(|prev| {
            prev.used_bytes != used_bytes
                || prev.recommended_max_bytes != recommended_max_bytes
                || prev.hostmem_bytes != hostmem_bytes
        });
        if !self.first_sample && !was_active && !metal_or_hostmem_changed {
            return;
        }
        let footprint_bytes = phys_footprint();
        let current = VramSample { used_bytes, recommended_max_bytes, footprint_bytes, hostmem_bytes };
        if self.first_sample || self.last_sample != Some(current) {
            emit(LensEvent::GpuVram {
                used_bytes,
                cap_bytes: None,
                recommended_max_bytes,
                footprint_bytes,
                hostmem_bytes,
            });
            self.last_sample = Some(current);
            self.first_sample = false;
        }
    }
}

pub(super) fn process_phys_footprint() -> Option<u64> {
    // SAFETY: `rusage_info_v2` is a plain C struct; zero-initialization is valid.
    let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is valid writable storage for `RUSAGE_INFO_V2` for our own PID.
    let rc = unsafe {
        libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V2,
            (&raw mut info).cast::<libc::rusage_info_t>(),
        )
    };
    (rc == 0).then_some(info.ri_phys_footprint)
}
