//! What a run comes to: its events, and the digest that says the most important of them in a few words.

use super::crash::{
    build_crash_event_data, format_exception_code, format_exception_hex, is_windows_crash_exit_code,
};
use super::etw_kosm::{KOSM_REGIONS_EVENT_KIND, KosmRegionsReport};
use super::etw_parse::EtwDropStats;
use super::etw_render::FrameWay;
use guesthouse_guest_exec::{ClockSync, ExecError, ExecResultPayload, LensResult};
use guesthouse_lens_capture::{
    DigestInput, FrameProfileReport, VramSummary, build_digest, is_system_frame, make_v1_event, pack_events,
};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};

/// The kind of the event that says what is missing from a run's data, and why.
pub const STATUS_KIND: &str = "lens.status";

/// What the events say they come from. The host puts the VM's name in its place.
pub const VM_LABEL: &str = "windows-guest";

static NEXT_RUN_SEQ: AtomicU64 = AtomicU64::new(1);
static NEXT_EVENT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Generates a filesystem-safe, unique Lens run identifier (`r-<pid>-<seq>`).
pub fn make_run_id() -> String {
    let seq = NEXT_RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("r-{}-{seq}", std::process::id())
}

/// Generates a V1-canonical guest Lens event identifier (`g<pid>-<seq>`).
pub fn make_event_id() -> String {
    let seq = NEXT_EVENT_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("g{}-{seq}", std::process::id())
}

#[derive(Debug, Clone)]
pub struct HangReport {
    pub event_id: String,
    pub ts_ns: u64,
    pub threads: u32,
    pub own_frame: Option<String>,
    pub pid: Option<u32>,
    pub proc_name: Option<String>,
    pub event_data: Value,
}

#[derive(Debug, Clone)]
pub struct CrashReport {
    pub event_id: String,
    pub ts_ns: u64,
    pub exception: String,
    pub own_frame: Option<String>,
    pub pid: Option<u32>,
    pub proc_name: Option<String>,
    pub event_data: Value,
}

/// What is missing from a run's data.
#[derive(Debug, Clone, Copy, Default)]
pub struct Missing<'a> {
    /// In words, each with the reason.
    pub notes: &'a [&'a str],
    /// Nothing or not all of the run was captured, so it can't be said to have been quiet.
    pub is_blind: bool,
}

/// A short pause while taking stacks can interrupt a running game.
const DREW_LATELY_MS: u64 = 500;

/// Whether the command still drew when its time was up.
fn drew_to_the_end(frames: &FrameProfileReport, clock: &ClockSync) -> bool {
    frames.last_present_qpc.is_some_and(|last| {
        let ticks = u128::from(clock.qpc_end.saturating_sub(last));
        (clock.qpc_start..=clock.qpc_end).contains(&last)
            && clock.qpc_freq > 0
            && ticks * 1000 <= u128::from(DREW_LATELY_MS) * u128::from(clock.qpc_freq)
    })
}

/// Portable finalizer that builds `lens_digest` (`<= 600` B), packs `lens_events` (`<= 49_152` B),
/// and attaches `clock_sync` + `lens_events_dropped` (including ETW session/raw-cap drops) to `result`.
#[allow(clippy::too_many_arguments)]
pub fn finalize_result(
    run_id: &str,
    vm_label: &str,
    slow_frame_ms: f64,
    clock_sync: ClockSync,
    frame_report: &FrameProfileReport,
    vram_summary: Option<&VramSummary>,
    hang_report: Option<&HangReport>,
    crash_report: Option<&CrashReport>,
    etw_drops: EtwDropStats,
    missing: Missing<'_>,
    result: &mut ExecResultPayload,
) {
    finalize_capture(
        run_id,
        vm_label,
        slow_frame_ms,
        clock_sync,
        frame_report,
        vram_summary,
        Graphics::default(),
        hang_report,
        crash_report,
        etw_drops,
        missing,
        result,
    );
}

#[derive(Default)]
pub struct Graphics<'a> {
    pub kosm_regions: Option<&'a KosmRegionsReport>,
    pub faults: super::etw_render::Faults,
    pub ways: Vec<FrameWay>,
    pub counter_error_ns: Option<[u64; 2]>,
    pub drain_timing: Option<&'a str>,
}

