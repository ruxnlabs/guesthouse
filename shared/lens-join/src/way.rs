// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Deep-only `frame.way` timeline builder: joins guest `frame.way` and `frame.read` events with
//! Mac `COMMIT`, `PART`, `WAIT`, `SHOW`, and `SHOWN` rows to trace the median frame and up to 5
//! slowest frames across all 8 stations without ever guessing missing links by timestamp.

use crate::clock::ClockModel;
use crate::guest_events::{GuestFrame, is_guest_kind};
use crate::intervals::{merge_intervals, round_hundredths_ms, round_hundredths_ms_signed, union_in_window};
use crate::passes::build_gpu_passes_events;
use crate::{CommitKey, is_valid_gpu_interval, make_host_event};
use guesthouse_lens_l0::{
    KOSM_HOST_LENS_COMMIT, KOSM_HOST_LENS_PART, KOSM_HOST_LENS_PASS, KOSM_HOST_LENS_SHOW,
    KOSM_HOST_LENS_SHOWN, KOSM_HOST_LENS_START_ESTIMATED, KOSM_HOST_LENS_WAIT, KosmLensRow,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Hard caps protecting the host from untrusted guest `frame.way` / `frame.read` payloads.
pub const MAX_FRAME_WAY_EVENTS: usize = 64;
pub const MAX_FRAME_WAY_ROWS_PER_EVENT: usize = 2048;
pub const MAX_TOTAL_FRAME_WAY_ROWS: usize = 16_384;
/// Number of slowest frames traced alongside the median frame in `frame.way`.
const MAX_SLOWEST_WAY_FRAMES: usize = 5;
const MAX_PASS_DUR_NS: u64 = 3_600_000_000_000;
const WINDOW_BEFORE_NS: u64 = 100_000_000;
const WINDOW_AFTER_NS: u64 = 200_000_000;

/// One parsed row from a guest `frame.way` event linking a DXGI present to a Kosmodrom commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestWayRow {
    pub pid: u32,
    pub frame: u64,
    pub present_start_qpc: u64,
    pub present_end_qpc: u64,
    pub ctx: u16,
    pub queue: u16,
    pub open_serial: u32,
    pub commit_no: u64,
}

/// Commit identity `(ctx, queue, open_serial, commit_no)` matching `frame.way`, `frame.read`,
/// `COMMIT`, `WAIT`, and `SHOW` rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProducerId {
    pub ctx: u16,
    pub queue: u16,
    pub open_serial: u32,
    pub commit_no: u64,
}

impl ProducerId {
    fn from_row(row: &KosmLensRow) -> Self {
        Self { ctx: row.ctx, queue: row.queue, open_serial: row.open_serial, commit_no: row.commit_no }
    }

    fn from_way(w: &GuestWayRow) -> Self {
        Self { ctx: w.ctx, queue: w.queue, open_serial: w.open_serial, commit_no: w.commit_no }
    }

    fn from_wait_target(row: &KosmLensRow) -> Self {
        let ctx = ((row.a >> 48) & 0xffff) as u16;
        let queue = ((row.a >> 32) & 0xffff) as u16;
        let open_serial = (row.a & 0xffff_ffff) as u32;
        Self { ctx, queue, open_serial, commit_no: row.b }
    }
}

/// One parsed row from a guest `frame.read` event linking a producer commit to a compositor
/// (DWM) reader commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestReadRow {
    pub producer: ProducerId,
    pub reader: ProducerId,
}

/// Output of deep-only join (`frame.way` and `gpu.passes`).
#[derive(Debug, Default)]
pub(crate) struct DeepOutput {
    pub events: Vec<Value>,
    /// True when guest `frame.way` events were parsed and replaced by host `frame.way` events.
    pub consumed_guest_frame_way: bool,
    /// True when guest `frame.read` events were parsed and replaced by host `frame.way` events.
    pub consumed_guest_frame_read: bool,
}

/// Context passed from `join_gpu` into deep event generation.
pub(crate) struct DeepContext<'a> {
    pub vm_name: &'a str,
    pub clock: &'a ClockModel,
    pub cmd_window: Option<(u64, u64)>,
    pub fallback_wall_ns: u64,
    pub guest_events: &'a [Value],
    pub frames_by_pid: &'a BTreeMap<u32, Vec<GuestFrame>>,
    pub merged_by_pid: &'a BTreeMap<u32, Vec<(u64, u64)>>,
    pub gpu_total_by_pid: &'a BTreeMap<u32, u64>,
    pub rows: &'a [(u32, KosmLensRow)],
    pub command_pids: &'a HashSet<u32>,
    pub fallback_pid: Option<u32>,
}

