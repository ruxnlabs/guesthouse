//! Portable Linux Lens event, `frame.times`, `frame.way`, `lens.status`, and `lens_digest` builder.

use crate::lens::clock::qpc_to_unix_ns;
use crate::lens::feed::{FEED_CLOCK_HZ, FeedCollector, FeedEntry, TaggedEntry};
use guesthouse_guest_exec::lens::LensDepth;
use guesthouse_guest_exec::{ClockSync, DigestFrames, ExecError, LensOpen, LensResult};
use guesthouse_lens_capture::frame_times::{FrameTimes, pack_deltas};
use guesthouse_lens_capture::{
    DigestInput, MAX_EVENT_LINE_BYTES, MAX_LENS_EVENTS_BYTES, build_digest, fit_digest, make_v1_event,
    pack_events_with_limits,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Event kind reporting what Linux guest Lens captured and what is unavailable.
pub const STATUS_KIND: &str = "lens.status";
/// Window before timeout in which a present suppresses hang classification.
pub const DREW_LATELY_MS: u64 = 500;
/// Maximum slowest frames preserved in `frame.way` thinning.
pub const MAX_WAY_SLOWEST: usize = 8;
/// Maximum rows per emitted `frame.way` event chunk.
pub const MAX_WAY_CHUNK_ROWS: usize = 30;
/// Byte ceiling reserved for `frame.way` events (matching Windows `report.rs`).
pub const MAX_WAY_BYTES: usize = 16 * 1024;
/// Maximum `frame.times` events emitted across all presenting PIDs (matching `lens-join`).
pub const MAX_FRAME_TIMES_EVENTS: usize = 16;
/// Maximum distinct presenting PIDs for `frame.times` emission.
pub const MAX_FRAME_TIMES_PIDS: usize = 8;
/// Maximum PIDs listed in `lens.status.data.pids`.
pub const MAX_STATUS_PIDS: usize = 64;
/// Maximum process wait-state records embedded in `hang.stacks.data.procs`.
pub const MAX_HANG_PROCS: usize = 16;
/// `frame.times` encoding constants (matching `shared/lens-capture/src/frame_times.rs`).
const FT_UNIT_NS: u64 = 1_000;
const FT_MAX_BYTES: usize = 2_700;
const FT_MAX_WINDOWS_PER_SEGMENT: usize = 3;

pub const LINUX_CPU_NOTE: &str = "Linux guest CPU profiling and stack sampling are not enabled yet.";
pub const LINUX_HANG_NOTE: &str = "Linux guest user stack unwinding is not enabled yet.";

/// Wait-channel and process state snapshot sampled from `/proc/<pid>` before killing a timed-out cgroup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcSample {
    pub pid: u32,
    pub proc_name: Option<String>,
    pub state: Option<String>,
    pub wchan: Option<String>,
}

/// Pre-kill hang sample collected from the command's cgroup on timeout.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HangSample {
    pub procs: Vec<ProcSample>,
    pub cpu_usage_usec: Option<u64>,
}

/// All inputs required to assemble a complete Linux [`LensResult`].
pub struct ReportInput<'a> {
    pub run_id: &'a str,
    pub depth: LensDepth,
    pub slow_frame_ms: f64,
    pub clock_sync: ClockSync,
    pub feed: &'a FeedCollector,
    pub observed_pids: &'a [u32],
    pub proc_names: &'a BTreeMap<u32, String>,
    pub main_pid: Option<u32>,
    pub main_proc: Option<&'a str>,
    pub exit_code: Option<i64>,
    pub signal: Option<i32>,
    pub error: Option<ExecError>,
    pub hang_sample: Option<&'a HangSample>,
    pub capture_failed: bool,
    pub env_conflict: bool,
    pub extra_notes: &'a [String],
}

/// Maps Linux fatal crash signal numbers to canonical names.
///
/// Uses explicit Linux x86_64/arm64 signal numbers so this helper compiles and tests identically on macOS.
pub fn crash_signal_name(signal: i32) -> Option<&'static str> {
    match signal {
        4 => Some("SIGILL"),
        5 => Some("SIGTRAP"),
        6 => Some("SIGABRT"),
        7 => Some("SIGBUS"),
        8 => Some("SIGFPE"),
        11 => Some("SIGSEGV"),
        31 => Some("SIGSYS"),
        _ => None,
    }
}

