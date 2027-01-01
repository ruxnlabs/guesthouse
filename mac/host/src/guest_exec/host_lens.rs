// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What the Mac saw of a machine's graphics while a command ran, put beside what the guest's Lens says.
//!
//! The graphics helper writes `<run_dir>/lens-events.jsonl` when `GUESTHOUSE_LENS_EVENTS` is on. Here the rows
//! of the command's time are read, and their sum goes into the command's result: Metal's video memory, which a
//! Windows guest with Kosmodrom can't measure itself, pipelines Metal refused, and faults and stalls. All of it
//! is of the whole machine and not only of the command. Without the log, or without Lens in the guest, the
//! result stays as it is.

use guesthouse_guest_exec::{
    ClockSync, DigestVram, ExecResult, LensDigest, LensResult, LensSignal, VramSource,
};
#[cfg(test)]
use guesthouse_helper_mac::lens_ask::mach_now_ns;
use guesthouse_helper_mac::lens_ask::{HandshakeWait, read_lens_gpu_ring};
use guesthouse_lens_capture::{fit_digest, pack_events_with_limits};
use guesthouse_lens_join::{
    HandshakeInfo, HostClockBracket, JoinInput, JoinOutput, RefusedPipelineLog, join_gpu_with_handshake,
};
use guesthouse_lens_l0::{
    DEFAULT_MAX_FILE_BYTES, FLOCK_WAIT_LIMIT, FlockGuard, GpuRingError, LENS_EVENTS_FILE,
    LENS_EVENTS_PREVIOUS_FILE, LENS_GPU_VERSION, PRESENT_KIND, ParsedGpuRing,
};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const VRAM_KIND: &str = "gpu.vram";
const PIPELINES_KIND: &str = "gpu.pipelines";
/// In a row of [`VRAM_KIND`] that is no measurement but says that the machine wanted more than it may have.
const CAP_EXCEEDED: &str = "cap_exceeded";
const REFUSED: &str = "kosm_pipeline_refused";
const FAULT_KIND: &str = "gpu.fault";
const STALL_KIND: &str = "gpu.queue_stall";
const RENDER_FAULT_KIND: &str = "render.fault";
const GPU_FRAMES_KIND: &str = "gpu.frames";
const FRAME_WAY_KIND: &str = "frame.way";
const FRAME_READ_KIND: &str = "frame.read";
const GPU_PASSES_KIND: &str = "gpu.passes";
const STATUS_KIND: &str = "lens.status";

/// A row may be stamped this much before the command's start and after its end and still be of it.
const BEFORE: Duration = Duration::from_millis(100);
const AFTER: Duration = Duration::from_millis(200);
/// Two processes write the log, so a row may stand this much after a later one.
const DISORDER: Duration = Duration::from_secs(5);
/// What the host's events may add to a result, and how long one of them is at most.
const MOST_BYTES: usize = 24 << 10;
/// Maximum byte budget enforced on untrusted guest events (independent of the host budget).
const GUEST_MOST_BYTES: usize = 48 << 10;
const MOST_ROW_BYTES: usize = 4096;
/// The most rows that say different things. Equal ones are counted in one.
const MOST_ROWS: usize = 64;
const MIB: u64 = 1 << 20;

/// The time a command had, on the Mac's clock.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CommandTime {
    pub(crate) from_ns: u64,
    pub(crate) to_ns: u64,
}

impl CommandTime {
    /// The guest works on its report after the command, and that time is not the command's.
    fn until_the_commands_end(self, sync: Option<&ClockSync>, ahead: Option<i128>) -> Self {
        let hi = self.to_ns.max(self.from_ns);
        let end = sync.zip(ahead).and_then(|(sync, ahead)| {
            u64::try_from(i128::from(sync.guest_end_ns).saturating_sub(ahead)).ok()
        });
        Self { to_ns: end.unwrap_or(hi).clamp(self.from_ns, hi), ..self }
    }
}

pub(crate) fn now_ns() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    u64::try_from(now.as_nanos()).unwrap_or(u64::MAX)
}

/// Start and end handshake outcome between the CLI and `guesthouse-pvg-host` over `lens-ask` /
/// `lens-gpu.bin`.
#[derive(Debug, Default, Clone)]
pub(crate) struct HostHandshake {
    /// True when `<run_dir>/lens-ask` exists (modern on-demand helper) or lease acquisition failed.
    pub(crate) has_ask_file: bool,
    /// True when `lens-ask` already had `lens-events on` (`always_on`) active before this lease.
    pub(crate) always_on: bool,
    /// Result of waiting for start activation acknowledgment before launching the guest command.
    pub(crate) start_wait: Option<HandshakeWait>,
    /// Result of waiting for the end-of-command flush acknowledgment after the guest command ended.
    pub(crate) end_wait: Option<HandshakeWait>,
    /// Error acquiring the `lens-ask` lease, if any.
    pub(crate) ask_error: Option<String>,
    /// Error requesting the end-of-command flush, if any.
    pub(crate) flush_error: Option<String>,
}