/// Parses guest `frame.way` events into per-PID rows. Accepts compact 8-element tuples, object
/// rows, and structure-of-arrays encodings.
pub fn decode_guest_frame_way(events: &[Value]) -> (BTreeMap<u32, Vec<GuestWayRow>>, bool) {
    let mut by_pid: BTreeMap<u32, Vec<GuestWayRow>> = BTreeMap::new();
    let mut seen_keys: HashSet<(u32, u64)> = HashSet::new();
    let mut total = 0usize;
    let mut saw_any_guest_event = false;

    for event in events.iter().filter(|e| is_guest_kind(e, "frame.way")).take(MAX_FRAME_WAY_EVENTS) {
        saw_any_guest_event = true;
        if total >= MAX_TOTAL_FRAME_WAY_ROWS {
            break;
        }
        let data = &event["data"];
        if let Some(rows) = data["rows"].as_array() {
            for item in rows.iter().take(MAX_FRAME_WAY_ROWS_PER_EVENT) {
                if total >= MAX_TOTAL_FRAME_WAY_ROWS {
                    break;
                }
                let parsed = parse_way_tuple(item).or_else(|| parse_way_object(item));
                if let Some(row) = parsed
                    && seen_keys.insert((row.pid, row.frame))
                {
                    by_pid.entry(row.pid).or_default().push(row);
                    total += 1;
                }
            }
        } else if let Some(frames) = data["frame"].as_array() {
            let (Some(ps), Some(pe), Some(ctx), Some(q), Some(os), Some(cno)) = (
                data["present_start_qpc"].as_array(),
                data["present_end_qpc"].as_array(),
                data["ctx"].as_array(),
                data["queue"].as_array(),
                data["open_serial"].as_array(),
                data["commit_no"].as_array(),
            ) else {
                continue;
            };
            let len = frames
                .len()
                .min(ps.len())
                .min(pe.len())
                .min(ctx.len())
                .min(q.len())
                .min(os.len())
                .min(cno.len())
                .min(MAX_FRAME_WAY_ROWS_PER_EVENT);
            let scalar_pid = data["pid"].as_u64().or_else(|| event["pid"].as_u64());
            let pid_arr = data["pid"].as_array();
            for i in 0..len {
                if total >= MAX_TOTAL_FRAME_WAY_ROWS {
                    break;
                }
                let pid_u64 = pid_arr.and_then(|a| a.get(i)?.as_u64()).or(scalar_pid);
                if let Some(row) = validate_way_row(
                    pid_u64,
                    frames[i].as_u64(),
                    ps[i].as_u64(),
                    pe[i].as_u64(),
                    ctx[i].as_u64(),
                    q[i].as_u64(),
                    os[i].as_u64(),
                    cno[i].as_u64(),
                ) && seen_keys.insert((row.pid, row.frame))
                {
                    by_pid.entry(row.pid).or_default().push(row);
                    total += 1;
                }
            }
        }
    }

    for rows in by_pid.values_mut() {
        rows.sort_by_key(|r| (r.frame, r.present_start_qpc));
    }
    (by_pid, saw_any_guest_event)
}

/// Parses guest `frame.read` events:
/// `{"rows": [[producer_ctx, producer_open_serial, producer_queue, producer_commit_no,
///             reader_ctx, reader_open_serial, reader_queue, reader_commit_no], ...]}`.
pub fn decode_guest_frame_read(events: &[Value]) -> (Vec<GuestReadRow>, bool) {
    let mut out = Vec::new();
    let mut saw_any = false;

    for event in events.iter().filter(|e| is_guest_kind(e, "frame.read")).take(MAX_FRAME_WAY_EVENTS) {
        saw_any = true;
        if out.len() >= MAX_TOTAL_FRAME_WAY_ROWS {
            break;
        }
        let Some(rows) = event["data"]["rows"].as_array() else {
            continue;
        };
        for item in rows.iter().take(MAX_FRAME_WAY_ROWS_PER_EVENT) {
            if out.len() >= MAX_TOTAL_FRAME_WAY_ROWS {
                break;
            }
            if let Some(row) = parse_read_tuple(item).or_else(|| parse_read_object(item)) {
                out.push(row);
            }
        }
    }
    (out, saw_any)
}

fn parse_read_tuple(item: &Value) -> Option<GuestReadRow> {
    let arr = item.as_array()?;
    if arr.len() < 8 {
        return None;
    }
    validate_read_row(
        arr[0].as_u64(),
        arr[1].as_u64(),
        arr[2].as_u64(),
        arr[3].as_u64(),
        arr[4].as_u64(),
        arr[5].as_u64(),
        arr[6].as_u64(),
        arr[7].as_u64(),
    )
}

fn parse_read_object(item: &Value) -> Option<GuestReadRow> {
    let obj = item.as_object()?;
    validate_read_row(
        obj.get("producer_ctx").and_then(Value::as_u64),
        obj.get("producer_open_serial").and_then(Value::as_u64),
        obj.get("producer_queue").and_then(Value::as_u64),
        obj.get("producer_commit_no").and_then(Value::as_u64),
        obj.get("reader_ctx").and_then(Value::as_u64),
        obj.get("reader_open_serial").and_then(Value::as_u64),
        obj.get("reader_queue").and_then(Value::as_u64),
        obj.get("reader_commit_no").and_then(Value::as_u64),
    )
}