/// Canonical string form of [`LensDepth`] for `lens.status` and `KOSM_LENS_DEPTH`.
pub fn depth_str(depth: LensDepth) -> &'static str {
    match depth {
        LensDepth::Light => "light",
        LensDepth::Deep => "deep",
    }
}

/// Extracts a clean executable basename from a command string for fallback process naming.
pub fn command_basename(command: &str) -> Option<String> {
    let base = command.rsplit('/').next().unwrap_or(command);
    (!base.is_empty() && !base.contains(char::is_control)).then(|| base.to_owned())
}

/// Whether the leading presenter presented a frame within [`DREW_LATELY_MS`] of `clock.qpc_end`
/// (including a present emitted right between `stop_clock()` and process termination).
pub fn drew_to_the_end(last_present_ns: Option<u64>, clock: &ClockSync) -> bool {
    last_present_ns.is_some_and(|last| {
        if clock.qpc_freq == 0 || last < clock.qpc_start {
            return false;
        }
        let elapsed_ticks = u128::from(clock.qpc_end.saturating_sub(last));
        elapsed_ticks.saturating_mul(1_000)
            <= u128::from(DREW_LATELY_MS).saturating_mul(u128::from(clock.qpc_freq))
    })
}

/// One contiguous segment of retained presents `(reported_frame_no, entry)`.
///
/// Within each segment, `entry.frame_no` increases by exactly 1 per item, feed generation is
/// constant, and `present_start_ns` is non-decreasing. Reported frame numbers remain 1-based and
/// strictly non-overlapping across multiple generations of the same PID.
type FrameSegment = Vec<(u64, FeedEntry)>;

fn split_segments(raw: &VecDeque<TaggedEntry>) -> Vec<FrameSegment> {
    let mut sorted: Vec<TaggedEntry> = raw.iter().copied().collect();
    sorted.sort_unstable_by_key(|t| (t.generation, t.entry.frame_no, t.entry.present_start_ns));

    let mut segments: Vec<FrameSegment> = Vec::new();
    let mut current: FrameSegment = Vec::new();
    let mut current_gen: Option<u64> = None;
    let mut prev_entry: Option<FeedEntry> = None;
    let mut frame_offset = 0u64;
    let mut max_reported = 0u64;

    for tagged in sorted {
        let gen_changed = current_gen != Some(tagged.generation);
        if gen_changed {
            if !current.is_empty() {
                segments.push(std::mem::take(&mut current));
            }
            if current_gen.is_some() {
                frame_offset = max_reported;
            }
            current_gen = Some(tagged.generation);
            prev_entry = None;
        }
        let Some(reported_no) = frame_offset.checked_add(tagged.entry.frame_no) else {
            if !current.is_empty() {
                segments.push(std::mem::take(&mut current));
            }
            prev_entry = None;
            continue;
        };
        if let Some(prev) = prev_entry {
            let contiguous = prev.frame_no.checked_add(1) == Some(tagged.entry.frame_no)
                && tagged.entry.present_start_ns >= prev.present_start_ns;
            if !contiguous && !current.is_empty() {
                segments.push(std::mem::take(&mut current));
            }
        }
        max_reported = max_reported.max(reported_no);
        prev_entry = Some(tagged.entry);
        current.push((reported_no, tagged.entry));
    }
    if !current.is_empty() {
        segments.push(current);
    }
    segments
}

fn effective_slow_threshold_ns(slow_frame_ms: f64) -> u64 {
    let ms = if slow_frame_ms.is_finite() && slow_frame_ms > 0.0 {
        slow_frame_ms
    } else {
        LensOpen::DEFAULT_SLOW_FRAME_MS
    };
    let ticks_per_ms = FEED_CLOCK_HZ as f64 / 1_000.0;
    (ms * ticks_per_ms) as u64
}

fn nearest_rank(sorted: &[f64], percent: usize) -> f64 {
    let rank = (sorted.len() * percent).div_ceil(100).max(1);
    sorted[rank.min(sorted.len()) - 1]
}

