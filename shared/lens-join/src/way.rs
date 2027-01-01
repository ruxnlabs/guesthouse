// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Deep-only `frame.way` timeline builder: ranks ALL measured frames from `frame.times` (nearest-
//! rank p50 median + up to 5 slowest), traces every selected frame that has a guest `frame.way`
//! row across all 8 stations with full 5-tuple `(pid, ctx, open_serial, queue, commit_no)` + epoch
//! matching, and marks unsampled selected frames honestly as `"not_traced"` rather than dropping
//! them or substituting another frame.

use crate::clock::ClockModel;
use crate::guest_events::GuestFrame;
use crate::intervals::{merge_intervals, round_hundredths_ms, round_hundredths_ms_signed, union_in_window};
use crate::passes::build_gpu_passes_events;
pub use crate::way_decode::{
    GuestReadRow, GuestWayRow, MAX_FRAME_WAY_EVENTS, MAX_FRAME_WAY_ROWS_PER_EVENT, MAX_TOTAL_FRAME_WAY_ROWS,
    ProducerId, decode_guest_frame_read, decode_guest_frame_way,
};
use crate::{CommitKey, is_valid_gpu_interval, make_host_event};
use guesthouse_lens_l0::{
    KOSM_HOST_LENS_COMMIT, KOSM_HOST_LENS_COMPUTE, KOSM_HOST_LENS_PART, KOSM_HOST_LENS_PASS,
    KOSM_HOST_LENS_SHOW, KOSM_HOST_LENS_SHOWN, KOSM_HOST_LENS_START_ESTIMATED, KOSM_HOST_LENS_SURF,
    KOSM_HOST_LENS_SURF_IMPORTED, KOSM_HOST_LENS_SURF_INFERRED, KOSM_HOST_LENS_SURF_READ,
    KOSM_HOST_LENS_SURF_WRITE, KOSM_HOST_LENS_WAIT, KosmLensRow,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Number of slowest frames traced alongside the median frame in `frame.way`.
const MAX_SLOWEST_WAY_FRAMES: usize = 5;
const MAX_PASS_DUR_NS: u64 = 3_600_000_000_000;
const WINDOW_BEFORE_NS: u64 = 100_000_000;
const WINDOW_AFTER_NS: u64 = 200_000_000;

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
    /// Earliest surviving clock line when the start of `lens-gpu.bin` wrapped and overwrote earlier rows.
    pub overwritten_before_mach: Option<u64>,
    pub fallback_wall_ns: u64,
    pub guest_events: &'a [Value],
    pub frames_by_pid: &'a BTreeMap<u32, Vec<GuestFrame>>,
    pub frame_windows_by_pid: &'a BTreeMap<u32, Vec<(u64, u64)>>,
    pub passes_frames_by_pid: &'a BTreeMap<u32, u64>,
    pub merged_by_pid: &'a BTreeMap<u32, Vec<(u64, u64)>>,
    pub gpu_total_by_pid: &'a BTreeMap<u32, u64>,
    pub all_pids_union_ns: u64,
    pub rows: &'a [(u32, KosmLensRow)],
    pub command_pids: &'a HashSet<u32>,
    pub fallback_pid: Option<u32>,
    pub has_any_known_pid: bool,
}

/// `(start_mach, end_mach, unmeasured_op_count)` for one commit carrying `COMMIT.op > 0`.
pub(crate) type UnmeasuredCommit = (u64, u64, u64);

struct DeepIndex {
    /// Commits keyed by full 5-tuple `(pid, ProducerId)` -> list of `(epoch, row)`.
    commits_by_pid_prod: HashMap<(u32, ProducerId), Vec<(u32, KosmLensRow)>>,
    /// Commits keyed by full 6-tuple `CommitKey { epoch, pid, ctx, queue, open_serial, commit_no }`.
    commits_by_key: HashMap<CommitKey, Vec<KosmLensRow>>,
    /// Commits keyed by `(epoch, ProducerId)` for `frame.read` reader lookup (which lacks reader PID;
    /// accepted only when unique in that epoch).
    commits_by_epoch_prod: HashMap<(u32, ProducerId), Vec<KosmLensRow>>,
    /// Commits keyed by `ProducerId` -> earliest `t[0]` across active epochs (for ordering
    /// multiple `frame.read` readers chronologically rather than by raw `commit_no`).
    reader_ts_by_prod: HashMap<ProducerId, u64>,
    parts_by_key: HashMap<CommitKey, Vec<KosmLensRow>>,
    waits_by_producer: HashMap<(u32, ProducerId), Vec<KosmLensRow>>,
    /// Surface `(mapping_id, surface_gen, write_ts)` triples written by each commit (`KOSM_HOST_LENS_SURF_WRITE`).
    surf_writes_by_commit: HashMap<CommitKey, Vec<(u64, u64, u64)>>,
    /// Host `KOSM_HOST_LENS_SURF_READ` rows keyed by `(epoch, mapping_id, surface_gen)`.
    surf_reads_by_gen: HashMap<(u32, u64, u64), Vec<KosmLensRow>>,
    /// Strict 6-tuple `(epoch, pid, ProducerId)` SHOW lookup (accepted only when unique).
    shows_by_pid_prod: HashMap<(u32, u32, ProducerId), Vec<KosmLensRow>>,
    showns_by_seq: HashMap<(u32, u64), Vec<KosmLensRow>>,
    unmeasured_commits_by_pid: BTreeMap<u32, Vec<UnmeasuredCommit>>,
    passes_by_pid: BTreeMap<u32, Vec<KosmLensRow>>,
}