#[allow(clippy::too_many_arguments)]
fn validate_read_row(
    p_ctx: Option<u64>,
    p_open_serial: Option<u64>,
    p_queue: Option<u64>,
    p_commit_no: Option<u64>,
    r_ctx: Option<u64>,
    r_open_serial: Option<u64>,
    r_queue: Option<u64>,
    r_commit_no: Option<u64>,
) -> Option<GuestReadRow> {
    let producer = ProducerId {
        ctx: u16::try_from(p_ctx?).ok()?,
        open_serial: u32::try_from(p_open_serial?).ok()?,
        queue: u16::try_from(p_queue?).ok()?,
        commit_no: p_commit_no.filter(|&c| c > 0)?,
    };
    let reader = ProducerId {
        ctx: u16::try_from(r_ctx?).ok()?,
        open_serial: u32::try_from(r_open_serial?).ok()?,
        queue: u16::try_from(r_queue?).ok()?,
        commit_no: r_commit_no.filter(|&c| c > 0)?,
    };
    Some(GuestReadRow { producer, reader })
}

fn parse_way_tuple(item: &Value) -> Option<GuestWayRow> {
    let arr = item.as_array()?;
    if arr.len() < 8 {
        return None;
    }
    validate_way_row(
        arr[0].as_u64(),
        arr[1].as_u64(),
        arr[2].as_u64(),
        arr[3].as_u64(),
        arr[4].as_u64(),
        arr[5].as_u64(),
        arr[6].as_u64(),
        arr[7].as_u64(),
    )
}

fn parse_way_object(item: &Value) -> Option<GuestWayRow> {
    let obj = item.as_object()?;
    validate_way_row(
        obj.get("pid").and_then(Value::as_u64),
        obj.get("frame").and_then(Value::as_u64),
        obj.get("present_start_qpc").and_then(Value::as_u64),
        obj.get("present_end_qpc").and_then(Value::as_u64),
        obj.get("ctx").and_then(Value::as_u64),
        obj.get("queue").and_then(Value::as_u64),
        obj.get("open_serial").and_then(Value::as_u64),
        obj.get("commit_no").and_then(Value::as_u64),
    )
}

#[allow(clippy::too_many_arguments)]
fn validate_way_row(
    pid: Option<u64>,
    frame: Option<u64>,
    present_start_qpc: Option<u64>,
    present_end_qpc: Option<u64>,
    ctx: Option<u64>,
    queue: Option<u64>,
    open_serial: Option<u64>,
    commit_no: Option<u64>,
) -> Option<GuestWayRow> {
    let pid = u32::try_from(pid?).ok().filter(|&p| p > 0)?;
    let frame = frame?;
    let present_start_qpc = present_start_qpc?;
    let present_end_qpc = present_end_qpc?;
    if present_end_qpc > 0 && present_end_qpc < present_start_qpc {
        return None;
    }
    let ctx = u16::try_from(ctx?).ok()?;
    let queue = u16::try_from(queue?).ok()?;
    let open_serial = u32::try_from(open_serial?).ok()?;
    let commit_no = commit_no?;
    Some(GuestWayRow { pid, frame, present_start_qpc, present_end_qpc, ctx, queue, open_serial, commit_no })
}

struct DeepIndex {
    commits_by_prod: HashMap<ProducerId, Vec<(u32, KosmLensRow)>>,
    commits_by_key: HashMap<CommitKey, KosmLensRow>,
    parts_by_key: HashMap<CommitKey, Vec<KosmLensRow>>,
    waits_by_producer: HashMap<(u32, ProducerId), Vec<KosmLensRow>>,
    shows_by_prod: HashMap<(u32, ProducerId), KosmLensRow>,
    shows_by_commit: HashMap<(u32, u64), Vec<KosmLensRow>>,
    showns_by_seq: HashMap<(u32, u64), KosmLensRow>,
    unmeasured_by_pid: BTreeMap<u32, u64>,
    passes_by_pid: BTreeMap<u32, Vec<KosmLensRow>>,
}