impl HostHandshake {
    /// True when pre-command machine-log baselines (`gpu.pipelines`, `gpu.present`, `gpu.fault`,
    /// `gpu.queue_stall`) can be attributed to this command: either an older helper without
    /// `lens-ask`, a machine with `lens-events on` (`always_on`), or an acknowledged activation.
    fn baseline_trusted(&self) -> bool {
        !self.has_ask_file || self.always_on || self.start_wait == Some(HandshakeWait::Acknowledged)
    }

    fn start_str(&self) -> &'static str {
        if self.ask_error.is_some() {
            "failed"
        } else {
            self.start_wait.map_or("skipped", HandshakeWait::as_str)
        }
    }

    fn end_str(&self) -> &'static str {
        if self.flush_error.is_some() {
            "failed"
        } else {
            self.end_wait.map_or("skipped", HandshakeWait::as_str)
        }
    }

    fn end_incomplete(&self) -> bool {
        self.flush_error.is_some()
            || matches!(self.end_wait, Some(HandshakeWait::Incomplete | HandshakeWait::TimedOut))
    }

    fn to_join_info(&self) -> Option<HandshakeInfo> {
        (self.has_ask_file || self.start_wait.is_some() || self.end_wait.is_some()).then(|| HandshakeInfo {
            start: self.start_str(),
            end: self.end_str(),
            end_incomplete: self.end_incomplete(),
        })
    }

    fn needs_status_event(&self) -> bool {
        self.ask_error.is_some()
            || self.flush_error.is_some()
            || (self.has_ask_file
                && (self.start_wait != Some(HandshakeWait::Acknowledged)
                    || self.end_wait != Some(HandshakeWait::Acknowledged)))
    }
}

/// Adds what the Mac saw from `from_ns` until `to_ns` to `result`, if the guest's Lens watched the command.
#[allow(clippy::too_many_arguments)]
pub(crate) fn add_host_events_at(
    result: &mut ExecResult,
    run_dir: &Path,
    vm_name: &str,
    from_ns: u64,
    to_ns: u64,
    from_mach_ns: u64,
    to_mach_ns: u64,
    is_deep: bool,
    handshake: &HostHandshake,
) {
    let Some(lens) = &mut result.lens else { return };
    let time = CommandTime { from_ns, to_ns };
    let ahead = lens.clock_sync.as_ref().and_then(|sync| guest_ahead_ns(sync, time));
    let time = time.until_the_commands_end(lens.clock_sync.as_ref(), ahead);
    let rows = Rows::read(run_dir, time);
    let (gpu_ring, ring_error) = match read_lens_gpu_ring(run_dir) {
        Ok(ring) => (ring, None),
        Err(err) => (None, Some(err)),
    };
    add_rows_with_gpu(
        lens,
        rows,
        gpu_ring.as_ref(),
        ring_error,
        handshake,
        vm_name,
        time,
        Some((from_mach_ns, to_mach_ns)),
        ahead,
        is_deep,
    );
}

/// Test convenience wrapper capturing current wall and mach timestamps as the command end.
#[cfg(test)]
pub(crate) fn add_host_events(
    result: &mut ExecResult,
    run_dir: &Path,
    vm_name: &str,
    from_ns: u64,
    from_mach_ns: u64,
    is_deep: bool,
) {
    add_host_events_at(
        result,
        run_dir,
        vm_name,
        from_ns,
        now_ns(),
        from_mach_ns,
        mach_now_ns(),
        is_deep,
        &HostHandshake::default(),
    );
}

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

fn ts_of(row: &Value) -> u64 {
    row["ts_ns"].as_u64().unwrap_or(0)
}

/// The rows of a command's time.
#[derive(Debug, Default)]
struct Rows {
    /// In the order of their times.
    during: Vec<Value>,
    /// The last of these kinds before the command, as both are only written when something changed.
    vram_before: Option<Value>,
    pipelines_before: Option<Value>,
}