enum CommitLookup {
    Found(u32, KosmLensRow),
    Missing,
    Ambiguous,
}

enum UniqueLookup {
    Found(KosmLensRow),
    Missing,
    Ambiguous,
}

enum SurfaceReadLookup {
    Found { consumer: CommitKey, read_row: KosmLensRow, inferred: bool },
    Missing,
    Ambiguous,
}

impl DeepIndex {
    fn build(rows: &[(u32, KosmLensRow)], cmd_window: Option<(u64, u64)>, active_epochs: &[u32]) -> Self {
        let mut idx = Self {
            commits_by_pid_prod: HashMap::new(),
            commits_by_key: HashMap::new(),
            commits_by_epoch_prod: HashMap::new(),
            reader_ts_by_prod: HashMap::new(),
            parts_by_key: HashMap::new(),
            waits_by_producer: HashMap::new(),
            surf_writes_by_commit: HashMap::new(),
            surf_reads_by_gen: HashMap::new(),
            shows_by_pid_prod: HashMap::new(),
            showns_by_seq: HashMap::new(),
            unmeasured_commits_by_pid: BTreeMap::new(),
            passes_by_pid: BTreeMap::new(),
        };
        let mut passes = Vec::new();
        for &(epoch, row) in rows {
            if !active_epochs.is_empty() && !active_epochs.contains(&epoch) {
                continue;
            }
            // Index all PARTs before window filtering so early PARTs of an in-window commit stay linked.
            if row.kind == KOSM_HOST_LENS_PART {
                idx.parts_by_key.entry(CommitKey::from_row(epoch, &row)).or_default().push(row);
                continue;
            }
            if !row_in_deep_window(&row, cmd_window) {
                continue;
            }
            match row.kind {
                KOSM_HOST_LENS_COMMIT => {
                    let key = CommitKey::from_row(epoch, &row);
                    let prod = ProducerId::from_row(&row);
                    idx.commits_by_key.entry(key).or_default().push(row);
                    idx.commits_by_epoch_prod.entry((epoch, prod)).or_default().push(row);
                    idx.commits_by_pid_prod.entry((row.pid, prod)).or_default().push((epoch, row));
                    let read_ts = [row.t[0], row.t[2], row.t[3]].into_iter().find(|&t| t > 0).unwrap_or(0);
                    if read_ts > 0 {
                        idx.reader_ts_by_prod
                            .entry(prod)
                            .and_modify(|cur| *cur = (*cur).min(read_ts))
                            .or_insert(read_ts);
                    }
                    if row.op > 0 {
                        let (s, e) = if is_valid_gpu_interval(row.t[3], row.t[4]) {
                            (row.t[3], row.t[4])
                        } else {
                            let ts = [row.t[2], row.t[1], row.t[0]].into_iter().find(|&t| t > 0).unwrap_or(0);
                            (ts, ts)
                        };
                        if s > 0 {
                            idx.unmeasured_commits_by_pid.entry(row.pid).or_default().push((
                                s,
                                e,
                                u64::from(row.op),
                            ));
                        }
                    }
                }
                KOSM_HOST_LENS_WAIT => {
                    let prod = ProducerId::from_wait_target(&row);
                    if prod.commit_no > 0 {
                        idx.waits_by_producer.entry((epoch, prod)).or_default().push(row);
                    }
                }
                KOSM_HOST_LENS_SHOW if row.commit_no > 0 => {
                    let prod = ProducerId::from_row(&row);
                    idx.shows_by_pid_prod.entry((epoch, row.pid, prod)).or_default().push(row);
                }
                KOSM_HOST_LENS_SHOWN if row.a > 0 => {
                    idx.showns_by_seq.entry((epoch, row.a)).or_default().push(row);
                }
                KOSM_HOST_LENS_SURF if row.a > 0 && row.b > 0 && row.commit_no > 0 => match row.what {
                    KOSM_HOST_LENS_SURF_WRITE => {
                        idx.surf_writes_by_commit
                            .entry(CommitKey::from_row(epoch, &row))
                            .or_default()
                            .push((row.a, row.b, row.t[0]));
                    }
                    KOSM_HOST_LENS_SURF_READ => {
                        idx.surf_reads_by_gen.entry((epoch, row.a, row.b)).or_default().push(row);
                    }
                    _ => {}
                },
                // Keep zero-duration PASS rows too (`t[2] >= t[0]`) so pass counts remain complete.
                KOSM_HOST_LENS_PASS
                    if row.t[0] > 0 && row.t[2] >= row.t[0] && (row.t[2] - row.t[0]) <= MAX_PASS_DUR_NS =>
                {
                    passes.push((epoch, row));
                }
                _ => {}
            }
        }
        for (epoch, pass) in passes {
            match idx.commit_of_old_times(epoch, &pass) {
                None => idx.passes_by_pid.entry(pass.pid).or_default().push(pass),
                // Its time isn't known, and it isn't in `op` of the commit either.
                Some((start, end)) => {
                    let work = if pass.what & 0xff == KOSM_HOST_LENS_COMPUTE {
                        (pass.b & 0xffff_ffff).max(1)
                    } else {
                        1
                    };
                    idx.unmeasured_commits_by_pid.entry(pass.pid).or_default().push((start, end, work));
                }
            }
        }
        idx
    }