impl DeepIndex {
    fn build(rows: &[(u32, KosmLensRow)], cmd_window: Option<(u64, u64)>) -> Self {
        let mut idx = Self {
            commits_by_prod: HashMap::new(),
            commits_by_key: HashMap::new(),
            parts_by_key: HashMap::new(),
            waits_by_producer: HashMap::new(),
            shows_by_prod: HashMap::new(),
            shows_by_commit: HashMap::new(),
            showns_by_seq: HashMap::new(),
            unmeasured_by_pid: BTreeMap::new(),
            passes_by_pid: BTreeMap::new(),
        };
        for &(epoch, row) in rows {
            if !row_in_deep_window(&row, cmd_window) {
                continue;
            }
            match row.kind {
                KOSM_HOST_LENS_COMMIT => {
                    let key = CommitKey::from_row(epoch, &row);
                    idx.commits_by_key.insert(key, row);
                    idx.commits_by_prod.entry(ProducerId::from_row(&row)).or_default().push((epoch, row));
                    if row.op > 0 {
                        *idx.unmeasured_by_pid.entry(row.pid).or_insert(0) += u64::from(row.op);
                    }
                }
                KOSM_HOST_LENS_PART => {
                    idx.parts_by_key.entry(CommitKey::from_row(epoch, &row)).or_default().push(row);
                }
                KOSM_HOST_LENS_WAIT => {
                    let prod = ProducerId::from_wait_target(&row);
                    if prod.commit_no > 0 {
                        idx.waits_by_producer.entry((epoch, prod)).or_default().push(row);
                    }
                }
                KOSM_HOST_LENS_SHOW if row.commit_no > 0 => {
                    idx.shows_by_prod.entry((epoch, ProducerId::from_row(&row))).or_insert(row);
                    idx.shows_by_commit.entry((epoch, row.commit_no)).or_default().push(row);
                }
                KOSM_HOST_LENS_SHOWN if row.a > 0 => {
                    idx.showns_by_seq.insert((epoch, row.a), row);
                }
                KOSM_HOST_LENS_PASS
                    if row.t[0] > 0 && row.t[2] > row.t[0] && (row.t[2] - row.t[0]) <= MAX_PASS_DUR_NS =>
                {
                    idx.passes_by_pid.entry(row.pid).or_default().push(row);
                }
                _ => {}
            }
        }
        idx
    }

    fn find_commit(&self, prod: ProducerId, ref_mach: u64) -> Option<(u32, KosmLensRow)> {
        let list = self.commits_by_prod.get(&prod)?;
        list.iter().copied().min_by_key(|(_, row)| {
            let t = [row.t[0], row.t[2], row.t[3]].into_iter().find(|&x| x > 0).unwrap_or(0);
            t.abs_diff(ref_mach)
        })
    }

    fn find_commit_in_epoch(&self, epoch: u32, prod: ProducerId) -> Option<KosmLensRow> {
        self.commits_by_key
            .get(&CommitKey {
                epoch,
                ctx: prod.ctx,
                queue: prod.queue,
                open_serial: prod.open_serial,
                commit_no: prod.commit_no,
            })
            .copied()
    }

    fn find_show(&self, epoch: u32, prod: ProducerId, fallback_pid: u32) -> Option<KosmLensRow> {
        self.shows_by_prod.get(&(epoch, prod)).copied().or_else(|| {
            self.shows_by_commit.get(&(epoch, prod.commit_no)).and_then(|list| {
                list.iter()
                    .find(|s| {
                        s.pid == fallback_pid
                            && s.ctx == prod.ctx
                            && (s.open_serial == 0 || s.open_serial == prod.open_serial)
                    })
                    .copied()
            })
        })
    }

    fn commit_gpu_union(&self, epoch: u32, commit: &KosmLensRow) -> (Option<u64>, Option<u64>, u64, usize) {
        let key = CommitKey::from_row(epoch, commit);
        let parts = self.parts_by_key.get(&key).map(Vec::as_slice).unwrap_or(&[]);
        let mut intervals = Vec::with_capacity(parts.len() + 1);
        for p in parts {
            if is_valid_gpu_interval(p.t[3], p.t[4]) {
                intervals.push((p.t[3], p.t[4]));
            }
        }
        if is_valid_gpu_interval(commit.t[3], commit.t[4]) {
            intervals.push((commit.t[3], commit.t[4]));
        }
        let merged = merge_intervals(intervals);
        let gpu_start = merged.first().map(|&(s, _)| s);
        let gpu_end = merged.last().map(|&(_, e)| e);
        let gpu_ns: u64 = merged.iter().map(|&(s, e)| e - s).sum();
        (gpu_start, gpu_end, gpu_ns, parts.len())
    }
}

/// Per-PID reader analysis built from `frame.read` rows.
struct PidReadState {
    /// Producer commit -> earliest reader commit (if DWM sampled a static frame multiple times,
    /// the earliest commit is the first time the frame was shown).
    reader_by_prod: HashMap<ProducerId, ProducerId>,
    /// Frames that share the same reader commit as another frame (never shown on their own).
    shared_reader_frames: HashSet<u64>,
    /// Highest frame number of this PID that matched a `frame.read` entry.
    max_read_frame: Option<u64>,
}