// Keep a frame and its readers together, including on the last thinning
// for the wire. Packing them independently could leave a reader with no
// matching frame. The other events have first claim on the guest's budget.
fn add_frame_events(events: &mut Vec<Value>, ways: &[FrameWay], clock: &ClockSync, vm: &str) -> u32 {
    use guesthouse_lens_capture::{MAX_EVENT_LINE_BYTES, MAX_LENS_EVENTS_BYTES};

    if ways.is_empty() {
        return 0;
    }
    let used = serde_json::to_vec(events).map_or(MAX_LENS_EVENTS_BYTES, |b| b.len());
    let limit = MAX_LENS_EVENTS_BYTES.saturating_sub(used).min(16 * 1024);
    let mut stride = 1;
    let mut slowest = super::etw_render::SLOWEST;
    let mut readers = 4;
    'fit: loop {
        let mut frames = Vec::new();
        let mut reads = Vec::new();
        let mut ordinal = 0usize;
        for (i, way) in ways.iter().enumerate() {
            let even = way.sampled && ordinal.is_multiple_of(stride);
            ordinal += usize::from(way.sampled);
            if even || way.slow_rank <= slowest || i == 0 || i + 1 == ways.len() {
                frames.push((way.row[2], way.row));
                reads.extend(way.reads.iter().take(readers).map(|r| (r.qpc, r.row)));
            }
        }
        reads.sort_unstable_by_key(|r| r.0);
        let mut seen = std::collections::HashSet::new();
        reads.retain(|(_, row)| seen.insert(*row));
        let mut sample = Vec::new();
        // Include both array brackets and the separators between events.
        let mut bytes = 1;
        for (kind, group) in [("frame.way", &frames), ("frame.read", &reads)] {
            for chunk in group.chunks(30) {
                let ts = super::clock::qpc_to_unix_ns(chunk[0].0, clock);
                let rows: Vec<_> = chunk.iter().map(|r| &r.1).collect();
                let event = make_v1_event(
                    make_event_id(),
                    ts,
                    Some(ts),
                    "guest",
                    vm,
                    kind,
                    None,
                    None,
                    json!({"rows":rows}),
                );
                let len = serde_json::to_vec(&event).map_or(MAX_EVENT_LINE_BYTES + 1, |b| b.len());
                bytes += len + 1;
                if len > MAX_EVENT_LINE_BYTES || bytes > limit {
                    // Protect each process's eight longest intervals through
                    // every sampling pass. If these alone exceed the budget,
                    // trim repeated composition first, then reduce ranks fairly.
                    if stride < ordinal {
                        stride *= 2;
                    } else if readers > 1 {
                        readers /= 2;
                    } else if slowest > 0 {
                        slowest -= 1;
                    } else {
                        return (frames.len().div_ceil(30) + reads.len().div_ceil(30)) as u32;
                    }
                    continue 'fit;
                }
                sample.push(event);
            }
        }
        events.extend(sample);
        return 0;
    }
}