impl Rows {
    fn read(run_dir: &Path, time: CommandTime) -> Self {
        let mut rows = Self::default();
        let mut ids = HashSet::new();
        // A full log is moved to the other file under the lock of the first. Without that lock a row can be
        // gone from the one and not be in the other yet, or be in both, so then both are read, the older last.
        let active = open_log(&run_dir.join(LENS_EVENTS_FILE)).ok();
        let lock = active
            .as_ref()
            .and_then(|file| FlockGuard::acquire_bounded(file.as_raw_fd(), FLOCK_WAIT_LIMIT).ok());
        let has_all = active
            .as_ref()
            .and_then(|file| read_log(file).ok())
            .is_some_and(|text| rows.take(&text, time, &mut ids));
        if !(has_all && lock.is_some())
            && let Ok(text) =
                open_log(&run_dir.join(LENS_EVENTS_PREVIOUS_FILE)).and_then(|file| read_log(&file))
        {
            rows.take(&text, time, &mut ids);
        }
        drop(lock);
        rows.during.sort_by_key(ts_of);
        rows
    }

    /// Takes the rows of one file in, from its end. Whether all there can be was found.
    fn take(&mut self, text: &str, time: CommandTime, ids: &mut HashSet<String>) -> bool {
        let from = time.from_ns.saturating_sub(nanos(BEFORE));
        let to = time.to_ns.saturating_add(nanos(AFTER));
        let earliest = from.saturating_sub(nanos(DISORDER));
        for line in text.rsplit('\n') {
            // A long log is mostly of earlier times, so a row's time is looked at before all of it is read.
            let Some(ts_ns) = quick_ts(line) else { continue };
            let has_before = self.vram_before.is_some() && self.pipelines_before.is_some();
            if ts_ns < earliest && has_before {
                return true;
            }
            let is_baseline_kind =
                (line.contains(VRAM_KIND) && !line.contains(CAP_EXCEEDED)) || line.contains(PIPELINES_KIND);
            // Activation baselines written just before `time.from_ns` belong in `*_before`, not `during`.
            let is_before = ((ts_ns < time.from_ns && is_baseline_kind) || ts_ns < from)
                && ((self.vram_before.is_none() && line.contains(VRAM_KIND) && !line.contains(CAP_EXCEEDED))
                    || (self.pipelines_before.is_none() && line.contains(PIPELINES_KIND)));
            let is_during =
                if is_baseline_kind && ts_ns < time.from_ns { false } else { (from..=to).contains(&ts_ns) };
            if !is_during && !is_before {
                continue;
            }
            let Ok(row) = serde_json::from_str::<Value>(line) else { continue };
            if row["source"] != "host" || ts_of(&row) != ts_ns {
                continue;
            }
            if is_before {
                match row["kind"].as_str() {
                    Some(VRAM_KIND) => _ = self.vram_before.get_or_insert(row),
                    Some(PIPELINES_KIND) => _ = self.pipelines_before.get_or_insert(row),
                    _ => {}
                }
            } else if row["id"].as_str().is_some_and(|id| ids.insert(id.to_owned())) {
                self.during.push(row);
            }
        }
        false
    }

    fn of_kind(&self, kind: &str) -> impl DoubleEndedIterator<Item = &Value> {
        self.during.iter().filter(move |row| row["kind"] == kind)
    }

    /// The video memory at the command's start, its peak and its end, as an event.
    fn vram(&self) -> Option<Value> {
        let used = |row: &Value| row["data"]["used_bytes"].as_u64();
        let samples = || {
            let rows = self.vram_before.iter().chain(self.of_kind(VRAM_KIND));
            rows.filter(|row| used(row).is_some() && !is_cap_exceeded(row))
        };
        let peak = samples().max_by_key(|row| used(row))?;
        let last = samples().next_back()?;
        let mut event = peak.clone();
        let data = event["data"].as_object_mut()?;
        data.insert("peak_used_bytes".into(), used(peak).into());
        data.insert("used_bytes".into(), used(last).into());
        data.insert("start_used_bytes".into(), self.vram_before.as_ref().and_then(used).into());
        for field in ["footprint_bytes", "hostmem_bytes"] {
            let most = samples().filter_map(|row| row["data"][field].as_u64()).max();
            data.insert(field.into(), most.into());
        }
        Some(event)
    }

    /// What became of the machine's pipelines in the command's time, as an event.
    fn pipelines(&self) -> Option<Value> {
        /// Those that only go up. Another version's helper may not have all of them.
        const SUMS: &[&str] = &[
            "queued",
            "built",
            "refused",
            "libraries_refused",
            "archive_hits",
            "build_ms",
            "waits",
            "wait_ms",
        ];
        let mut event = self.of_kind(PIPELINES_KIND).next_back()?.clone();
        let data = event["data"].as_object_mut()?;
        let before = self.pipelines_before.as_ref().map(|row| &row["data"]);
        // A graphics helper that started anew counts from 0 again.
        let went_on = |before: &&Value| data.iter().all(|(field, now)| number(&before[field]) <= number(now));
        let Some(before) = before.filter(went_on) else { return Some(event) };
        for (field, now) in data.iter_mut().filter(|(field, _)| SUMS.contains(&field.as_str())) {
            let more = number(now) - number(&before[field]);
            *now = if now.is_u64() { json!(more as u64) } else { json!(tenths(more)) };
        }
        // The longest one so far was before the command, so nothing is known of those in it. The store is
        // opened once.
        data.retain(|field, now| SUMS.contains(&field.as_str()) || *now != before[field]);
        Some(event)
    }