impl PidReadState {
    fn build(way_rows: &[GuestWayRow], read_rows: &[GuestReadRow]) -> Self {
        let mut reader_by_prod: HashMap<ProducerId, ProducerId> = HashMap::new();
        for &r in read_rows {
            reader_by_prod
                .entry(r.producer)
                .and_modify(|cur| {
                    if r.reader.commit_no < cur.commit_no {
                        *cur = r.reader;
                    }
                })
                .or_insert(r.reader);
        }

        // Map each reader commit to every frame of this PID that points to it.
        let mut frames_per_reader: HashMap<ProducerId, Vec<u64>> = HashMap::new();
        let mut max_read_frame: Option<u64> = None;
        for w in way_rows {
            let prod = ProducerId::from_way(w);
            if let Some(&reader) = reader_by_prod.get(&prod) {
                frames_per_reader.entry(reader).or_default().push(w.frame);
                max_read_frame = Some(max_read_frame.map_or(w.frame, |m| m.max(w.frame)));
            }
        }

        // If two or more frames share the same reader commit, none of them was shown by itself as
        // a distinct frame; mark those frames so they report "not_shown" if a later frame was read.
        let mut shared_reader_frames = HashSet::new();
        for frames in frames_per_reader.values() {
            if frames.len() > 1 {
                for &f in frames {
                    shared_reader_frames.insert(f);
                }
            }
        }

        Self { reader_by_prod, shared_reader_frames, max_read_frame }
    }
}

/// Builds deep-only `frame.way` and `gpu.passes` events.
pub(crate) fn build_deep_events(
    ctx: &DeepContext<'_>,
    next_id: &mut impl FnMut(&str) -> String,
) -> DeepOutput {
    let mut out = DeepOutput::default();
    let (way_by_pid, saw_guest_way) = decode_guest_frame_way(ctx.guest_events);
    let (read_rows, saw_guest_read) = decode_guest_frame_read(ctx.guest_events);
    let index = DeepIndex::build(ctx.rows, ctx.cmd_window);

    let mut way_pids: Vec<u32> = ctx.frames_by_pid.keys().copied().collect();
    for &pid in way_by_pid.keys() {
        if !way_pids.contains(&pid) {
            way_pids.push(pid);
        }
    }
    way_pids.sort_unstable();

    let mut emitted_any_way = false;
    for pid in way_pids {
        let frames = ctx.frames_by_pid.get(&pid).map(Vec::as_slice).unwrap_or(&[]);
        let way_rows = way_by_pid.get(&pid).map(Vec::as_slice).unwrap_or(&[]);
        if frames.is_empty() && way_rows.is_empty() {
            continue;
        }
        let pid_intervals = ctx.merged_by_pid.get(&pid).map(Vec::as_slice).unwrap_or(&[]);
        let read_state = PidReadState::build(way_rows, &read_rows);
        let selected = select_frames_to_trace(frames, way_rows, ctx.clock);
        if selected.is_empty() {
            continue;
        }

        let mut traced = Vec::with_capacity(selected.len());
        let mut last_ts_mach = 0u64;
        for cand in selected {
            last_ts_mach = last_ts_mach.max(cand.present_start_mach.or(cand.frame_end_mach).unwrap_or(0));
            traced.push(build_frame_trace(&cand, pid_intervals, &index, &read_state));
        }

        let ts_wall =
            ctx.clock.mach_to_wall_ns(last_ts_mach).filter(|&t| t > 0).unwrap_or(ctx.fallback_wall_ns);
        out.events.push(make_host_event(
            next_id("fw"),
            ts_wall,
            ctx.clock.host_wall_to_guest_ns(ts_wall),
            ctx.vm_name,
            "frame.way",
            Some(pid),
            json!({
                "pid": pid,
                "traced": traced.len(),
                "frames": traced,
            }),
        ));
        emitted_any_way = true;
    }
    out.consumed_guest_frame_way = saw_guest_way && emitted_any_way;
    out.consumed_guest_frame_read = saw_guest_read && emitted_any_way;

    out.events.extend(build_gpu_passes_events(ctx, &index.passes_by_pid, &index.unmeasured_by_pid, next_id));
    out
}

#[derive(Debug, Clone)]
struct FrameCandidate {
    frame: u64,
    pick: &'static str,
    rank_dur_ns: u64,
    frame_start_mach: Option<u64>,
    frame_end_mach: Option<u64>,
    present_start_mach: Option<u64>,
    present_end_mach: Option<u64>,
    way: Option<GuestWayRow>,
}

