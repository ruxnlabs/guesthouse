// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Indexed lookups for deep `frame.way` and `gpu.passes` matching (`DeepIndex` and `PidReadState`).

use crate::intervals::merge_intervals;
use crate::way::UnmeasuredCommit;
use crate::way_decode::{GuestReadRow, GuestWayRow, ProducerId};
use crate::{CommitKey, is_valid_gpu_interval};
use guesthouse_lens_l0::{
    KOSM_HOST_LENS_COMMIT, KOSM_HOST_LENS_COMPUTE, KOSM_HOST_LENS_PART, KOSM_HOST_LENS_PASS,
    KOSM_HOST_LENS_SHOW, KOSM_HOST_LENS_SHOWN, KOSM_HOST_LENS_SURF, KOSM_HOST_LENS_SURF_IMPORTED,
    KOSM_HOST_LENS_SURF_INFERRED, KOSM_HOST_LENS_SURF_READ, KOSM_HOST_LENS_SURF_WRITE, KOSM_HOST_LENS_WAIT,
    KosmLensRow,
};
use std::collections::{BTreeMap, HashMap, HashSet};

const MAX_PASS_DUR_NS: u64 = 3_600_000_000_000;
const WINDOW_BEFORE_NS: u64 = 100_000_000;
const WINDOW_AFTER_NS: u64 = 200_000_000;

pub(crate) struct DeepIndex {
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
    pub(crate) parts_by_key: HashMap<CommitKey, Vec<KosmLensRow>>,
    pub(crate) waits_by_producer: HashMap<(u32, ProducerId), Vec<KosmLensRow>>,
    /// Surface `(mapping_id, surface_gen, write_ts)` triples written by each commit (`KOSM_HOST_LENS_SURF_WRITE`).
    surf_writes_by_commit: HashMap<CommitKey, Vec<(u64, u64, u64)>>,
    /// Host `KOSM_HOST_LENS_SURF_READ` rows keyed by `(epoch, mapping_id, surface_gen)`.
    surf_reads_by_gen: HashMap<(u32, u64, u64), Vec<KosmLensRow>>,
    /// Strict 6-tuple `(epoch, pid, ProducerId)` SHOW lookup (accepted only when unique).
    shows_by_pid_prod: HashMap<(u32, u32, ProducerId), Vec<KosmLensRow>>,
    showns_by_seq: HashMap<(u32, u64), Vec<KosmLensRow>>,
    pub(crate) unmeasured_commits_by_pid: BTreeMap<u32, Vec<UnmeasuredCommit>>,
    pub(crate) passes_by_pid: BTreeMap<u32, Vec<KosmLensRow>>,
}

pub(crate) enum CommitLookup {
    Found(u32, KosmLensRow),
    Missing,
    Ambiguous,
}

pub(crate) enum UniqueLookup {
    Found(KosmLensRow),
    Missing,
    Ambiguous,
}

pub(crate) enum SurfaceReadLookup {
    Found { consumer: CommitKey, read_row: KosmLensRow, inferred: bool },
    Missing,
    Ambiguous,
}

impl DeepIndex {
    pub(crate) fn build(
        rows: &[(u32, KosmLensRow)],
        cmd_window: Option<(u64, u64)>,
        active_epochs: &[u32],
    ) -> Self {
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
    pub(crate) fn find_commit(&self, pid: u32, prod: ProducerId) -> CommitLookup {
        let Some(list) = self.commits_by_pid_prod.get(&(pid, prod)) else {
            return CommitLookup::Missing;
        };
        match list.as_slice() {
            [(epoch, row)] => CommitLookup::Found(*epoch, *row),
            [] => CommitLookup::Missing,
            _ => CommitLookup::Ambiguous,
        }
    }

    pub(crate) fn find_unique_commit_by_key(&self, key: CommitKey) -> UniqueLookup {
        match self.commits_by_key.get(&key).map(Vec::as_slice) {
            Some([row]) => UniqueLookup::Found(*row),
            None | Some([]) => UniqueLookup::Missing,
            Some(_) => UniqueLookup::Ambiguous,
        }
    }

    pub(crate) fn find_unique_commit_in_epoch(&self, epoch: u32, prod: ProducerId) -> UniqueLookup {
        match self.commits_by_epoch_prod.get(&(epoch, prod)).map(Vec::as_slice) {
            Some([row]) => UniqueLookup::Found(*row),
            None | Some([]) => UniqueLookup::Missing,
            Some(_) => UniqueLookup::Ambiguous,
        }
    }

    /// Strict 6-tuple `(epoch, pid, ctx, queue, open_serial, commit_no)` SHOW lookup.
    pub(crate) fn find_show_for_pid(&self, epoch: u32, pid: u32, prod: ProducerId) -> UniqueLookup {
        match self.shows_by_pid_prod.get(&(epoch, pid, prod)).map(Vec::as_slice) {
            Some([row]) => UniqueLookup::Found(*row),
            None | Some([]) => UniqueLookup::Missing,
            Some(_) => UniqueLookup::Ambiguous,
        }
    }

    pub(crate) fn find_shown_for_seq(&self, epoch: u32, seq: u64) -> UniqueLookup {
        match self.showns_by_seq.get(&(epoch, seq)).map(Vec::as_slice) {
            Some([row]) => UniqueLookup::Found(*row),
            None | Some([]) => UniqueLookup::Missing,
            Some(_) => UniqueLookup::Ambiguous,
        }
    }

    pub(crate) fn commit_gpu_union(
        &self,
        epoch: u32,
        commit: &KosmLensRow,
    ) -> (Option<u64>, Option<u64>, u64, usize) {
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
    pub(crate) fn find_surface_reader(&self, epoch: u32, commit: &KosmLensRow) -> SurfaceReadLookup {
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
pub(crate) struct PidReadState {
    /// Producer commit -> earliest reader commit (ordered by compositor's `COMMIT.t[0]` timestamp).
    pub(crate) reader_by_prod: HashMap<ProducerId, ProducerId>,
    /// Frames that share the same reader commit as another frame (never shown on their own).
    pub(crate) shared_reader_frames: HashSet<u64>,
    /// Frames that share the same explicit host-tracked surface reader commit as another frame.
    pub(crate) surf_shared_explicit_frames: HashSet<u64>,
    /// Frames that share the same inferred host-tracked surface reader commit as another frame.
    pub(crate) surf_shared_inferred_frames: HashSet<u64>,
    /// Highest frame number of this PID with verified consumption/display evidence (`frame.read`,
    /// direct `SHOW` not refused, unique foreign `WAIT` with shown consumer commit, or explicit
    /// `SURF_READ` with shown consumer commit).
    pub(crate) max_read_frame: Option<u64>,
}

impl PidReadState {
    pub(crate) fn build(
        pid: u32,
        way_rows: &[GuestWayRow],
        read_rows: &[GuestReadRow],
        index: &DeepIndex,
    ) -> Self {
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