    /// When the commit of a pass ran, if the pass has a time from before Metal even had the commit. Metal leaves
    /// out a sample now and then, and a place in a counter heap then still has the time of its last use.
    fn commit_of_old_times(&self, epoch: u32, pass: &KosmLensRow) -> Option<(u64, u64)> {
        let key = CommitKey::from_row(epoch, pass);
        let UniqueLookup::Found(commit) = self.find_unique_commit_by_key(key) else { return None };
        let parts = self.parts_by_key.get(&key).map(Vec::as_slice).unwrap_or(&[]);
        let given = parts.iter().chain([&commit]).map(|row| row.t[2]).filter(|&at| at > 0).min()?;
        (pass.t[0] < given).then_some((commit.t[3].max(given), commit.t[4].max(given)))
    }

    /// Strict 5-tuple `(pid, ctx, queue, open_serial, commit_no)` commit lookup. Rejects
    /// non-unique matches across epochs or duplicate commits instead of guessing by timestamp.
    fn find_commit(&self, pid: u32, prod: ProducerId) -> CommitLookup {
        let Some(list) = self.commits_by_pid_prod.get(&(pid, prod)) else {
            return CommitLookup::Missing;
        };
        match list.as_slice() {
            [(epoch, row)] => CommitLookup::Found(*epoch, *row),
            [] => CommitLookup::Missing,
            _ => CommitLookup::Ambiguous,
        }
    }

    fn find_unique_commit_by_key(&self, key: CommitKey) -> UniqueLookup {
        match self.commits_by_key.get(&key).map(Vec::as_slice) {
            Some([row]) => UniqueLookup::Found(*row),
            None | Some([]) => UniqueLookup::Missing,
            Some(_) => UniqueLookup::Ambiguous,
        }
    }

    fn find_unique_commit_in_epoch(&self, epoch: u32, prod: ProducerId) -> UniqueLookup {
        match self.commits_by_epoch_prod.get(&(epoch, prod)).map(Vec::as_slice) {
            Some([row]) => UniqueLookup::Found(*row),
            None | Some([]) => UniqueLookup::Missing,
            Some(_) => UniqueLookup::Ambiguous,
        }
    }

    /// Strict 6-tuple `(epoch, pid, ctx, queue, open_serial, commit_no)` SHOW lookup.
    fn find_show_for_pid(&self, epoch: u32, pid: u32, prod: ProducerId) -> UniqueLookup {
        match self.shows_by_pid_prod.get(&(epoch, pid, prod)).map(Vec::as_slice) {
            Some([row]) => UniqueLookup::Found(*row),
            None | Some([]) => UniqueLookup::Missing,
            Some(_) => UniqueLookup::Ambiguous,
        }
    }