/// Like [`finalize_result`], additionally emitting a separate `vram.kosm_regions` event when
/// Kosmodrom kernel-region ETW events or adapter-wide `KOSM_INFO` counters were observed.
/// `vram.alloc` remains DxgKrnl-only.
#[allow(clippy::too_many_arguments)]
pub fn finalize_capture(
    run_id: &str,
    vm_label: &str,
    slow_frame_ms: f64,
    clock_sync: ClockSync,
    frame_report: &FrameProfileReport,
    vram_summary: Option<&VramSummary>,
    graphics: Graphics<'_>,
    hang_report: Option<&HangReport>,
    crash_report: Option<&CrashReport>,
    etw_drops: EtwDropStats,
    missing: Missing<'_>,
    result: &mut ExecResultPayload,
) {
    let mut events = Vec::new();
    let mut primary_id = None;
    let mut exception = None;
    let mut own_frame = None;
    let mut threads = None;

    let crash_detected = crash_report.is_some() || result.exit_code.is_some_and(is_windows_crash_exit_code);
    if let Some(crash) = crash_report {
        primary_id = Some(crash.event_id.clone());
        exception = Some(crash.exception.clone());
        own_frame = crash.own_frame.clone();
        events.push(make_v1_event(
            crash.event_id.clone(),
            crash.ts_ns,
            Some(crash.ts_ns),
            "guest",
            vm_label,
            "crash.dump",
            crash.pid,
            crash.proc_name.as_deref(),
            crash.event_data.clone(),
        ));
    } else if let Some(code) = result.exit_code.filter(|&c| is_windows_crash_exit_code(c)) {
        let id = make_event_id();
        let exc = format_exception_code(code);
        let exc_hex = format_exception_hex(code);
        primary_id = Some(id.clone());
        exception = Some(exc.clone());
        events.push(make_v1_event(
            id,
            clock_sync.guest_end_ns,
            Some(clock_sync.guest_end_ns),
            "guest",
            vm_label,
            "crash.dump",
            None,
            None,
            build_crash_event_data(code, &exc, &exc_hex, None, None, &[]),
        ));
    }

    // A game can keep drawing while its logic hangs. This looks just like
    // a game running until timeout, so still point to the stacks when
    // there is no other finding.
    let timed_out = result.error == Some(ExecError::Timeout);
    let hang_detected = timed_out && !drew_to_the_end(frame_report, &clock_sync);
    if let Some(hang) = hang_report {
        if hang_detected {
            primary_id.get_or_insert_with(|| hang.event_id.clone());
            own_frame = own_frame.or_else(|| hang.own_frame.clone());
            threads = Some(hang.threads);
        }
        events.push(make_v1_event(
            hang.event_id.clone(),
            hang.ts_ns,
            Some(hang.ts_ns),
            "guest",
            vm_label,
            "hang.stacks",
            hang.pid,
            hang.proc_name.as_deref(),
            hang.event_data.clone(),
        ));
    }

    const HIGH_VRAM_PEAK_BYTES: u64 = 256 * 1024 * 1024;
    let vram_cap = vram_summary.is_some_and(|v| v.cap_exceeded);

    let mut faults = 0u64;
    let mut kinds: Vec<_> = graphics.faults.0.into_iter().collect();
    kinds.sort_by_key(|(_, f)| f.first_qpc);
    for (what, fault) in kinds {
        // Creation can be a capability probe, and a generic error can be recovered.
        let missing_work =
            matches!(what, "left_out" | "stand_in" | "device_lost" | "pipeline_failed" | "unsupported");
        let effect = if missing_work { "missing" } else { "unclear" };
        if missing_work {
            faults = faults.saturating_add(fault.count);
        }
        let ts = super::clock::qpc_to_unix_ns(fault.first_qpc, &clock_sync);
        let id = make_event_id();
        if missing_work && !vram_cap && !hang_detected {
            primary_id.get_or_insert_with(|| id.clone());
        }
        events.push(make_v1_event(
            id,
            ts,
            Some(ts),
            "guest",
            vm_label,
            "render.fault",
            Some(fault.pid),
            None,
            json!({"what": what, "effect": effect, "count": fault.count, "first_ts_ns": ts, "detail": fault.detail}),
        ));
    }
    let frame_stall = frame_report.frames.as_ref().is_some_and(|f| f.spikes > 0);
    if frame_report.frames.is_some() || !frame_report.hotspots.is_empty() || frame_report.presents_dropped > 0
    {
        let id = make_event_id();
        if primary_id.is_none() && frame_stall && !vram_cap && !hang_detected {
            primary_id = Some(id.clone());
        }
        // Without frames the hotspots are where the whole run spent its time, which explains no crash or hang.
        if own_frame.is_none() && !vram_cap && faults == 0 && frame_report.frames.is_some() {
            own_frame = frame_report
                .hotspots
                .iter()
                .find(|h| !is_system_frame(&h.frame) && h.frame != "<unknown>")
                .map(|h| h.frame.clone());
        }
        let mut data = frame_report.to_event_data(slow_frame_ms);
        if etw_drops.total() > 0
            && let Some(obj) = data.as_object_mut()
        {
            // What Windows lost, and apart from that what came and went over the most that a run keeps.
            obj.insert("events_lost".into(), json!(etw_drops.etw_events_lost));
            obj.insert("dropped_buffers".into(), json!(etw_drops.etw_buffers_lost));
            obj.insert("cap_drops".into(), json!(etw_drops.raw_cap_drops));
        }
        events.push(make_v1_event(
            id,
            clock_sync.guest_end_ns,
            Some(clock_sync.guest_end_ns),
            "guest",
            vm_label,
            "frame.profile",
            None,
            None,
            data,
        ));
    }

    for window in &frame_report.times {
        let ts = super::clock::qpc_to_unix_ns(window.from_qpc, &clock_sync);
        events.push(make_v1_event(
            make_event_id(),
            ts,
            Some(ts),
            "guest",
            vm_label,
            "frame.times",
            Some(window.pid),
            None,
            json!(window),
        ));
    }
    let mut vram_notable = false;
    if let Some(vram) = vram_summary
        && (vram.peak_bytes > 0 || vram.total_allocs > 0 || vram.live_bytes > 0)
    {
        let id = make_event_id();
        let vram_significant = vram.peak_bytes >= HIGH_VRAM_PEAK_BYTES || vram.cap_exceeded;
        if primary_id.is_none() && vram_significant && (!hang_detected || vram_cap) {
            primary_id = Some(id.clone());
            vram_notable = true;
            if own_frame.is_none() {
                own_frame = vram
                    .hotspots
                    .iter()
                    .find(|h| !is_system_frame(&h.frame) && h.frame != "<unknown>")
                    .map(|h| h.frame.clone());
            }
        }
        events.push(make_v1_event(
            id,
            clock_sync.guest_end_ns,
            Some(clock_sync.guest_end_ns),
            "guest",
            vm_label,
            "vram.alloc",
            None,
            None,
            vram.to_event_data(),
        ));
    }

    if let Some([start, end]) = graphics.counter_error_ns {
        events.push(make_v1_event(
            make_event_id(),
            clock_sync.guest_end_ns,
            Some(clock_sync.guest_end_ns),
            "guest",
            vm_label,
            "clock.counter",
            None,
            None,
            json!({"start_error_ns": start, "end_error_ns": end}),
        ));
    }
    if let Some(kosm) = graphics.kosm_regions
        && kosm.has_data()
    {
        events.push(make_v1_event(
            make_event_id(),
            clock_sync.guest_end_ns,
            Some(clock_sync.guest_end_ns),
            "guest",
            vm_label,
            KOSM_REGIONS_EVENT_KIND,
            None,
            None,
            kosm.to_event_data(),
        ));
    }

    if !missing.notes.is_empty() || graphics.drain_timing.is_some() {
        let mut notes = missing.notes.to_vec();
        notes.extend(graphics.drain_timing);
        events.push(make_v1_event(
            make_event_id(),
            clock_sync.guest_end_ns,
            Some(clock_sync.guest_end_ns),
            "guest",
            vm_label,
            STATUS_KIND,
            None,
            None,
            json!({ "complete": missing.notes.is_empty() && !missing.is_blind, "notes": notes }),
        ));
    }
    let (mut packed, packed_dropped) = pack_events(events);
    let frame_drops = add_frame_events(&mut packed, &graphics.ways, &clock_sync, vm_label);
    let total_dropped =
        packed_dropped.unwrap_or(0).saturating_add(etw_drops.total()).saturating_add(frame_drops);

    let program_failed =
        !crash_detected && result.error.is_none() && result.exit_code.is_some_and(|code| code != 0);
    let next = if crash_detected {
        Some("inspect crash.dump".to_owned())
    } else if vram_cap {
        Some("inspect vram.alloc".to_owned())
    } else if hang_detected && hang_report.is_some() {
        Some("inspect hang.stacks".to_owned())
    } else if faults != 0 && !hang_detected {
        Some("inspect render.fault".to_owned())
    } else if frame_stall && !hang_detected {
        Some("inspect frame.profile".to_owned())
    } else if vram_notable {
        Some("inspect vram.alloc".to_owned())
    } else if program_failed && packed.iter().any(|e| e["kind"] == "frame.profile") {
        Some("inspect frame.profile".to_owned())
    } else if !hang_detected && packed.iter().any(|e| e["kind"] == "render.fault") {
        Some("inspect render.fault".to_owned())
    } else if timed_out && packed.iter().any(|e| e["kind"] == "hang.stacks") {
        Some("inspect hang.stacks".to_owned())
    } else if !missing.notes.is_empty() && packed.iter().any(|e| e["kind"] == STATUS_KIND) {
        Some(format!("inspect {STATUS_KIND}"))
    } else {
        None
    };

    // Those of a whole run say nothing of a crash, a hang or video memory, and would take the room from what does.
    let has_finding = crash_detected || hang_detected || vram_cap || primary_id.is_some();
    let hotspots = if frame_report.frames.is_none() && has_finding {
        Vec::new()
    } else {
        frame_report.to_digest_hotspots(4)
    };
    let next = next.filter(|hint| {
        let kind = hint.strip_prefix("inspect ").unwrap_or("");
        packed.iter().any(|event| event["kind"] == kind)
    });
    let digest = build_digest(DigestInput {
        run_id: run_id.to_owned(),
        crash: crash_detected,
        gpu_stall: false,
        vram_cap,
        hang: hang_detected,
        faults,
        frame_stall,
        // A crash and a command that was ended have a word of their own.
        program_failed,
        is_blind: missing.is_blind,
        primary_id,
        exception,
        own_frame,
        threads,
        frames: frame_report.frames,
        hotspots,
        vram: vram_summary.map(VramSummary::to_digest_vram),
        alloc_hotspots: vram_summary.map_or_else(Vec::new, |v| v.to_digest_allocs(4)),
        next,
    });

    result.lens = Some(Box::new(LensResult {
        clock_sync: Some(clock_sync),
        lens_digest: Some(digest),
        lens_events: packed,
        lens_events_dropped: (total_dropped > 0).then_some(total_dropped),
    }));
}

#[cfg(test)]
#[path = "report_tests.rs"]
mod tests;