    /// The frames the Mac showed in the command's time, as an event.
    fn presents(&self, time: CommandTime) -> Option<Value> {
        let mut event = self.of_kind(PRESENT_KIND).next_back()?.clone();
        let rollups = || self.of_kind(PRESENT_KIND).filter(|row| row["data"]["layer"] == "rollup");
        let sum = |field: &str| rollups().filter_map(|row| row["data"][field].as_u64()).sum::<u64>();
        // A frame that took longer than the command had run for is the pause before its first one.
        let is_of_it = |row: &&Value| {
            let ran_ms = ts_of(row).saturating_sub(time.from_ns) as f64 / 1e6;
            number(&row["data"]["max_ms"]) <= ran_ms
        };
        let slowest =
            rollups().filter(is_of_it).map(|row| number(&row["data"]["max_ms"])).fold(0.0, f64::max);
        let (count, spikes) = (sum("count"), sum("spikes"));
        if count == 0 {
            return None;
        }
        event["data"] = json!({ "layer": "run", "count": count, "spikes": spikes, "max_ms": slowest });
        Some(event)
    }

    /// The faults, stalls, pauses and whatever else there is, each said once with how often it came. What
    /// brought the GPU to a halt is never left out for how many pipelines were refused.
    fn others(&self, skip_ids: &HashSet<String>) -> (Vec<Value>, u32) {
        let is_summed = |row: &&Value| {
            row["kind"].as_str().is_none_or(|kind| [PIPELINES_KIND, PRESENT_KIND].contains(&kind))
                || (row["kind"] == VRAM_KIND && !is_cap_exceeded(row))
        };
        let (refused, others): (Vec<&Value>, Vec<&Value>) = self
            .during
            .iter()
            .filter(|row| !is_summed(row))
            .filter(|row| row["id"].as_str().is_none_or(|id| !skip_ids.contains(id)))
            .partition(|row| row["data"]["reason"] == REFUSED);
        let mut events = Vec::new();
        let mut left_out = 0;
        for row in others.into_iter().chain(refused) {
            left_out += u32::from(!count_in(&mut events, row));
        }
        (events, left_out)
    }

    fn refused_pipeline_logs(&self) -> Vec<RefusedPipelineLog> {
        self.during
            .iter()
            .filter(|row| row["data"]["reason"] == REFUSED)
            .filter_map(|row| {
                let id = row["id"].as_str()?.to_owned();
                let pid = row["pid"].as_u64().and_then(|p| u32::try_from(p).ok()).filter(|&p| p > 0);
                let ts_ns = ts_of(row);
                let what = row["data"]["what"].as_str().unwrap_or("").to_owned();
                let detail = row["data"]["detail"].as_str().unwrap_or("").to_owned();
                Some(RefusedPipelineLog { id, pid, ts_ns, what, detail })
            })
            .collect()
    }
}

/// Adds a row, or counts it with one that says the same. Whether there was room for it.
fn count_in(events: &mut Vec<Value>, row: &Value) -> bool {
    let plain = |data: &Value| {
        let mut data = data.as_object().cloned().unwrap_or_default();
        for added in ["times", "last_ts_ns"] {
            data.remove(added);
        }
        data
    };
    let is_same =
        |event: &Value| event["kind"] == row["kind"] && plain(&event["data"]) == plain(&row["data"]);
    // A pause and a resume say when, so they are not taken together.
    let same = events.iter().position(|event| row["kind"] != "vm.pause" && is_same(event));
    if let Some(data) = same.and_then(|at| events[at]["data"].as_object_mut()) {
        let times = data.get("times").and_then(Value::as_u64).unwrap_or(1);
        data.insert("times".into(), (times + 1).into());
        data.insert("last_ts_ns".into(), ts_of(row).into());
        return true;
    }
    if events.len() < MOST_ROWS {
        events.push(row.clone());
    }
    events.len() < MOST_ROWS || events.last().is_some_and(|last| last["id"] == row["id"])
}

/// The time of a row as [`guesthouse_lens_l0::format_host_line`] writes it, without reading all of it.
fn quick_ts(line: &str) -> Option<u64> {
    let (_, after) = line.split_once("\"ts_ns\":")?;
    let digits = after.bytes().take_while(u8::is_ascii_digit).count();
    after[..digits].parse().ok()
}

fn number(value: &Value) -> f64 {
    value.as_f64().unwrap_or(0.0)
}