fn select_frames_to_trace(
    frames: &[GuestFrame],
    way_rows: &[GuestWayRow],
    clock: &ClockModel,
) -> Vec<FrameCandidate> {
    let frame_by_no: HashMap<u64, GuestFrame> = frames.iter().map(|f| (f.frame, *f)).collect();
    let mut pool: Vec<FrameCandidate> = if !way_rows.is_empty() {
        way_rows
            .iter()
            .filter_map(|&w| {
                let ps_mach = clock.qpc_to_mach_ns(w.present_start_qpc)?;
                let pe_mach =
                    if w.present_end_qpc > 0 { clock.qpc_to_mach_ns(w.present_end_qpc) } else { None };
                let gf = frame_by_no.get(&w.frame).copied();
                let rank_dur_ns = gf
                    .map(|f| f.dur_ns)
                    .or_else(|| pe_mach.map(|pe| pe.saturating_sub(ps_mach)))
                    .unwrap_or(0);
                Some(FrameCandidate {
                    frame: w.frame,
                    pick: "slowest",
                    rank_dur_ns,
                    frame_start_mach: gf.map(|f| f.start_mach_ns),
                    frame_end_mach: gf.map(|f| f.end_mach_ns),
                    present_start_mach: Some(ps_mach),
                    present_end_mach: pe_mach,
                    way: Some(w),
                })
            })
            .collect()
    } else {
        frames
            .iter()
            .map(|&f| FrameCandidate {
                frame: f.frame,
                pick: "slowest",
                rank_dur_ns: f.dur_ns,
                frame_start_mach: Some(f.start_mach_ns),
                frame_end_mach: Some(f.end_mach_ns),
                present_start_mach: None,
                present_end_mach: None,
                way: None,
            })
            .collect()
    };

    if pool.is_empty() {
        return Vec::new();
    }

    let mut by_dur: Vec<usize> = (0..pool.len()).collect();
    by_dur.sort_by_key(|&i| (pool[i].rank_dur_ns, pool[i].frame));
    let median_idx = by_dur[by_dur.len() / 2];

    let mut chosen = Vec::with_capacity(1 + MAX_SLOWEST_WAY_FRAMES);
    let mut seen = HashSet::new();
    pool[median_idx].pick = "median";
    seen.insert(pool[median_idx].frame);
    chosen.push(median_idx);

    for &idx in by_dur.iter().rev() {
        if chosen.len() > MAX_SLOWEST_WAY_FRAMES {
            break;
        }
        if seen.insert(pool[idx].frame) {
            pool[idx].pick = "slowest";
            chosen.push(idx);
        }
    }
    chosen.into_iter().map(|i| pool[i].clone()).collect()
}

fn build_frame_trace(
    cand: &FrameCandidate,
    pid_intervals: &[(u64, u64)],
    index: &DeepIndex,
    read_state: &PidReadState,
) -> Value {
    let origin = cand.frame_start_mach.or(cand.present_start_mach).unwrap_or(0);
    let rel_ms = |ts: u64| round_hundredths_ms_signed(i128::from(ts) - i128::from(origin));

    let game_station = match (cand.frame_start_mach, cand.present_start_mach.or(cand.frame_end_mach)) {
        (Some(start), Some(end)) if end >= start => json!({
            "start_ms": rel_ms(start),
            "dur_ms": round_hundredths_ms(end - start),
        }),
        _ => missing_station("not_known", "no_prev_present"),
    };

    let present_station = match (cand.present_start_mach, cand.present_end_mach) {
        (Some(ps), Some(pe)) if pe >= ps => json!({
            "start_ms": rel_ms(ps),
            "dur_ms": round_hundredths_ms(pe - ps),
        }),
        _ => missing_station("not_known", "no_present_call"),
    };

    let matched_commit = cand
        .way
        .and_then(|w| index.find_commit(ProducerId::from_way(&w), cand.present_start_mach.unwrap_or(0)));
    let frame_gpu_ns = match (cand.frame_start_mach, cand.frame_end_mach) {
        (Some(s), Some(e)) if e > s => Some(union_in_window(pid_intervals, s, e)),
        _ => None,
    };

    let (handed, encoding, gpu_wait, gpu, comp, shown) = if let Some((epoch, commit)) = matched_commit {
        let key = CommitKey::from_row(epoch, &commit);
        let parts = index.parts_by_key.get(&key).map(Vec::as_slice).unwrap_or(&[]);

        // Station 3: handed to Kosmodrom (signed offset from Present_Start preserved without clamping).
        let handed = if commit.t[0] > 0 {
            let mut obj = Map::new();
            obj.insert("start_ms".into(), json!(rel_ms(commit.t[0])));
            if commit.t[1] >= commit.t[0] && commit.t[1] > 0 {
                obj.insert("dur_ms".into(), json!(round_hundredths_ms(commit.t[1] - commit.t[0])));
            } else if let Some(ps) = cand.present_start_mach {
                obj.insert(
                    "dur_ms".into(),
                    json!(round_hundredths_ms_signed(i128::from(commit.t[0]) - i128::from(ps))),
                );
            }
            if let Some(ps) = cand.present_start_mach {
                obj.insert(
                    "from_present_ms".into(),
                    json!(round_hundredths_ms_signed(i128::from(commit.t[0]) - i128::from(ps))),
                );
            }
            Value::Object(obj)
        } else {
            missing_station("not_known", "no_ring_read")
        };

        let earliest_submit =
            parts.iter().map(|p| p.t[2]).chain(std::iter::once(commit.t[2])).filter(|&t| t > 0).min();
        let (earliest_gpu_start, latest_gpu_end, commit_gpu_ns, part_count) =
            index.commit_gpu_union(epoch, &commit);

        let encoding = if commit.t[1] > 0 && commit.t[2] >= commit.t[1] {
            json!({
                "start_ms": rel_ms(commit.t[1]),
                "dur_ms": round_hundredths_ms(commit.t[2] - commit.t[1]),
            })
        } else {
            missing_station("not_known", "no_encode_time")
        };

        let gpu_wait = match (earliest_submit, earliest_gpu_start) {
            (Some(sub), Some(gs)) => json!({
                "start_ms": rel_ms(sub),
                "dur_ms": round_hundredths_ms_signed(i128::from(gs) - i128::from(sub)),
            }),
            _ => missing_station("not_known", "no_gpu_start"),
        };

        let gpu = if let Some(gs) = earliest_gpu_start {
            let mut obj = Map::new();
            obj.insert("start_ms".into(), json!(rel_ms(gs)));
            obj.insert("dur_ms".into(), json!(round_hundredths_ms(commit_gpu_ns)));
            if let Some(fg) = frame_gpu_ns {
                obj.insert("frame_gpu_ms".into(), json!(round_hundredths_ms(fg)));
            }
            let expected_parts = (commit.what & !KOSM_HOST_LENS_START_ESTIMATED) as usize;
            if expected_parts > 0 {
                obj.insert("parts".into(), json!(part_count));
                if expected_parts > part_count {
                    obj.insert("parts_lost".into(), json!(expected_parts - part_count));
                }
            }
            Value::Object(obj)
        } else {
            missing_station("not_known", "no_gpu_time")
        };

        let (comp, shown) =
            build_comp_and_shown(cand, epoch, &commit, latest_gpu_end, origin, index, read_state);
        (handed, encoding, gpu_wait, gpu, comp, shown)
    } else {
        let gpu = match frame_gpu_ns {
            Some(fg) => json!({
                "missing": true,
                "status": "not_known",
                "reason": "no_commit_link",
                "frame_gpu_ms": round_hundredths_ms(fg),
            }),
            None => missing_station("not_known", "no_commit_link"),
        };
        (
            missing_station("not_known", "no_commit_link"),
            missing_station("not_known", "no_commit_link"),
            missing_station("not_known", "no_commit_link"),
            gpu,
            missing_station("not_known", "no_commit_link"),
            missing_station("not_known", "no_commit_link"),
        )
    };

    json!({
        "frame": cand.frame,
        "pick": cand.pick,
        "frame_ms": round_hundredths_ms(cand.rank_dur_ns),
        "stations": {
            "game": game_station,
            "present": present_station,
            "handed_to_kosm": handed,
            "encoding": encoding,
            "gpu_wait": gpu_wait,
            "gpu": gpu,
            "composition": comp,
            "shown": shown,
        }
    })
}