/// Computes `DigestFrames` strictly from intra-segment intervals so dropped frames and
/// generation resets never fabricate fake stalls.
fn compute_digest_frames(segments: &[FrameSegment], slow_from_ns: u64) -> Option<DigestFrames> {
    let ticks_per_ms = FEED_CLOCK_HZ as f64 / 1_000.0;
    let mut intervals_ns = Vec::new();
    for seg in segments {
        for pair in seg.windows(2) {
            intervals_ns.push(pair[1].1.present_start_ns.saturating_sub(pair[0].1.present_start_ns));
        }
    }
    if intervals_ns.is_empty() {
        return None;
    }
    let spikes = intervals_ns.iter().filter(|&&dt| dt > slow_from_ns).count() as u64;
    let count = intervals_ns.len() as u64;
    let mut durations: Vec<f64> = intervals_ns.into_iter().map(|dt| dt as f64 / ticks_per_ms).collect();
    durations.sort_by(f64::total_cmp);
    let tenths = |ms: f64| Some((ms * 10.0).round() / 10.0);
    Some(DigestFrames {
        count,
        p50_ms: tenths(nearest_rank(&durations, 50)),
        p95_ms: tenths(nearest_rank(&durations, 95)),
        max_ms: tenths(durations[durations.len() - 1]),
        spikes,
    })
}

fn build_segment_window(pid: u32, seg: &[(u64, FeedEntry)], start: usize, end: usize) -> FrameTimes {
    let from_qpc = seg[start].1.present_start_ns;
    let first = seg[start].0;
    let mut last = 0u64;
    let mut bytes = 0usize;
    let mut deltas = Vec::new();
    for (_, entry) in &seg[start + 1..end] {
        // Round absolute offsets to microseconds (matches `shared/lens-capture/src/frame_times.rs`).
        let elapsed_ns = u128::from(entry.present_start_ns.saturating_sub(from_qpc));
        let offset = (elapsed_ns + u128::from(FT_UNIT_NS / 2)) / u128::from(FT_UNIT_NS);
        if offset > u128::from(u64::MAX / FT_UNIT_NS) {
            break;
        }
        let offset = offset as u64;
        let delta = offset - last;
        bytes += (64 - delta.leading_zeros() as usize).max(1).div_ceil(7);
        if bytes > FT_MAX_BYTES {
            break;
        }
        deltas.push(delta);
        last = offset;
    }
    FrameTimes {
        pid,
        from_qpc,
        first,
        count: deltas.len() as u64 + 1,
        unit_ns: FT_UNIT_NS,
        deltas: pack_deltas(&deltas),
    }
}

fn segment_lead_in(seg: &[(u64, FeedEntry)], last: usize, mut bytes: usize) -> usize {
    let us = |dt_ns: u64| u128::from(dt_ns).div_ceil(u128::from(FT_UNIT_NS));
    let mut i = last;
    while i > 0 {
        let span = seg[last].1.present_start_ns.saturating_sub(seg[i - 1].1.present_start_ns);
        if us(span) > u128::from(u64::MAX / FT_UNIT_NS) {
            break;
        }
        let step = seg[i].1.present_start_ns.saturating_sub(seg[i - 1].1.present_start_ns);
        let delta = us(step) as u64;
        let width = (64 - delta.leading_zeros() as usize).max(1).div_ceil(7);
        let Some(left) = bytes.checked_sub(width) else { break };
        bytes = left;
        i -= 1;
    }
    i
}