fn tenths(ms: f64) -> f64 {
    (ms * 10.0).round() / 10.0
}

fn is_cap_exceeded(row: &Value) -> bool {
    row["data"][CAP_EXCEEDED] == true
}

fn open_log(path: &Path) -> io::Result<File> {
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    let file = OpenOptions::new().read(true).custom_flags(flags).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

/// A row that is cut off is no JSON, and is passed over.
fn read_log(file: &File) -> io::Result<String> {
    let mut bytes = Vec::new();
    file.take(2 * DEFAULT_MAX_FILE_BYTES).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// How far the guest's clock is ahead of the Mac's, in nanoseconds. The guest reads its clock first as soon as
/// it has the command, so that is taken for the same moment. An older guest first starts its capture, which
/// makes it up to half a second too much. It reads its clock again at the command's end, and the result is only
/// sent after what the capture has to work out, so that time says little. But it can't be after the result came.
fn guest_ahead_ns(sync: &ClockSync, time: CommandTime) -> Option<i128> {
    let most = i128::from(sync.guest_start_ns) - i128::from(time.from_ns);
    let least = i128::from(sync.guest_end_ns) - i128::from(time.to_ns);
    let is_sane = sync.guest_start_ns != 0 && sync.guest_end_ns >= sync.guest_start_ns;
    (is_sane && least <= most).then_some(most)
}

#[cfg(test)]
fn add_rows(lens: &mut LensResult, rows: Rows, vm_name: &str, time: CommandTime, ahead: Option<i128>) {
    add_rows_with_gpu(lens, rows, None, None, &HostHandshake::default(), vm_name, time, None, ahead, false);
}

#[allow(clippy::too_many_arguments)]
fn add_rows_with_gpu(
    lens: &mut LensResult,
    rows: Rows,
    gpu_ring: Option<&ParsedGpuRing>,
    ring_error: Option<GpuRingError>,
    handshake: &HostHandshake,
    vm_name: &str,
    time: CommandTime,
    mach_bracket: Option<(u64, u64)>,
    ahead: Option<i128>,
    is_deep: bool,
) {
    let baseline_trusted = handshake.baseline_trusted();
    let refused_logs = if baseline_trusted { rows.refused_pipeline_logs() } else { Vec::new() };
    let join = gpu_ring.map(|ring| {
        let host_bracket = HostClockBracket {
            from_wall_ns: time.from_ns,
            to_wall_ns: time.to_ns,
            from_mach_ns: mach_bracket.map(|b| b.0),
            to_mach_ns: mach_bracket.map(|b| b.1),
        };
        join_gpu_with_handshake(
            &JoinInput {
                vm_name,
                clock_sync: lens.clock_sync.as_ref(),
                host_bracket,
                guest_events: &lens.lens_events,
                ring,
                refused_logs: &refused_logs,
                deep: is_deep,
            },
            handshake.to_join_info(),
        )
    });

    let empty_ids = HashSet::new();
    let matched_ids = join.as_ref().map_or(&empty_ids, |j| &j.matched_refused_ids);
    let vram = rows.vram();
    let (pipelines, presents, others, mut left_out) = if baseline_trusted {
        let (others, dropped) = rows.others(matched_ids);
        (rows.pipelines(), rows.presents(time), others, dropped)
    } else {
        // Without an acknowledged start (or `lens-events on`), no pre-command baseline exists:
        // keep only instantaneous non-fault/non-cumulative machine rows (`vm.pause`, `vram` cap).
        let (all_others, dropped) = rows.others(matched_ids);
        let safe_others =
            all_others.into_iter().filter(|row| row["kind"] == "vm.pause" || is_cap_exceeded(row)).collect();
        (None, None, safe_others, dropped)
    };
    let (refused, halts): (Vec<Value>, Vec<Value>) =
        others.into_iter().partition(|row| row["data"]["reason"] == REFUSED);

    let mut log_events = halts;
    log_events.extend(vram.clone().into_iter().chain(pipelines).chain(presents).chain(refused));
    for event in log_events.iter_mut().filter_map(Value::as_object_mut) {
        stamp(event, vm_name, ahead);
    }

    let mut events = log_events;
    if handshake.needs_status_event() {
        let guest_ts = ahead.and_then(|a| u64::try_from(i128::from(time.to_ns) + a).ok());
        let (id, reason, detail) = if let Some(why) = &handshake.ask_error {
            ("h-ask-err", "lens_ask_failed", why.clone())
        } else if let Some(why) = &handshake.flush_error {
            ("h-handshake", "end_flush_failed", format!("Could not request end-of-command flush: {why}"))
        } else if handshake.end_wait == Some(HandshakeWait::Incomplete) {
            (
                "h-handshake",
                "end_flush_incomplete",
                "Helper hit its drain limit or a write error before emptying the GPU row queue at command end."
                    .to_owned(),
            )
        } else if handshake.end_wait == Some(HandshakeWait::TimedOut) {
            (
                "h-handshake",
                "end_flush_timed_out",
                "Timed out waiting for helper to flush final logs and GPU rows after command end.".to_owned(),
            )
        } else if !baseline_trusted {
            (
                "h-handshake",
                "start_not_acknowledged",
                "Helper did not acknowledge Lens activation before command start; machine-log pipeline counts and faults are not known for this run.".to_owned(),
            )
        } else {
            (
                "h-handshake",
                "kosm_not_ready",
                "Kosmodrom GPU row drainer was not active during this command; GPU handshake was skipped."
                    .to_owned(),
            )
        };
        let mut data = Map::new();
        data.insert("reason".into(), json!(reason));
        data.insert("start_handshake".into(), json!(handshake.start_str()));
        data.insert("end_handshake".into(), json!(handshake.end_str()));
        if !baseline_trusted {
            data.insert("baseline".into(), json!("not_known"));
        }
        if !baseline_trusted || handshake.end_incomplete() {
            data.insert("complete".into(), json!(false));
        }
        data.insert("detail".into(), json!(detail));
        events.push(json!({
            "id": id,
            "ts_ns": time.to_ns,
            "guest_ts_ns": guest_ts,
            "source": "host",
            "vm": vm_name,
            "kind": STATUS_KIND,
            "pid": Value::Null,
            "proc": Value::Null,
            "data": Value::Object(data),
        }));
    }
    if let Some(j) = &join {
        events.extend(j.events.iter().cloned());
    } else if let Some(err) = ring_error.filter(|e| !matches!(e, GpuRingError::Empty)) {
        let guest_ts = ahead.and_then(|a| u64::try_from(i128::from(time.to_ns) + a).ok());
        let data = match err {
            GpuRingError::WrongVersion(found) => json!({
                "reason": "gpu_ring_version_mismatch",
                "found_version": found,
                "expected_version": LENS_GPU_VERSION,
                "detail": "Host helper wrote an incompatible lens-gpu.bin version; GPU row join was skipped.",
            }),
            other => json!({
                "reason": "gpu_ring_unreadable",
                "error": format!("{other:?}"),
                "detail": "Could not decode lens-gpu.bin cleanly; GPU row join was skipped.",
            }),
        };
        events.push(json!({
            "id": "h-ring-ver",
            "ts_ns": time.to_ns,
            "guest_ts_ns": guest_ts,
            "source": "host",
            "vm": vm_name,
            "kind": STATUS_KIND,
            "pid": Value::Null,
            "proc": Value::Null,
            "data": data,
        }));
    }

    let produced_way_pids: HashSet<u32> = join
        .as_ref()
        .map(|j| {
            j.events
                .iter()
                .filter(|e| e["kind"] == FRAME_WAY_KIND)
                .filter_map(|e| e["pid"].as_u64().and_then(|p| u32::try_from(p).ok()))
                .collect()
        })
        .unwrap_or_default();

    let (mut events, too_long) = pack_host_events(events, MOST_ROW_BYTES, MOST_BYTES);
    events.sort_by_key(ts_of);
    left_out += too_long;
    if let Some(digest) = &mut lens.lens_digest {
        add_to_digest(digest, &events, vram.as_ref(), join.as_ref());
    }

    // Strip raw guest `frame.way` rows ONLY for PIDs whose host `frame.way` summary survived
    // budget packing, and strip guest `frame.read` only when every produced `frame.way` PID survived.
    let kept_way_pids: HashSet<u32> = events
        .iter()
        .filter(|e| e["kind"] == FRAME_WAY_KIND)
        .filter_map(|e| e["pid"].as_u64().and_then(|p| u32::try_from(p).ok()))
        .collect();
    if !kept_way_pids.is_empty() {
        let drop_way = join.as_ref().is_some_and(|j| j.consumed_guest_frame_way);
        let drop_read = join.as_ref().is_some_and(|j| j.consumed_guest_frame_read)
            && !produced_way_pids.is_empty()
            && produced_way_pids.is_subset(&kept_way_pids);
        if drop_way || drop_read {
            strip_consumed_guest_way_and_read(&mut lens.lens_events, &kept_way_pids, drop_way, drop_read);
        }
    }

    // Always enforce guest event budgets (<= 48 KiB total, <= 4 KiB per item) even when the host
    // adds zero events, because guest payloads are untrusted.
    let (guest_packed, guest_dropped) =
        pack_events_with_limits(std::mem::take(&mut lens.lens_events), MOST_ROW_BYTES, GUEST_MOST_BYTES);
    lens.lens_events = guest_packed;
    left_out = left_out.saturating_add(guest_dropped.unwrap_or(0));

    lens.lens_events.extend(events);
    if left_out > 0 {
        lens.lens_events_dropped = Some(lens.lens_events_dropped.unwrap_or(0).saturating_add(left_out));
    }
}

/// Removes raw guest `frame.way` rows only for PIDs in `kept_way_pids`, and removes guest
/// `frame.read` rows when `drop_read` is true. Preserves raw rows for PIDs whose host `frame.way`
/// summary was evicted by the host byte budget.
fn strip_consumed_guest_way_and_read(
    guest_events: &mut Vec<Value>,
    kept_way_pids: &HashSet<u32>,
    drop_way: bool,
    drop_read: bool,
) {
    let mut kept = Vec::with_capacity(guest_events.len());
    for mut ev in guest_events.drain(..) {
        if ev["source"].as_str() == Some("host") {
            kept.push(ev);
            continue;
        }
        let kind = ev["kind"].as_str().unwrap_or("");
        if drop_read && kind == FRAME_READ_KIND {
            continue;
        }
        if drop_way && kind == FRAME_WAY_KIND {
            if let Some(rows) = ev["data"]["rows"].as_array_mut() {
                rows.retain(|row| {
                    let row_pid = row
                        .as_array()
                        .and_then(|a| a.first()?.as_u64())
                        .or_else(|| row.get("pid").and_then(Value::as_u64))
                        .and_then(|p| u32::try_from(p).ok());
                    row_pid.is_none_or(|p| !kept_way_pids.contains(&p))
                });
                if rows.is_empty() {
                    continue;
                }
            } else {
                let ev_pid = ev["pid"]
                    .as_u64()
                    .or_else(|| ev["data"]["pid"].as_u64())
                    .and_then(|p| u32::try_from(p).ok());
                if ev_pid.is_some_and(|p| kept_way_pids.contains(&p)) {
                    continue;
                }
            }
        }
        kept.push(ev);
    }
    *guest_events = kept;
}

/// Host priority tier so GPU halts, `render.fault`, `gpu.frames`, and deep summaries are never
/// evicted by high-volume `kosm_pipeline_refused` rows under `MOST_BYTES`.
fn host_event_priority(event: &Value) -> u8 {
    if is_halt(event) || is_cap_exceeded(event) {
        return 4;
    }
    match event["kind"].as_str().unwrap_or("") {
        RENDER_FAULT_KIND | STATUS_KIND => 4,
        GPU_FRAMES_KIND | VRAM_KIND | PIPELINES_KIND | PRESENT_KIND | "vm.pause" => 3,
        FRAME_WAY_KIND | GPU_PASSES_KIND => 2,
        FAULT_KIND if event["data"]["reason"] == REFUSED => 1,
        _ => 1,
    }
}

/// Scrubs and shrinks each host event via `pack_events_with_limits` (<= `max_item_bytes`), then
/// greedily keeps highest host-priority events within `max_total_bytes`.
fn pack_host_events(events: Vec<Value>, max_item_bytes: usize, max_total_bytes: usize) -> (Vec<Value>, u32) {
    struct Entry {
        idx: usize,
        priority: u8,
        size: usize,
        value: Value,
    }

    let mut dropped = 0u32;
    let mut items = Vec::with_capacity(events.len());
    for (idx, event) in events.into_iter().enumerate() {
        let (mut one, one_dropped) =
            pack_events_with_limits(vec![event], max_item_bytes, max_item_bytes.saturating_add(2));
        dropped = dropped.saturating_add(one_dropped.unwrap_or(0));
        if let Some(mut clean) = one.pop() {
            // If `pack_events_with_limits` truncated `frame.way.data.frames` to fit `max_item_bytes`,
            // recompute `data.traced` so it accurately reflects the surviving entry count.
            if clean["kind"] == FRAME_WAY_KIND
                && let Some(data) = clean["data"].as_object_mut()
                && let Some(len) = data.get("frames").and_then(Value::as_array).map(Vec::len)
            {
                data.insert("traced".into(), json!(len));
            }
            if let Ok(bytes) = serde_json::to_vec(&clean)
                && bytes.len() <= max_item_bytes
            {
                let priority = host_event_priority(&clean);
                items.push(Entry { idx, priority, size: bytes.len(), value: clean });
            }
        }
    }

    let total_len = if items.is_empty() {
        2
    } else {
        2 + items.iter().map(|e| e.size).sum::<usize>() + items.len().saturating_sub(1)
    };
    if total_len <= max_total_bytes {
        return (items.into_iter().map(|e| e.value).collect(), dropped);
    }

    items.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.idx.cmp(&b.idx)));
    let mut kept = Vec::new();
    let mut used = 2usize;
    for entry in items {
        let added = entry.size + usize::from(!kept.is_empty());
        if used + added <= max_total_bytes {
            used += added;
            kept.push(entry);
        } else {
            dropped = dropped.saturating_add(1);
        }
    }
    kept.sort_by_key(|e| e.idx);
    (kept.into_iter().map(|e| e.value).collect(), dropped)
}