    fn find_shown_for_seq(&self, epoch: u32, seq: u64) -> UniqueLookup {
        match self.showns_by_seq.get(&(epoch, seq)).map(Vec::as_slice) {
            Some([row]) => UniqueLookup::Found(*row),
            None | Some([]) => UniqueLookup::Missing,
            Some(_) => UniqueLookup::Ambiguous,
        }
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

    /// Resolves the foreign-PID consumer commit that read an imported surface written by `commit`
    /// via host `KOSM_HOST_LENS_SURF` rows (`SURF_WRITE` -> `SURF_READ` sharing `(epoch, mapping_id,
    /// surface_gen)` with `read_ts >= write_ts`). Explicit reads take precedence over inferred
    /// bindless reads; consumers with a matching `SHOW` take precedence over unshown foreign readers;
    /// distinct competing foreign PIDs at the same evidence tier return [`SurfaceReadLookup::Ambiguous`].
    fn find_surface_reader(&self, epoch: u32, commit: &KosmLensRow) -> SurfaceReadLookup {
        let Some(writes) = self.surf_writes_by_commit.get(&CommitKey::from_row(epoch, commit)) else {
            return SurfaceReadLookup::Missing;
        };
        let mut explicit: HashMap<CommitKey, KosmLensRow> = HashMap::new();
        let mut inferred: HashMap<CommitKey, KosmLensRow> = HashMap::new();
        for &(mapping_id, surf_gen, write_ts) in writes {
            let Some(reads) = self.surf_reads_by_gen.get(&(epoch, mapping_id, surf_gen)) else {
                continue;
            };
            for &r in reads {
                if r.pid == commit.pid || r.commit_no == 0 || (r.op & KOSM_HOST_LENS_SURF_IMPORTED) == 0 {
                    continue;
                }
                let key = CommitKey::from_row(epoch, &r);
                // Enforce causal ordering using the encode-time SURF_READ timestamp (`r.t[0]`),
                // which is stamped in the same encode phase as `SURF_WRITE.t[0]` (unlike consumer
                // `COMMIT.t[0]`, which is stamped earlier when the ring thread first reads the commit).
                let read_ts = if r.t[0] > 0 {
                    r.t[0]
                } else {
                    self.commits_by_key
                        .get(&key)
                        .and_then(|v| {
                            v.iter()
                                .filter_map(|c| [c.t[2], c.t[3], c.t[0]].into_iter().find(|&t| t > 0))
                                .min()
                        })
                        .unwrap_or(0)
                };
                if write_ts > 0 && read_ts > 0 && read_ts < write_ts {
                    continue;
                }
                let target =
                    if (r.op & KOSM_HOST_LENS_SURF_INFERRED) == 0 { &mut explicit } else { &mut inferred };
                target
                    .entry(key)
                    .and_modify(|existing| {
                        let cur_ts = if existing.t[0] > 0 { existing.t[0] } else { u64::MAX };
                        let new_ts = if r.t[0] > 0 { r.t[0] } else { u64::MAX };
                        if new_ts < cur_ts {
                            *existing = r;
                        }
                    })
                    .or_insert(r);
            }
        }
        let (chosen, is_inferred) = if !explicit.is_empty() {
            (explicit, false)
        } else if !inferred.is_empty() {
            (inferred, true)
        } else {
            return SurfaceReadLookup::Missing;
        };

        // Prefer consumer commits that actually produced a SHOW over auxiliary readers (e.g. capture).
        let with_show: Vec<(CommitKey, KosmLensRow)> = chosen
            .iter()
            .filter(|&(key, r)| {
                matches!(
                    self.find_show_for_pid(epoch, key.pid, ProducerId::from_row(r)),
                    UniqueLookup::Found(_)
                )
            })
            .map(|(&k, &r)| (k, r))
            .collect();
        let pool: Vec<(CommitKey, KosmLensRow)> =
            if !with_show.is_empty() { with_show } else { chosen.into_iter().collect() };

        // Multiple distinct foreign PIDs competing at the same evidence tier are ambiguous.
        let mut distinct_pids = HashSet::new();
        for &(key, _) in &pool {
            distinct_pids.insert(key.pid);
        }
        if distinct_pids.len() > 1 {
            return SurfaceReadLookup::Ambiguous;
        }

        // Within a single compositor PID (e.g. multiple refreshes displaying the same window surface),
        // pick the earliest consumer commit deterministically.
        pool.into_iter()
            .min_by_key(|&(key, r)| {
                let commit_ts = self
                    .commits_by_key
                    .get(&key)
                    .and_then(|v| {
                        v.iter().filter_map(|c| [c.t[0], c.t[2], c.t[3]].into_iter().find(|&t| t > 0)).min()
                    })
                    .or_else(|| (r.t[0] > 0).then_some(r.t[0]))
                    .unwrap_or(u64::MAX);
                (commit_ts, key.pid, key.commit_no, key.open_serial, key.queue, key.ctx)
            })
            .map_or(SurfaceReadLookup::Missing, |(consumer, read_row)| SurfaceReadLookup::Found {
                consumer,
                read_row,
                inferred: is_inferred,
            })
    }
}

/// Per-PID reader analysis built from `frame.read` rows and host surface-read rows.
struct PidReadState {
    /// Producer commit -> earliest reader commit (ordered by compositor's `COMMIT.t[0]` timestamp).
    reader_by_prod: HashMap<ProducerId, ProducerId>,
    /// Frames that share the same reader commit as another frame (never shown on their own).
    shared_reader_frames: HashSet<u64>,
    /// Frames that share the same explicit host-tracked surface reader commit as another frame.
    surf_shared_explicit_frames: HashSet<u64>,
    /// Frames that share the same inferred host-tracked surface reader commit as another frame.
    surf_shared_inferred_frames: HashSet<u64>,
    /// Highest frame number of this PID with verified consumption/display evidence (`frame.read`,
    /// direct `SHOW` not refused, unique foreign `WAIT` with shown consumer commit, or explicit
    /// `SURF_READ` with shown consumer commit).
    max_read_frame: Option<u64>,
}

impl PidReadState {
    fn build(pid: u32, way_rows: &[GuestWayRow], read_rows: &[GuestReadRow], index: &DeepIndex) -> Self {
        let order_key = |prod: ProducerId| {
            let ts = index.reader_ts_by_prod.get(&prod).copied().unwrap_or(u64::MAX);
            (ts, prod.commit_no, prod.open_serial, prod.queue, prod.ctx)
        };
        let mut reader_by_prod: HashMap<ProducerId, ProducerId> = HashMap::new();
        for &r in read_rows {
            reader_by_prod
                .entry(r.producer)
                .and_modify(|cur| {
                    if order_key(r.reader) < order_key(*cur) {
                        *cur = r.reader;
                    }
                })
                .or_insert(r.reader);
        }

        let mut frames_per_reader: HashMap<ProducerId, Vec<u64>> = HashMap::new();
        let mut frames_per_surf_explicit: HashMap<CommitKey, Vec<u64>> = HashMap::new();
        let mut frames_per_surf_inferred: HashMap<CommitKey, Vec<u64>> = HashMap::new();
        let mut max_read_frame: Option<u64> = None;
        let bump = |max: &mut Option<u64>, frame: u64| {
            *max = Some(max.map_or(frame, |m| m.max(frame)));
        };

        for w in way_rows {
            let prod = ProducerId::from_way(w);
            if let Some(&reader) = reader_by_prod.get(&prod) {
                frames_per_reader.entry(reader).or_default().push(w.frame);
                bump(&mut max_read_frame, w.frame);
                continue;
            }
            let CommitLookup::Found(epoch, commit) = index.find_commit(pid, prod) else {
                continue;
            };
            // Mirror branch 2 (`build_comp_and_shown`): stop on Found OR Ambiguous direct SHOW.
            match index.find_show_for_pid(epoch, commit.pid, prod) {
                UniqueLookup::Found(show) => {
                    let refused = matches!(
                        index.find_shown_for_seq(epoch, show.a),
                        UniqueLookup::Found(shown) if shown.b == 0
                    );
                    if !refused {
                        bump(&mut max_read_frame, w.frame);
                    }
                    continue;
                }
                UniqueLookup::Ambiguous => continue,
                UniqueLookup::Missing => {}
            }
            // Mirror branch 3: explicit foreign WAIT.
            if let Some(list) = index.waits_by_producer.get(&(epoch, prod)) {
                let mut consumers: HashMap<CommitKey, KosmLensRow> = HashMap::new();
                for &wr in list {
                    if wr.pid != commit.pid {
                        consumers.entry(CommitKey::from_row(epoch, &wr)).or_insert(wr);
                    }
                }
                if !consumers.is_empty() {
                    if consumers.len() == 1
                        && let Some((consumer_key, wr)) = consumers.into_iter().next()
                        && let UniqueLookup::Found(_) = index.find_unique_commit_by_key(consumer_key)
                        && let UniqueLookup::Found(show) =
                            index.find_show_for_pid(epoch, wr.pid, ProducerId::from_row(&wr))
                    {
                        let refused = matches!(
                            index.find_shown_for_seq(epoch, show.a),
                            UniqueLookup::Found(shown) if shown.b == 0
                        );
                        if !refused {
                            bump(&mut max_read_frame, w.frame);
                        }
                    }
                    continue;
                }
            }
            // Mirror branch 3b: host surface write -> read lineage.
            if let SurfaceReadLookup::Found { consumer, read_row, inferred } =
                index.find_surface_reader(epoch, &commit)
            {
                if inferred {
                    frames_per_surf_inferred.entry(consumer).or_default().push(w.frame);
                } else {
                    frames_per_surf_explicit.entry(consumer).or_default().push(w.frame);
                    if let UniqueLookup::Found(cc) = index.find_unique_commit_by_key(consumer)
                        && let UniqueLookup::Found(show) =
                            index.find_show_for_pid(epoch, cc.pid, ProducerId::from_row(&read_row))
                    {
                        let refused = matches!(
                            index.find_shown_for_seq(epoch, show.a),
                            UniqueLookup::Found(shown) if shown.b == 0
                        );
                        if !refused {
                            bump(&mut max_read_frame, w.frame);
                        }
                    }
                }
            }
        }

        let mut shared_reader_frames = HashSet::new();
        for frames in frames_per_reader.values() {
            if frames.len() > 1 {
                for &f in frames {
                    shared_reader_frames.insert(f);
                }
            }
        }
        let mut surf_shared_explicit_frames = HashSet::new();
        for (key, frames) in &frames_per_surf_explicit {
            let reader_prod = ProducerId {
                ctx: key.ctx,
                queue: key.queue,
                open_serial: key.open_serial,
                commit_no: key.commit_no,
            };
            let cross_shared = frames_per_reader.contains_key(&reader_prod);
            if frames.len() > 1 || cross_shared {
                for &f in frames {
                    surf_shared_explicit_frames.insert(f);
                }
                if let Some(guest_frames) = frames_per_reader.get(&reader_prod) {
                    for &f in guest_frames {
                        shared_reader_frames.insert(f);
                    }
                }
            }
        }
        let mut surf_shared_inferred_frames = HashSet::new();
        for frames in frames_per_surf_inferred.values() {
            if frames.len() > 1 {
                for &f in frames {
                    surf_shared_inferred_frames.insert(f);
                }
            }
        }

        Self {
            reader_by_prod,
            shared_reader_frames,
            surf_shared_explicit_frames,
            surf_shared_inferred_frames,
            max_read_frame,
        }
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
    let index = DeepIndex::build(ctx.rows, ctx.cmd_window, ctx.clock.active_epochs());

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
        let read_state = PidReadState::build(pid, way_rows, &read_rows, &index);
        let selected = select_frames_to_trace(pid, frames, way_rows, ctx.clock, ctx.overwritten_before_mach);
        if selected.is_empty() {
            continue;
        }

        let mut traced = Vec::with_capacity(selected.len());
        let mut last_ts_mach = 0u64;
        for cand in selected {
            last_ts_mach = last_ts_mach.max(cand.present_start_mach.or(cand.frame_end_mach).unwrap_or(0));
            traced.push(build_frame_trace(
                &cand,
                pid_intervals,
                &index,
                &read_state,
                ctx.overwritten_before_mach,
            ));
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

    out.events.extend(build_gpu_passes_events(
        ctx,
        &index.passes_by_pid,
        &index.unmeasured_commits_by_pid,
        next_id,
    ));
    out
}

#[derive(Debug, Clone)]
struct FrameCandidate {
    pid: u32,
    frame: u64,
    pick: Option<&'static str>,
    rank_dur_ns: Option<u64>,
    frame_start_mach: Option<u64>,
    frame_end_mach: Option<u64>,
    present_start_mach: Option<u64>,
    present_end_mach: Option<u64>,
    way: Option<GuestWayRow>,
}

fn select_frames_to_trace(
    pid: u32,
    frames: &[GuestFrame],
    way_rows: &[GuestWayRow],
    clock: &ClockModel,
    overwritten_before_mach: Option<u64>,
) -> Vec<FrameCandidate> {
    let way_by_frame: HashMap<u64, GuestWayRow> = way_rows.iter().map(|&w| (w.frame, w)).collect();

    // Without frame intervals (`frame.times` absent), never label frames `"median"` or `"slowest"`.
    if frames.is_empty() {
        let mut pool: Vec<FrameCandidate> = way_rows
            .iter()
            .filter_map(|&w| {
                let ps_mach = clock.qpc_to_mach_ns(w.present_start_qpc)?;
                let pe_mach =
                    if w.present_end_qpc > 0 { clock.qpc_to_mach_ns(w.present_end_qpc) } else { None };
                Some(FrameCandidate {
                    pid,
                    frame: w.frame,
                    pick: None,
                    rank_dur_ns: None,
                    frame_start_mach: None,
                    frame_end_mach: None,
                    present_start_mach: Some(ps_mach),
                    present_end_mach: pe_mach,
                    way: Some(w),
                })
            })
            .collect();
        pool.sort_by_key(|c| c.frame);
        pool.dedup_by_key(|c| c.frame);
        pool.truncate(1 + MAX_SLOWEST_WAY_FRAMES);
        return pool;
    }

    // Rank across ALL measured frames in `frame.times` whenever available so slow frames that the
    // guest did not sample in `frame.way` are surfaced honestly as `"not_traced"` rather than
    // silently dropped, and frame 1 (which has no frame interval) is never ranked by Present alone.
    let mut pool: Vec<FrameCandidate> = frames
        .iter()
        .map(|&f| {
            let way = way_by_frame.get(&f.frame).copied();
            let (ps_mach, pe_mach, usable_way) = match way {
                Some(w) => match clock.qpc_to_mach_ns(w.present_start_qpc) {
                    Some(ps) => {
                        let pe = if w.present_end_qpc > 0 {
                            clock.qpc_to_mach_ns(w.present_end_qpc)
                        } else {
                            None
                        };
                        (Some(ps), pe, Some(w))
                    }
                    None => (None, None, None),
                },
                None => (None, None, None),
            };
            FrameCandidate {
                pid,
                frame: f.frame,
                pick: Some("slowest"),
                rank_dur_ns: Some(f.dur_ns),
                frame_start_mach: Some(f.start_mach_ns),
                frame_end_mach: Some(f.end_mach_ns),
                present_start_mach: ps_mach,
                present_end_mach: pe_mach,
                way: usable_way,
            }
        })
        .collect();

    if pool.is_empty() {
        return Vec::new();
    }

    let mut by_dur: Vec<usize> = (0..pool.len()).collect();
    by_dur.sort_by_key(|&i| (pool[i].rank_dur_ns.unwrap_or(0), pool[i].frame));
    // Nearest-rank p50 across ALL measured frames.
    let exact_median_idx = by_dur[by_dur.len().div_ceil(2).saturating_sub(1)];
    let median_dur_ns = pool[exact_median_idx].rank_dur_ns.unwrap_or(0);
    // For `"median"`, choose the traced frame (`way.is_some()`) nearest to the median duration
    // (preferring one outside any overwritten ring prefix), falling back to the untraced exact
    // median only if no frame in the run has a `frame.way` row.
    let median_idx = pool
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            c.way.is_some()
                && overwritten_before_mach
                    .is_none_or(|cut| c.frame_start_mach.or(c.present_start_mach).is_none_or(|t| t >= cut))
        })
        .min_by_key(|(_, c)| (c.rank_dur_ns.unwrap_or(0).abs_diff(median_dur_ns), c.frame))
        .or_else(|| {
            pool.iter()
                .enumerate()
                .filter(|(_, c)| c.way.is_some())
                .min_by_key(|(_, c)| (c.rank_dur_ns.unwrap_or(0).abs_diff(median_dur_ns), c.frame))
        })
        .map_or(exact_median_idx, |(i, _)| i);