/// Emits one or more boundary-sharing `frame.times` windows for one contiguous segment, keeping
/// each window's `first` aligned with the segment's real 1-based reported frame numbers.
fn segment_windows(pid: u32, seg: &[(u64, FeedEntry)], max_slots: usize) -> Vec<(FrameTimes, u64)> {
    let n = seg.len();
    if n < 2 || max_slots == 0 {
        return Vec::new();
    }
    let max_dt_in = |start: usize, count: u64| -> u64 {
        let end = (start + count as usize).min(n);
        seg[start..end]
            .windows(2)
            .map(|w| w[1].1.present_start_ns.saturating_sub(w[0].1.present_start_ns))
            .max()
            .unwrap_or(0)
    };

    let mut result = Vec::new();
    let mut start = 0usize;
    for _ in 0..max_slots {
        let window = build_segment_window(pid, seg, start, n);
        if window.count == 1 {
            break;
        }
        let max_dt = max_dt_in(start, window.count);
        start += window.count as usize - 1;
        result.push((window, max_dt));
        if start == n - 1 {
            return result;
        }
    }

    // Reserve room for head, slowest interval, and tail when a single segment exceeds `max_slots`.
    let slow = seg
        .windows(2)
        .enumerate()
        .max_by_key(|(_, w)| w[1].1.present_start_ns.saturating_sub(w[0].1.present_start_ns))
        .map_or(0, |(i, _)| i);
    let mut tail = segment_lead_in(seg, n - 1, FT_MAX_BYTES);
    let in_tail = tail <= slow.saturating_sub(16);
    let head = result.first().map_or(0, |(w, _)| w.count as usize - 1);
    let mut starts = Vec::new();
    if max_slots == 3 {
        starts.push(0);
    }
    if in_tail || (max_slots == 3 && slow < head) {
        if max_slots == 3 {
            let middle = head + tail.saturating_sub(head) / 2;
            starts.push(segment_lead_in(seg, middle, FT_MAX_BYTES / 2).max(head));
        } else if max_slots == 2 {
            starts.push(0);
        }
    } else {
        starts.push(segment_lead_in(seg, slow + 1, FT_MAX_BYTES / 2));
        tail = tail.max(slow + 1);
    }
    if max_slots > 1 || in_tail {
        starts.push(tail);
    }
    starts.sort_unstable();
    starts.dedup();
    result.clear();
    for (i, &from) in starts.iter().enumerate() {
        let end = starts.get(i + 1).map_or(n, |next| next + 1);
        let window = build_segment_window(pid, seg, from, end);
        if window.count > 1 {
            let max_dt = max_dt_in(from, window.count);
            result.push((window, max_dt));
        }
    }
    result
}

#[derive(Debug, Clone)]
struct WayCandidate {
    row: [u64; 8],
    is_end: bool,
    is_median: bool,
    slow_rank: usize,
}

fn collect_way_candidates(segments_by_pid: &[(u32, Vec<FrameSegment>)]) -> Vec<WayCandidate> {
    let mut out = Vec::new();
    for (pid, segments) in segments_by_pid {
        let mut with_commit: Vec<(u64, FeedEntry, u64)> = Vec::new();
        for seg in segments {
            for (idx, &(frame_no, entry)) in seg.iter().enumerate() {
                if entry.commit_no == 0 {
                    continue;
                }
                let dur = if idx == 0 {
                    0
                } else {
                    entry.present_start_ns.saturating_sub(seg[idx - 1].1.present_start_ns)
                };
                with_commit.push((frame_no, entry, dur));
            }
        }
        if with_commit.is_empty() {
            continue;
        }
        let first_pos = 0usize;
        let last_pos = with_commit.len() - 1;

        let mut positive: Vec<(usize, u64, u64)> = with_commit
            .iter()
            .enumerate()
            .filter(|&(_, &(_, _, dur))| dur > 0)
            .map(|(pos, &(frame_no, _, dur))| {
                (pos, dur.saturating_add(FT_UNIT_NS / 2) / FT_UNIT_NS, frame_no)
            })
            .collect();
        positive.sort_unstable_by_key(|&(_, dur_rounded, frame_no)| (dur_rounded, frame_no));
        let median_pos = (!positive.is_empty())
            .then(|| {
                let rank = (positive.len() * 50).div_ceil(100).max(1);
                let median_dur = positive[rank.min(positive.len()) - 1].1;
                positive
                    .iter()
                    .min_by_key(|&&(_, dur_rounded, frame_no)| (dur_rounded.abs_diff(median_dur), frame_no))
                    .map(|&(pos, _, _)| pos)
            })
            .flatten();

        // Match `shared/lens-join/src/way.rs` tie-breaking: slowest duration first, then ascending frame number.
        positive
            .sort_unstable_by_key(|&(_, dur_rounded, frame_no)| (std::cmp::Reverse(dur_rounded), frame_no));
        let mut slow_ranks = BTreeMap::new();
        for (rank_idx, &(pos, _, _)) in positive.iter().take(MAX_WAY_SLOWEST).enumerate() {
            slow_ranks.insert(pos, rank_idx + 1);
        }

        for (pos, &(frame_no, entry, _)) in with_commit.iter().enumerate() {
            let row = [
                u64::from(*pid),
                frame_no,
                entry.present_start_ns,
                entry.present_end_ns,
                u64::from(entry.ctx_index),
                u64::from(entry.queue_index),
                u64::from(entry.open_serial),
                entry.commit_no,
            ];
            out.push(WayCandidate {
                row,
                is_end: pos == first_pos || pos == last_pos,
                is_median: median_pos == Some(pos),
                slow_rank: slow_ranks.get(&pos).copied().unwrap_or(usize::MAX),
            });
        }
    }
    out.sort_unstable_by_key(|c| (c.row[2], c.row[0], c.row[1]));
    out
}