/// Names the machine as the guest's events do, and says when it was on the guest's clock.
fn stamp(event: &mut Map<String, Value>, vm_name: &str, ahead: Option<i128>) {
    event.insert("vm".into(), vm_name.into());
    let ts_ns = event.get("ts_ns").and_then(Value::as_u64);
    let in_guest = ts_ns.zip(ahead).and_then(|(ts_ns, ahead)| u64::try_from(i128::from(ts_ns) + ahead).ok());
    event.insert("guest_ts_ns".into(), in_guest.into());
}

/// Whether the guest's work on the GPU was lost or came to a halt in it, and not only one thing was left out.
fn is_halt(event: &Value) -> bool {
    let reason = event["data"]["reason"].as_str().unwrap_or("");
    match event["kind"].as_str() {
        // The guest's program ended before its work did, as many do, or a window on the Mac is slow.
        Some(STALL_KIND) => !["kosm_close_timeout", "reader_fence_timeout"].contains(&reason),
        Some(FAULT_KIND) => {
            event["data"]["stopped"] == true
                || reason.ends_with("out_of_memory")
                || ["metal_", "guest_metal_", "guest_kosm_", "guest_context_", "vk_queue_"]
                    .iter()
                    .any(|start| reason.starts_with(start))
        }
        _ => false,
    }
}