    let mut chosen = Vec::with_capacity(1 + MAX_SLOWEST_WAY_FRAMES);
    let mut seen = HashSet::new();
    pool[median_idx].pick = Some("median");
    seen.insert(pool[median_idx].frame);
    chosen.push(median_idx);

    let mut slowest_order: Vec<usize> = (0..pool.len()).collect();
    slowest_order.sort_by(|&a, &b| {
        pool[b]
            .rank_dur_ns
            .unwrap_or(0)
            .cmp(&pool[a].rank_dur_ns.unwrap_or(0))
            .then_with(|| pool[a].frame.cmp(&pool[b].frame))
    });
    for idx in slowest_order {
        if chosen.len() > MAX_SLOWEST_WAY_FRAMES {
            break;
        }
        if seen.insert(pool[idx].frame) {
            pool[idx].pick = Some("slowest");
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
    overwritten_before_mach: Option<u64>,
) -> Value {
    let in_overwritten = overwritten_before_mach.is_some_and(|cut| {
        cand.frame_start_mach.or(cand.present_start_mach).or(cand.frame_end_mach).is_some_and(|t| t < cut)
    });
    let frame_gpu_ns = if in_overwritten {
        None
    } else {
        match (cand.frame_start_mach, cand.frame_end_mach) {
            (Some(s), Some(e)) if e > s => Some(union_in_window(pid_intervals, s, e)),
            _ => None,
        }
    };

    // If this selected frame has no guest `frame.way` row, report it honestly as `"not_traced"`
    // with its frame number, duration, and (when not overwritten) frame-level GPU time.
    let Some(way_row) = cand.way else {
        let mut obj = Map::new();
        obj.insert("frame".into(), json!(cand.frame));
        if let Some(pick) = cand.pick {
            obj.insert("pick".into(), json!(pick));
        }
        if let Some(dur) = cand.rank_dur_ns {
            obj.insert("frame_ms".into(), json!(round_hundredths_ms(dur)));
        }
        obj.insert("not_traced".into(), json!(true));
        obj.insert(
            "reason".into(),
            json!(if in_overwritten { "rows_overwritten" } else { "no_frame_way_row" }),
        );
        if let Some(fg) = frame_gpu_ns {
            obj.insert("gpu_ms".into(), json!(round_hundredths_ms(fg)));
        }
        return Value::Object(obj);
    };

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

    // Strict 5-tuple `(pid, ctx, queue, open_serial, commit_no)` lookup; ambiguous matches across
    // active epochs are reported as `not_known` rather than guessed by closest timestamp.
    let matched_commit = index.find_commit(cand.pid, ProducerId::from_way(&way_row));

    let (handed, encoding, gpu_wait, gpu, comp, shown) = match matched_commit {
        CommitLookup::Found(epoch, commit) => {
            let key = CommitKey::from_row(epoch, &commit);
            let parts = index.parts_by_key.get(&key).map(Vec::as_slice).unwrap_or(&[]);

            // Station 3: handed to Kosmodrom. Preserve the signed offset from Present_Start without
            // clamping, and NEVER turn that signed offset into `dur_ms` when `t[1]` is missing.
            let handed = if commit.t[0] > 0 {
                let mut obj = Map::new();
                obj.insert("start_ms".into(), json!(rel_ms(commit.t[0])));
                if commit.t[1] > 0 && commit.t[1] >= commit.t[0] {
                    obj.insert("dur_ms".into(), json!(round_hundredths_ms(commit.t[1] - commit.t[0])));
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
        }
        CommitLookup::Missing | CommitLookup::Ambiguous => {
            let reason = match matched_commit {
                CommitLookup::Ambiguous => "ambiguous_commit_link",
                _ if in_overwritten => "rows_overwritten",
                _ => "no_commit_link",
            };
            let gpu = match frame_gpu_ns {
                Some(fg) => json!({
                    "missing": true,
                    "status": "not_known",
                    "reason": reason,
                    "frame_gpu_ms": round_hundredths_ms(fg),
                }),
                None => missing_station("not_known", reason),
            };
            (
                missing_station("not_known", reason),
                missing_station("not_known", reason),
                missing_station("not_known", reason),
                gpu,
                missing_station("not_known", reason),
                missing_station("not_known", reason),
            )
        }
    };

    let mut frame_obj = Map::new();
    frame_obj.insert("frame".into(), json!(cand.frame));
    if let Some(pick) = cand.pick {
        frame_obj.insert("pick".into(), json!(pick));
    }
    if let Some(dur) = cand.rank_dur_ns {
        frame_obj.insert("frame_ms".into(), json!(round_hundredths_ms(dur)));
    }
    frame_obj.insert(
        "stations".into(),
        json!({
            "game": game_station,
            "present": present_station,
            "handed_to_kosm": handed,
            "encoding": encoding,
            "gpu_wait": gpu_wait,
            "gpu": gpu,
            "composition": comp,
            "shown": shown,
        }),
    );
    Value::Object(frame_obj)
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
    // Both `composition` and `shown` require a unique reader `COMMIT` in this epoch so the
    // reader's PID is verified; if the reader COMMIT is missing or ambiguous, neither is known.
    if let Some(&reader_id) = read_state.reader_by_prod.get(&prod_id) {
        if read_state.shared_reader_frames.contains(&cand.frame) {
            let status = if later_frame_was_read { "not_shown" } else { "not_known" };
            return (
                missing_station(status, "shared_reader_commit"),
                missing_station(status, "shared_reader_commit"),
            );
        }
        let rc = match index.find_unique_commit_in_epoch(epoch, reader_id) {
            UniqueLookup::Found(rc) => rc,
            UniqueLookup::Missing => {
                return (
                    missing_station("not_known", "reader_commit_missing"),
                    missing_station("not_known", "reader_commit_missing"),
                );
            }
            UniqueLookup::Ambiguous => {
                return (
                    missing_station("not_known", "ambiguous_reader_commit"),
                    missing_station("not_known", "ambiguous_reader_commit"),
                );
            }
        };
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
        let shown = match index.find_show_for_pid(epoch, rc.pid, reader_id) {
            UniqueLookup::Found(s) => build_shown_station(s, epoch, cand.present_start_mach, origin, index),
            UniqueLookup::Ambiguous => missing_station("not_known", "ambiguous_show_link"),
            UniqueLookup::Missing => missing_station("not_known", "no_show_link"),
        };
        return (Value::Object(obj), shown);
    }

    // 2. Direct-flip check: exact 6-tuple SHOW naming the game's own commit takes precedence over
    // heuristic WAIT fallback so an internal cross-context wait never hides a direct display flip.
    match index.find_show_for_pid(epoch, commit.pid, prod_id) {
        UniqueLookup::Found(show) => {
            return (
                missing_station("not_known", "direct_flip"),
                build_shown_station(show, epoch, cand.present_start_mach, origin, index),
            );
        }
        UniqueLookup::Ambiguous => {
            return (
                missing_station("not_known", "direct_flip"),
                missing_station("not_known", "ambiguous_show_link"),
            );
        }
        UniqueLookup::Missing => {}
    }

    // 3. Fallback: explicit Kosmodrom `WAIT` row from ANOTHER PROCESS waiting on this commit.
    // Must name a single unique foreign consumer whose `COMMIT` exists in this epoch; if multiple
    // foreign consumers waited or the consumer's `COMMIT` is missing, report `not_known`.
    if let Some(list) = index.waits_by_producer.get(&(epoch, prod_id)) {
        let mut consumers: HashMap<CommitKey, KosmLensRow> = HashMap::new();
        for &w in list {
            if w.pid != commit.pid {
                consumers.entry(CommitKey::from_row(epoch, &w)).or_insert(w);
            }
        }
        if consumers.len() > 1 {
            return (
                missing_station("not_known", "ambiguous_waiter"),
                missing_station("not_known", "ambiguous_waiter"),
            );
        }
        if let Some((consumer_key, wait_row)) = consumers.into_iter().next() {
            let cc = match index.find_unique_commit_by_key(consumer_key) {
                UniqueLookup::Found(cc) => cc,
                UniqueLookup::Missing => {
                    return (
                        missing_station("not_known", "waiter_commit_missing"),
                        missing_station("not_known", "waiter_commit_missing"),
                    );
                }
                UniqueLookup::Ambiguous => {
                    return (
                        missing_station("not_known", "ambiguous_waiter_commit"),
                        missing_station("not_known", "ambiguous_waiter_commit"),
                    );
                }
            };
            let consumer_id = ProducerId::from_row(&wait_row);
            let (_, c_gpu_end, c_gpu_ns, _) = index.commit_gpu_union(epoch, &cc);
            let start = if wait_row.t[0] > 0 { wait_row.t[0] } else { cc.t[0] };
            let end = c_gpu_end.or((cc.t[4] > 0).then_some(cc.t[4])).unwrap_or(start);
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
            obj.insert("pid".into(), json!(wait_row.pid));
            if c_gpu_ns > 0 {
                obj.insert("gpu_ms".into(), json!(round_hundredths_ms(c_gpu_ns)));
            }
            let shown = match index.find_show_for_pid(epoch, wait_row.pid, consumer_id) {
                UniqueLookup::Found(show) => {
                    build_shown_station(show, epoch, cand.present_start_mach, origin, index)
                }
                UniqueLookup::Ambiguous => missing_station("not_known", "ambiguous_show_link"),
                UniqueLookup::Missing => missing_station("not_known", "no_show_link"),
            };
            return (Value::Object(obj), shown);
        }
    }

    // 3b. Fallback: host-observed surface lineage (`KOSM_HOST_LENS_SURF`: producer `SURF_WRITE`
    // -> foreign consumer `SURF_READ` sharing `(epoch, mapping_id, surface_gen)`). Used on Linux
    // composited desktops when a client surface is read by the compositor without a `frame.read`
    // event or explicit cross-context `WAIT`.
    match index.find_surface_reader(epoch, commit) {
        SurfaceReadLookup::Ambiguous => {
            return (
                missing_station("not_known", "ambiguous_surface_reader"),
                missing_station("not_known", "ambiguous_surface_reader"),
            );
        }
        SurfaceReadLookup::Found { consumer: consumer_key, read_row, inferred: is_inferred } => {
            let is_shared = if is_inferred {
                read_state.surf_shared_inferred_frames.contains(&cand.frame)
            } else {
                read_state.surf_shared_explicit_frames.contains(&cand.frame)
            };
            if is_shared {
                let status = if later_frame_was_read { "not_shown" } else { "not_known" };
                return (
                    missing_station(status, "shared_reader_commit"),
                    missing_station(status, "shared_reader_commit"),
                );
            }
            let cc = match index.find_unique_commit_by_key(consumer_key) {
                UniqueLookup::Found(cc) => cc,
                UniqueLookup::Missing => {
                    return (
                        missing_station("not_known", "reader_commit_missing"),
                        missing_station("not_known", "reader_commit_missing"),
                    );
                }
                UniqueLookup::Ambiguous => {
                    return (
                        missing_station("not_known", "ambiguous_reader_commit"),
                        missing_station("not_known", "ambiguous_reader_commit"),
                    );
                }
            };
            let consumer_id = ProducerId::from_row(&cc);
            let (_, c_gpu_end, c_gpu_ns, _) = index.commit_gpu_union(epoch, &cc);
            let start = if cc.t[0] > 0 { cc.t[0] } else { read_row.t[0] };
            let end = c_gpu_end.or((cc.t[4] > 0).then_some(cc.t[4])).unwrap_or(start);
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
            obj.insert("pid".into(), json!(cc.pid));
            if c_gpu_ns > 0 {
                obj.insert("gpu_ms".into(), json!(round_hundredths_ms(c_gpu_ns)));
            }
            if is_inferred {
                obj.insert("inferred".into(), json!(true));
            }
            let shown = match index.find_show_for_pid(epoch, cc.pid, consumer_id) {
                UniqueLookup::Found(show) => {
                    build_shown_station(show, epoch, cand.present_start_mach, origin, index)
                }
                UniqueLookup::Ambiguous => missing_station("not_known", "ambiguous_show_link"),
                UniqueLookup::Missing => missing_station("not_known", "no_show_link"),
            };
            return (Value::Object(obj), shown);
        }
        SurfaceReadLookup::Missing => {}
    }

    // 4. No reader/direct-show/cross-process-wait/surface-read link: report "not_shown" only if a
    // later frame was read or shown, else "not_known".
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
    match index.find_shown_for_seq(epoch, show.a) {
        UniqueLookup::Found(shown_row) => {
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
        }
        UniqueLookup::Ambiguous => missing_station("not_known", "ambiguous_shown_reply"),
        UniqueLookup::Missing if show.t[0] > 0 => {
            json!({
                "start_ms": rel_ms(show.t[0]),
                "missing": true,
                "status": "not_known",
                "reason": "no_shown_reply",
            })
        }
        UniqueLookup::Missing => missing_station("not_known", "no_show_link"),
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
                ts > 0 && (lo..=hi).contains(&ts)
            }
        }
        KOSM_HOST_LENS_PASS => row.t[0] > 0 && row.t[2] >= row.t[0] && row.t[0] <= hi && row.t[2] >= lo,
        KOSM_HOST_LENS_WAIT | KOSM_HOST_LENS_SHOW | KOSM_HOST_LENS_SHOWN | KOSM_HOST_LENS_SURF => {
            row.t[0] > 0 && (lo..=hi).contains(&row.t[0])
        }
        _ => false,
    }
}