/// Appends thinned `frame.way` events within the remaining guest byte budget (and `<= 16 KiB`),
/// preserving first/last, median, slowest frames, and evenly strided samples.
fn add_frame_way_events(
    events: &mut Vec<Value>,
    segments_by_pid: &[(u32, Vec<FrameSegment>)],
    clock: &ClockSync,
    next_id: &mut impl FnMut() -> String,
) -> u32 {
    let candidates = collect_way_candidates(segments_by_pid);
    if candidates.is_empty() {
        return 0;
    }
    let used = serde_json::to_vec(events).map_or(MAX_LENS_EVENTS_BYTES, |b| b.len());
    let way_limit = MAX_LENS_EVENTS_BYTES.saturating_sub(used).min(MAX_WAY_BYTES);
    let has_existing = !events.is_empty();

    let mut stride = 1usize;
    let mut slowest = MAX_WAY_SLOWEST;
    let mut keep_median = true;
    let mut keep_ends = true;
    let total = candidates.len();

    'fit: loop {
        let mut selected: Vec<&WayCandidate> = Vec::new();
        for (i, cand) in candidates.iter().enumerate() {
            let even = stride < total && i.is_multiple_of(stride);
            let is_end = keep_ends && cand.is_end;
            let is_med = keep_median && cand.is_median;
            let is_slow = cand.slow_rank <= slowest;
            if even || is_end || is_med || is_slow {
                selected.push(cand);
            }
        }
        if selected.is_empty() {
            return total.div_ceil(MAX_WAY_CHUNK_ROWS) as u32;
        }
        let mut chunks_out = Vec::new();
        let mut added_bytes = 0usize;
        let mut total_bytes = used;
        for chunk in selected.chunks(MAX_WAY_CHUNK_ROWS) {
            let ts = qpc_to_unix_ns(chunk[0].row[2], clock);
            let rows: Vec<[u64; 8]> = chunk.iter().map(|c| c.row).collect();
            // Size against a 32-byte placeholder so substituting the final `g<pid>-<seq>` ID never
            // pushes an event or the packed array over its byte ceiling.
            let event = make_v1_event(
                "g0000000000-00000000000000000000",
                ts,
                Some(ts),
                "guest",
                "",
                "frame.way",
                None,
                None,
                json!({ "rows": rows }),
            );
            let len = serde_json::to_vec(&event).map_or(MAX_EVENT_LINE_BYTES + 1, |b| b.len());
            let sep = usize::from(has_existing || !chunks_out.is_empty());
            let next_added = added_bytes.saturating_add(len).saturating_add(sep);
            let next_total = total_bytes.saturating_add(len).saturating_add(sep);
            if len > MAX_EVENT_LINE_BYTES || next_added > way_limit || next_total > MAX_LENS_EVENTS_BYTES {
                if stride < total {
                    stride = stride.saturating_mul(2);
                } else if slowest > 0 {
                    slowest -= 1;
                } else if keep_median {
                    keep_median = false;
                } else if keep_ends {
                    keep_ends = false;
                } else {
                    return selected.len().div_ceil(MAX_WAY_CHUNK_ROWS) as u32;
                }
                continue 'fit;
            }
            added_bytes = next_added;
            total_bytes = next_total;
            chunks_out.push(event);
        }
        for mut event in chunks_out {
            if let Some(obj) = event.as_object_mut() {
                obj.insert("id".into(), Value::String(next_id()));
            }
            events.push(event);
        }
        return 0;
    }
}