fn build_comp_and_shown(
    cand: &FrameCandidate,
    epoch: u32,
    commit: &KosmLensRow,
    game_gpu_end: Option<u64>,
    origin: u64,
    index: &DeepIndex,
    read_state: &PidReadState,
) -> (Value, Value) {
    let rel_ms = |ts: u64| round_hundredths_ms_signed(i128::from(ts) - i128::from(origin));
    let prod_id = ProducerId::from_row(commit);
    let later_frame_was_read = read_state.max_read_frame.is_some_and(|m| m > cand.frame);

    // 1. Check `frame.read` link (DWM's driver reported which producer commit it read).
    if let Some(&reader_id) = read_state.reader_by_prod.get(&prod_id) {
        if read_state.shared_reader_frames.contains(&cand.frame) {
            let status = if later_frame_was_read { "not_shown" } else { "not_known" };
            return (
                missing_station(status, "shared_reader_commit"),
                missing_station(status, "shared_reader_commit"),
            );
        }
        let reader_commit = index.find_commit_in_epoch(epoch, reader_id);
        let comp = if let Some(rc) = reader_commit {
            let (_, r_gpu_end, r_gpu_ns, _) = index.commit_gpu_union(epoch, &rc);
            let start = rc.t[0];
            let end = r_gpu_end.or((rc.t[4] > 0).then_some(rc.t[4])).unwrap_or(start);
            let mut obj = Map::new();
            if start > 0 {
                obj.insert("start_ms".into(), json!(rel_ms(start)));
                obj.insert("dur_ms".into(), json!(round_hundredths_ms(end.saturating_sub(start))));
                if let Some(ge) = game_gpu_end {
                    obj.insert(
                        "after_gpu_ms".into(),
                        json!(round_hundredths_ms_signed(i128::from(start) - i128::from(ge))),
                    );
                }
            }
            obj.insert("pid".into(), json!(rc.pid));
            if r_gpu_ns > 0 {
                obj.insert("gpu_ms".into(), json!(round_hundredths_ms(r_gpu_ns)));
            }
            Value::Object(obj)
        } else {
            missing_station("not_known", "reader_commit_missing")
        };

        let reader_pid = reader_commit.map_or(0, |rc| rc.pid);
        let shown = match index.find_show(epoch, reader_id, reader_pid) {
            Some(show) => build_shown_station(show, epoch, cand.present_start_mach, origin, index),
            None => missing_station("not_known", "no_show_link"),
        };
        return (comp, shown);
    }

    // 2. Fallback: explicit Kosmodrom `WAIT` row from another context waiting on this commit.
    let comp_wait = index
        .waits_by_producer
        .get(&(epoch, prod_id))
        .and_then(|list| list.iter().find(|w| w.ctx != commit.ctx || w.pid != commit.pid).copied());
    if let Some(wait_row) = comp_wait {
        let consumer_id = ProducerId::from_row(&wait_row);
        let c_commit = index.find_commit_in_epoch(epoch, consumer_id);
        let (_, c_gpu_end, c_gpu_ns, _) =
            c_commit.as_ref().map_or((None, None, 0, 0), |cc| index.commit_gpu_union(epoch, cc));
        let start = if wait_row.t[0] > 0 { wait_row.t[0] } else { c_commit.map_or(0, |cc| cc.t[0]) };
        let end = c_gpu_end.or_else(|| c_commit.map(|cc| cc.t[4]).filter(|&t| t > 0)).unwrap_or(start);
        let mut obj = Map::new();
        if start > 0 {
            obj.insert("start_ms".into(), json!(rel_ms(start)));
            obj.insert("dur_ms".into(), json!(round_hundredths_ms(end.saturating_sub(start))));
        }
        obj.insert("pid".into(), json!(wait_row.pid));
        if c_gpu_ns > 0 {
            obj.insert("gpu_ms".into(), json!(round_hundredths_ms(c_gpu_ns)));
        }
        let shown = index
            .find_show(epoch, consumer_id, wait_row.pid)
            .map(|show| build_shown_station(show, epoch, cand.present_start_mach, origin, index))
            .unwrap_or_else(|| missing_station("not_known", "no_show_link"));
        return (Value::Object(obj), shown);
    }

    // 3. Direct-flip check: SHOW directly naming the game's own commit.
    if let Some(show) = index.find_show(epoch, prod_id, commit.pid) {
        return (
            missing_station("not_known", "direct_flip"),
            build_shown_station(show, epoch, cand.present_start_mach, origin, index),
        );
    }

    // 4. No reader/wait/show link: report "not_shown" only if a later frame was read, else "not_known".
    let status = if later_frame_was_read { "not_shown" } else { "not_known" };
    (missing_station(status, "no_reader_link"), missing_station(status, "no_show_link"))
}