fn add_to_digest(digest: &mut LensDigest, events: &[Value], vram: Option<&Value>, join: Option<&JoinOutput>) {
    let first = |is_it: fn(&Value) -> bool| events.iter().find(|event| is_it(event));
    if let Some(join) = join {
        if let Some(gpu) = join.digest_gpu {
            digest.gpu = Some(gpu);
        }
        if join.host_faults > 0 {
            let total = digest.faults.unwrap_or(0).saturating_add(join.host_faults);
            digest.faults = Some(total);
        }
    }
    if digest.signal.precedence() < LensSignal::GpuStall.precedence()
        && let Some(halt) = first(is_halt)
    {
        digest.signal = LensSignal::GpuStall;
        digest.primary_id = halt["id"].as_str().map(str::to_owned);
        digest.next = halt["kind"].as_str().map(|kind| format!("inspect {kind}"));
    } else if digest.signal.precedence() < LensSignal::VramCap.precedence()
        && let Some(cap) = first(is_cap_exceeded)
    {
        digest.signal = LensSignal::VramCap;
        digest.primary_id = cap["id"].as_str().map(str::to_owned);
        digest.next = Some(format!("inspect {VRAM_KIND}"));
    } else if digest.signal.precedence() < LensSignal::RenderFault.precedence()
        && join.is_some_and(|j| j.host_faults > 0)
        && let Some(fault) = first(|event| event["kind"] == RENDER_FAULT_KIND)
    {
        digest.signal = LensSignal::RenderFault;
        digest.primary_id = fault["id"].as_str().map(str::to_owned);
        digest.next = Some(format!("inspect {RENDER_FAULT_KIND}"));
    } else if digest.signal.precedence() <= LensSignal::Unknown.precedence()
        && let Some(refused) = first(|event| event["data"]["reason"] == REFUSED)
    {
        // Nothing stood out in the guest, which doesn't hear that its draws were left out.
        digest.primary_id = refused["id"].as_str().map(str::to_owned);
        digest.next = Some(format!("inspect {FAULT_KIND}"));
    }
    if let Some(vram) = vram {
        let mb = |field: &str| vram["data"][field].as_u64().map(|bytes| bytes / MIB);
        let in_guest = digest.vram.and_then(|vram| vram.peak_mb).unwrap_or(0);
        // The guest sees only what its kernel allocates. With Kosmodrom that is next to nothing, as the Mac
        // allocates the textures and buffers.
        if mb("peak_used_bytes").is_some_and(|peak| peak > in_guest) {
            digest.vram = Some(DigestVram {
                live_mb: mb("used_bytes"),
                peak_mb: mb("peak_used_bytes"),
                cap_mb: digest.vram.and_then(|vram| vram.cap_mb),
                source: Some(VramSource::HostMetal),
            });
        }
    }
    fit_digest(digest);
}

#[cfg(test)]
#[path = "host_lens_gpu_tests.rs"]
mod gpu_tests;
#[cfg(test)]
#[path = "host_lens_tests.rs"]
mod tests;
