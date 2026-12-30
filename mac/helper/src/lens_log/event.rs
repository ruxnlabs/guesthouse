// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What the Mac host's event log says, and each event's `kind` and `data` in it.

use super::now_ns;
use guesthouse_lens_l0::{PRESENT_KIND, escape_json};

/// Real, schema-conformant V1 host GPU and VM lifecycle events observed on macOS.
///
/// Every numeric payload is an integer or boolean, guaranteeing valid JSON without `NaN` or
/// `Infinity` and without V1-prohibited `possible_causes` heuristics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LensEvent {
    GpuPresent {
        seq: u64,
        /// Host monotonic clock in nanoseconds (`CLOCK_MONOTONIC_RAW`), captured at completion.
        present_time: u64,
        slot: Option<u32>,
        width: u32,
        height: u32,
        zero_copy: bool,
        /// Measured Metal GPU execution time in nanoseconds, or `None` when not GPU-measured.
        gpu_ns: Option<u64>,
    },
    GpuVram {
        /// Metal device `currentAllocatedSize`, or `None` when no Metal device is available.
        used_bytes: Option<u64>,
        /// Enforced VM VRAM cap in bytes, or `None` when no hard VM limit is enforced.
        cap_bytes: Option<u64>,
        /// Metal `recommendedMaxWorkingSetSize` advisory value, distinct from an enforced cap.
        recommended_max_bytes: Option<u64>,
        footprint_bytes: Option<u64>,
        hostmem_bytes: u64,
    },
    /// Emitted only when an actual enforced VRAM cap is exceeded (`used + wanted > cap`).
    VramCapExceeded {
        wanted_bytes: u64,
        used_bytes: u64,
        cap_bytes: u64,
    },
    GpuFault {
        space: Option<u64>,
        stopped: bool,
        reason: &'static str,
        code: Option<i64>,
    },
    GpuQueueStall {
        /// Guest context index when context-scoped, or `None` for host-wide export queues.
        space: Option<u64>,
        /// Queue index when known, or `None` when unavailable at the protocol boundary.
        queue: Option<u32>,
        /// Fence/sequence value when known, or `None` when unavailable.
        fence_value: Option<u64>,
        reason: &'static str,
        slot: Option<u32>,
        timeout_ms: Option<u64>,
    },
    VmPaused,
    VmResumed {
        /// Sleep-inclusive paused duration in milliseconds, or `None` when start time is unknown.
        paused_ms: Option<u64>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StampedEvent {
    pub ts_ns: u64,
    pub event: LensEvent,
}

impl StampedEvent {
    pub fn now(event: LensEvent) -> Self {
        Self { ts_ns: now_ns(), event }
    }
}

fn opt_u64(value: Option<u64>) -> String {
    value.map_or_else(|| "null".to_owned(), |v| v.to_string())
}

pub(super) fn format_event(event: LensEvent) -> (&'static str, String) {
    match event {
        LensEvent::GpuPresent { seq, present_time, slot, width, height, zero_copy, gpu_ns } => {
            let slot_json = slot.map_or_else(|| "null".to_owned(), |s| s.to_string());
            let gpu_ns_json = opt_u64(gpu_ns);
            (
                PRESENT_KIND,
                format!(
                    "{{\"layer\":\"frame_done\",\"seq\":{seq},\"present_time\":{present_time},\
                     \"slot\":{slot_json},\"width\":{width},\"height\":{height},\
                     \"zero_copy\":{zero_copy},\"gpu_ns\":{gpu_ns_json}}}"
                ),
            )
        }
        LensEvent::GpuVram {
            used_bytes,
            cap_bytes,
            recommended_max_bytes,
            footprint_bytes,
            hostmem_bytes,
        } => {
            let used_json = opt_u64(used_bytes);
            let cap_json = opt_u64(cap_bytes);
            let rec_json = opt_u64(recommended_max_bytes);
            let fp_json = opt_u64(footprint_bytes);
            (
                "gpu.vram",
                format!(
                    "{{\"used_bytes\":{used_json},\"cap_bytes\":{cap_json},\
                     \"recommended_max_bytes\":{rec_json},\"footprint_bytes\":{fp_json},\
                     \"hostmem_bytes\":{hostmem_bytes}}}"
                ),
            )
        }
        LensEvent::VramCapExceeded { wanted_bytes, used_bytes, cap_bytes } => (
            "gpu.vram",
            format!(
                "{{\"cap_exceeded\":true,\"wanted_bytes\":{wanted_bytes},\
                 \"used_bytes\":{used_bytes},\"cap_bytes\":{cap_bytes}}}"
            ),
        ),
        LensEvent::GpuFault { space, stopped, reason, code } => {
            let space_json = opt_u64(space);
            let reason_esc = escape_json(reason);
            let data = match code {
                Some(c) => {
                    format!(
                        "{{\"space\":{space_json},\"stopped\":{stopped},\"reason\":\"{reason_esc}\",\"code\":{c}}}"
                    )
                }
                None => {
                    format!("{{\"space\":{space_json},\"stopped\":{stopped},\"reason\":\"{reason_esc}\"}}")
                }
            };
            ("gpu.fault", data)
        }
        LensEvent::GpuQueueStall { space, queue, fence_value, reason, slot, timeout_ms } => {
            let queue_json = queue.map_or_else(|| "null".to_owned(), |q| q.to_string());
            let fence_json = opt_u64(fence_value);
            let reason_esc = escape_json(reason);
            let mut data =
                format!("{{\"queue\":{queue_json},\"fence_value\":{fence_json},\"reason\":\"{reason_esc}\"");
            if let Some(id) = space {
                use std::fmt::Write as _;
                let _ = write!(&mut data, ",\"space\":{id}");
            }
            if let Some(s) = slot {
                use std::fmt::Write as _;
                let _ = write!(&mut data, ",\"slot\":{s}");
            }
            if let Some(ms) = timeout_ms {
                use std::fmt::Write as _;
                let _ = write!(&mut data, ",\"timeout_ms\":{ms}");
            }
            data.push('}');
            ("gpu.queue_stall", data)
        }
        LensEvent::VmPaused => ("vm.pause", "{\"state\":\"paused\"}".to_owned()),
        LensEvent::VmResumed { paused_ms } => {
            let paused_json = opt_u64(paused_ms);
            ("vm.pause", format!("{{\"state\":\"resumed\",\"paused_ms\":{paused_json}}}"))
        }
    }
}