fn build_shown_station(
    show: KosmLensRow,
    epoch: u32,
    present_start: Option<u64>,
    origin: u64,
    index: &DeepIndex,
) -> Value {
    let rel_ms = |ts: u64| round_hundredths_ms_signed(i128::from(ts) - i128::from(origin));
    if let Some(shown_row) = index.showns_by_seq.get(&(epoch, show.a)) {
        let mut obj = Map::new();
        if show.t[0] > 0 {
            obj.insert("start_ms".into(), json!(rel_ms(show.t[0])));
        }
        if shown_row.t[0] >= show.t[0] && show.t[0] > 0 {
            obj.insert("dur_ms".into(), json!(round_hundredths_ms(shown_row.t[0] - show.t[0])));
        }
        if let Some(ps) = present_start
            && shown_row.t[0] > 0
        {
            obj.insert(
                "from_present_ms".into(),
                json!(round_hundredths_ms_signed(i128::from(shown_row.t[0]) - i128::from(ps))),
            );
        }
        if shown_row.b == 0 {
            obj.insert("refused".into(), json!(true));
        }
        Value::Object(obj)
    } else if show.t[0] > 0 {
        json!({
            "start_ms": rel_ms(show.t[0]),
            "missing": true,
            "status": "not_known",
            "reason": "no_shown_reply",
        })
    } else {
        missing_station("not_known", "no_show_link")
    }
}

fn missing_station(status: &str, reason: &str) -> Value {
    json!({ "missing": true, "status": status, "reason": reason })
}

fn row_in_deep_window(row: &KosmLensRow, window: Option<(u64, u64)>) -> bool {
    let Some((from, to)) = window else {
        return true;
    };
    let lo = from.saturating_sub(WINDOW_BEFORE_NS);
    let hi = to.saturating_add(WINDOW_AFTER_NS);
    match row.kind {
        KOSM_HOST_LENS_COMMIT => {
            if is_valid_gpu_interval(row.t[3], row.t[4]) {
                row.t[3] < hi && row.t[4] > lo
            } else {
                let ts = [row.t[2], row.t[1], row.t[0]].into_iter().find(|&t| t > 0).unwrap_or(0);
                ts == 0 || (lo..=hi).contains(&ts)
            }
        }
        KOSM_HOST_LENS_PART => {
            if is_valid_gpu_interval(row.t[3], row.t[4]) {
                row.t[3] < hi && row.t[4] > lo
            } else {
                row.t[2] == 0 || (lo..=hi).contains(&row.t[2])
            }
        }
        KOSM_HOST_LENS_PASS => row.t[0] > 0 && row.t[2] > row.t[0] && row.t[0] < hi && row.t[2] > lo,
        KOSM_HOST_LENS_WAIT | KOSM_HOST_LENS_SHOW | KOSM_HOST_LENS_SHOWN => {
            row.t[0] == 0 || (lo..=hi).contains(&row.t[0])
        }
        _ => false,
    }
}
