// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What the Mac host's event log says, and each event's `kind` and `data` in it.

use super::now_ns;
use guesthouse_lens_l0::{PRESENT_KIND, escape_json, format_tenths_ms};

/// Real, schema-conformant V1 host GPU and VM lifecycle events observed on macOS.
///
/// Every numeric payload is an integer, a boolean or a fixed-1-decimal of one, guaranteeing valid JSON
/// without `NaN` or `Infinity` and without V1-prohibited `possible_causes` heuristics.
#[derive(Debug, Clone, PartialEq, Eq)]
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
    /// Metal refused a pipeline of the guest's, so its draws are left out. The guest hears nothing of it.
    GpuPipelineRefused {
        /// The pipeline's kind, such as `render`, `mesh` or `compute`, or `library` for a library they are made of.
        what: String,
        /// Metal's reason.
        detail: String,
    },
    /// What became of the guest's pipelines since the graphics helper started.
    GpuPipelines(PipelineCounts),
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

/// Counts that only go up as long as one graphics helper runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PipelineCounts {
    pub queued: u64,
    pub built: u64,
    pub refused: u64,
    /// Libraries, which the pipelines are made of, that Metal refused.
    pub libraries_refused: u64,
    /// Those of them that an archive of an earlier run had.
    pub archive_hits: u64,
    /// How long all builds took together, and the longest one.
    pub build_ns: u64,
    pub build_max_ns: u64,
    /// How often the guest's work had to wait for a build, for how long in all, and at most.
    pub waits: u64,
    pub wait_ns: u64,
    pub wait_max_ns: u64,
    /// How long it took to open the archives.
    pub archive_open_ns: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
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
        LensEvent::GpuPipelineRefused { what, detail } => (
            "gpu.fault",
            format!(
                "{{\"space\":null,\"stopped\":false,\"reason\":\"kosm_pipeline_refused\",\
                 \"what\":\"{}\",\"detail\":\"{}\"}}",
                escape_json(&what),
                escape_json(&detail)
            ),
        ),
        LensEvent::GpuPipelines(counts) => (
            "gpu.pipelines",
            format!(
                "{{\"queued\":{},\"built\":{},\"refused\":{},\"libraries_refused\":{},\"archive_hits\":{},\"build_ms\":{},\
                 \"build_max_ms\":{},\"waits\":{},\"wait_ms\":{},\"wait_max_ms\":{},\"archive_open_ms\":{}}}",
                counts.queued,
                counts.built,
                counts.refused,
                counts.libraries_refused,
                counts.archive_hits,
                format_tenths_ms(counts.build_ns),
                format_tenths_ms(counts.build_max_ns),
                counts.waits,
                format_tenths_ms(counts.wait_ns),
                format_tenths_ms(counts.wait_max_ns),
                format_tenths_ms(counts.archive_open_ns),
            ),
        ),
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