/// Assembles `clock_sync`, bounded guest events, and compacted `lens_digest` into a [`LensResult`].
pub fn finalize_linux_result(input: ReportInput<'_>, next_id: &mut impl FnMut() -> String) -> LensResult {
    let mut ranked_pids: Vec<u32> =
        input.feed.pids.values().filter(|feed| !feed.entries.is_empty()).map(|feed| feed.pid).collect();
    ranked_pids.sort_by_key(|pid| {
        let feed = &input.feed.pids[pid];
        (std::cmp::Reverse(feed.total_presents), std::cmp::Reverse(feed.last_present_ns.unwrap_or(0)), *pid)
    });

    let mut segments_by_pid: Vec<(u32, Vec<FrameSegment>)> = Vec::with_capacity(ranked_pids.len());
    for pid in ranked_pids {
        let segments = split_segments(&input.feed.pids[&pid].entries);
        if !segments.is_empty() {
            segments_by_pid.push((pid, segments));
        }
    }

    // `segments_by_pid` starts with the process that presented the most. One without two presents in a
    // row left has no frame time to report, so the first one that has some goes before it.
    let most_presents_pid = segments_by_pid.first().map(|(pid, _)| *pid);
    let leading_presenter_pid = segments_by_pid
        .iter()
        .find(|(_, segments)| segments.iter().any(|seg| seg.len() >= 2))
        .map(|(pid, _)| *pid)
        .or(most_presents_pid);
    let primary_pid = leading_presenter_pid.or(input.main_pid);

    let proc_of = |pid: u32| -> Option<&str> {
        input
            .proc_names
            .get(&pid)
            .map(String::as_str)
            .or_else(|| if Some(pid) == input.main_pid { input.main_proc } else { None })
    };

    let slow_from_ns = effective_slow_threshold_ns(input.slow_frame_ms);
    let digest_frames = leading_presenter_pid.and_then(|lead_pid| {
        segments_by_pid
            .iter()
            .find(|(pid, _)| *pid == lead_pid)
            .and_then(|(_, segments)| compute_digest_frames(segments, slow_from_ns))
    });
    // A present of either one shows that the command was still drawing.
    let last_present_ns = [leading_presenter_pid, most_presents_pid]
        .into_iter()
        .flatten()
        .filter_map(|pid| input.feed.pids.get(&pid)?.last_present_ns)
        .max();

    let crash_sig = input.signal.and_then(|sig| crash_signal_name(sig).map(|name| (sig, name)));
    let crash = crash_sig.is_some();
    let timed_out = input.error == Some(ExecError::Timeout);
    let hang = timed_out && !drew_to_the_end(last_present_ns, &input.clock_sync);
    let frame_stall = digest_frames.is_some_and(|f| f.spikes > 0);
    let program_failed = !crash && input.error.is_none() && input.exit_code.is_some_and(|code| code != 0);
    let is_blind = input.capture_failed || input.env_conflict;
    let complete = !is_blind && input.feed.dropped == 0 && input.feed.resets == 0;

    let mut events = Vec::new();
    let mut crash_event_id = None;
    let mut exception = None;
    if let Some((sig, sig_name)) = crash_sig {
        let id = next_id();
        let pid = input.main_pid;
        let proc_name = pid.and_then(proc_of);
        exception = Some(format!("{sig_name} ({sig})"));
        events.push(make_v1_event(
            id.clone(),
            input.clock_sync.guest_end_ns,
            Some(input.clock_sync.guest_end_ns),
            "guest",
            "",
            "crash.dump",
            pid,
            proc_name,
            json!({
                "signal": sig,
                "signal_name": sig_name,
                "exit_code": 128i64 + i64::from(sig),
                "dump_path": Value::Null,
            }),
        ));
        crash_event_id = Some(id);
    }

    let mut hang_event_id = None;
    if hang {
        let id = next_id();
        let target = input.hang_sample.and_then(|sample| {
            leading_presenter_pid
                .and_then(|pid| sample.procs.iter().find(|p| p.pid == pid))
                .or_else(|| input.main_pid.and_then(|pid| sample.procs.iter().find(|p| p.pid == pid)))
                .or_else(|| sample.procs.first())
        });
        let target_pid = target.map(|p| p.pid).or(primary_pid);
        let target_proc =
            target.and_then(|p| p.proc_name.as_deref()).or_else(|| target_pid.and_then(proc_of));
        let mut data = json!({
            "pid": target_pid,
            "wchan": target.and_then(|p| p.wchan.as_deref()),
            "stacks": [],
            "note": LINUX_HANG_NOTE,
        });
        if let Some(obj) = data.as_object_mut() {
            if let Some(state) = target.and_then(|p| p.state.as_deref()) {
                obj.insert("state".into(), json!(state));
            }
            if let Some(cpu_usec) = input.hang_sample.and_then(|s| s.cpu_usage_usec) {
                obj.insert("cpu_usage_usec".into(), json!(cpu_usec));
            }
            if let Some(sample) = input.hang_sample
                && !sample.procs.is_empty()
            {
                let procs: Vec<Value> = sample
                    .procs
                    .iter()
                    .take(MAX_HANG_PROCS)
                    .map(|p| {
                        json!({
                            "pid": p.pid,
                            "proc": p.proc_name,
                            "state": p.state,
                            "wchan": p.wchan,
                        })
                    })
                    .collect();
                obj.insert("procs".into(), Value::Array(procs));
            }
        }
        events.push(make_v1_event(
            id.clone(),
            input.clock_sync.guest_end_ns,
            Some(input.clock_sync.guest_end_ns),
            "guest",
            "",
            "hang.stacks",
            target_pid,
            target_proc,
            data,
        ));
        hang_event_id = Some(id);
    }

    let mut emitted_times = 0usize;
    let mut first_leading_times_id = None;
    let mut slow_leading_times_id = None;
    if let Some(lead_pid) = leading_presenter_pid
        && let Some((_, segments)) = segments_by_pid.iter().find(|(pid, _)| *pid == lead_pid)
    {
        let usable: Vec<&FrameSegment> = segments.iter().filter(|s| s.len() >= 2).collect();
        for (seg_idx, seg) in usable.iter().enumerate() {
            let remaining = MAX_FRAME_TIMES_EVENTS.saturating_sub(emitted_times);
            if remaining == 0 {
                break;
            }
            let later_segs = usable.len() - seg_idx - 1;
            let slots = remaining.saturating_sub(later_segs).clamp(1, FT_MAX_WINDOWS_PER_SEGMENT);
            for (window, max_dt) in segment_windows(lead_pid, seg, slots) {
                if emitted_times >= MAX_FRAME_TIMES_EVENTS {
                    break;
                }
                let id = next_id();
                if first_leading_times_id.is_none() {
                    first_leading_times_id = Some(id.clone());
                }
                if slow_leading_times_id.is_none() && max_dt > slow_from_ns {
                    slow_leading_times_id = Some(id.clone());
                }
                let ts = qpc_to_unix_ns(window.from_qpc, &input.clock_sync);
                events.push(make_v1_event(
                    id,
                    ts,
                    Some(ts),
                    "guest",
                    "",
                    "frame.times",
                    Some(window.pid),
                    proc_of(window.pid),
                    json!(window),
                ));
                emitted_times += 1;
            }
        }
    }
    for (pid, segments) in segments_by_pid.iter().take(MAX_FRAME_TIMES_PIDS) {
        if Some(*pid) == leading_presenter_pid {
            continue;
        }
        let usable: Vec<&FrameSegment> = segments.iter().filter(|s| s.len() >= 2).collect();
        for (seg_idx, seg) in usable.iter().enumerate() {
            let remaining = MAX_FRAME_TIMES_EVENTS.saturating_sub(emitted_times);
            if remaining == 0 {
                break;
            }
            let later_segs = usable.len() - seg_idx - 1;
            let slots = remaining.saturating_sub(later_segs).clamp(1, FT_MAX_WINDOWS_PER_SEGMENT);
            for (window, _) in segment_windows(*pid, seg, slots) {
                if emitted_times >= MAX_FRAME_TIMES_EVENTS {
                    break;
                }
                let ts = qpc_to_unix_ns(window.from_qpc, &input.clock_sync);
                events.push(make_v1_event(
                    next_id(),
                    ts,
                    Some(ts),
                    "guest",
                    "",
                    "frame.times",
                    Some(window.pid),
                    proc_of(window.pid),
                    json!(window),
                ));
                emitted_times += 1;
            }
        }
    }

    let mut all_pids_set = BTreeSet::new();
    for &pid in input.observed_pids {
        if pid != 0 {
            all_pids_set.insert(pid);
        }
    }
    for &pid in input.feed.pids.keys() {
        if pid != 0 {
            all_pids_set.insert(pid);
        }
    }
    if let Some(pid) = input.main_pid
        && pid != 0
    {
        all_pids_set.insert(pid);
    }
    let all_pids: Vec<u32> = all_pids_set.into_iter().take(MAX_STATUS_PIDS).collect();

    let mut notes = vec![LINUX_CPU_NOTE.to_owned()];
    if input.feed.dropped > 0 {
        let suffix = if input.feed.dropped == 1 { "y was" } else { "ies were" };
        notes.push(format!("{} present feed entr{suffix} dropped or discarded.", input.feed.dropped));
    }
    if input.feed.resets > 0 {
        notes.push(format!(
            "Present feed was replaced or reset {} time(s) during capture.",
            input.feed.resets
        ));
    }
    for note in input.extra_notes {
        if !note.is_empty() && !notes.iter().any(|existing| existing == note) {
            notes.push(note.clone());
        }
    }
    let status_event_id = next_id();
    events.push(make_v1_event(
        status_event_id.clone(),
        input.clock_sync.guest_end_ns,
        Some(input.clock_sync.guest_end_ns),
        "guest",
        "",
        STATUS_KIND,
        primary_pid,
        primary_pid.and_then(proc_of),
        json!({
            "guest_os": "linux",
            "depth": depth_str(input.depth),
            "cpu_profile": "unavailable",
            "complete": complete,
            "primary_pid": primary_pid,
            "pids": all_pids,
            "feed_dropped": input.feed.dropped,
            "notes": notes,
        }),
    ));

    let (mut packed, packed_dropped) =
        pack_events_with_limits(events, MAX_EVENT_LINE_BYTES, MAX_LENS_EVENTS_BYTES);
    let way_dropped = if input.depth == LensDepth::Deep {
        add_frame_way_events(&mut packed, &segments_by_pid, &input.clock_sync, next_id)
    } else {
        0
    };
    let total_dropped = packed_dropped.unwrap_or(0).saturating_add(way_dropped);

    let (raw_primary, raw_next) = if crash {
        (crash_event_id, Some("inspect crash.dump".to_owned()))
    } else if hang {
        (hang_event_id, Some("inspect hang.stacks".to_owned()))
    } else if frame_stall {
        (slow_leading_times_id.or(first_leading_times_id), Some("inspect frame.times".to_owned()))
    } else if program_failed || is_blind {
        (Some(status_event_id), Some(format!("inspect {STATUS_KIND}")))
    } else {
        (None, None)
    };
    let next = raw_next.filter(|hint| {
        let kind = hint.strip_prefix("inspect ").unwrap_or("");
        packed.iter().any(|event| event["kind"] == kind)
    });
    let primary_id = raw_primary.filter(|id| packed.iter().any(|event| event["id"].as_str() == Some(id)));

    let mut digest = build_digest(DigestInput {
        run_id: input.run_id.to_owned(),
        crash,
        gpu_stall: false,
        vram_cap: false,
        hang,
        faults: 0,
        frame_stall,
        program_failed,
        is_blind,
        primary_id,
        exception,
        own_frame: None,
        threads: None,
        frames: digest_frames,
        hotspots: Vec::new(),
        vram: None,
        alloc_hotspots: Vec::new(),
        next,
    });
    fit_digest(&mut digest);

    LensResult {
        clock_sync: Some(input.clock_sync),
        lens_digest: Some(digest),
        lens_events: packed,
        lens_events_dropped: (total_dropped > 0).then_some(total_dropped),
    }
}
