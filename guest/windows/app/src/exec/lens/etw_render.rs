//! DXGI and Guesthouse.Ruxnumd.Lens. The driver's events carry their version in
//! the first byte. New fields go after the known prefix. The PID comes from ETW.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, VecDeque};

#[cfg(windows)]
pub const GUID_RUXNUMD_LENS: windows_sys::core::GUID =
    windows_sys::core::GUID::from_u128(0x1FFD689B_213C_5548_CBD8_671C03DA8E7F);

pub const FAULT: u8 = 10;
const KINDS: [&str; 7] =
    ["left_out", "stand_in", "call_failed", "device_lost", "pipeline_failed", "unsupported", "dxmt_error"];

#[derive(Debug)]
pub struct Fault {
    pub pid: u32,
    pub first_qpc: u64,
    pub count: u64,
    pub detail: String,
}

#[derive(Default, Debug)]
pub struct Faults(pub BTreeMap<&'static str, Fault>);

impl Faults {
    fn add(&mut self, pid: u32, at: u64, what: &'static str, count: u32, detail: impl FnOnce() -> String) {
        let entry = self.0.entry(what).or_insert_with(|| Fault {
            pid,
            first_qpc: at,
            count: 0,
            detail: String::new(),
        });
        if entry.count == 0 || at < entry.first_qpc {
            entry.pid = pid;
            entry.first_qpc = at;
            entry.detail = detail();
        }
        entry.count = entry.count.saturating_add(u64::from(count));
    }

    /// version:u8, kind:u8, count:u32, then (v1 and later) a zero-terminated short text.
    pub fn decode_fault(bytes: &[u8]) -> Option<(&'static str, u32, &[u8])> {
        let [version, kind, a, b, c, d, rest @ ..] = bytes else { return None };
        let &what = KINDS.get(usize::from(*kind).wrapping_sub(1))?;
        let count = u32::from_le_bytes([*a, *b, *c, *d]);
        if count == 0 {
            return None;
        }
        let text = if *version == 0 {
            &[][..]
        } else {
            let end = rest.iter().take(121).position(|&b| b == 0)?;
            &rest[..end]
        };
        Some((what, count, text))
    }

    pub fn driver_fault(&mut self, pid: u32, at: u64, bytes: &[u8]) {
        if let Some((what, count, text)) = Self::decode_fault(bytes) {
            self.add(pid, at, what, count, || String::from_utf8_lossy(text).into_owned());
        }
    }

    /// Present_Stop has Result (HRESULT) first. DXGI_STATUS_* succeeds, and
    /// DO_NOT_WAIT may legitimately report DXGI_ERROR_WAS_STILL_DRAWING.
    pub fn present_stop(&mut self, pid: u32, at: u64, bytes: &[u8]) {
        let Some(&result) = bytes.first_chunk() else { return };
        let hr = u32::from_le_bytes(result);
        let reason = match hr {
            0..=0x7fff_ffff | 0x887a_000a => return,
            0x887a_0005 => "DXGI_ERROR_DEVICE_REMOVED",
            0x887a_0006 => "DXGI_ERROR_DEVICE_HUNG",
            0x887a_0007 => "DXGI_ERROR_DEVICE_RESET",
            0x887a_0020 => "DXGI_ERROR_DRIVER_INTERNAL_ERROR",
            _ => "",
        };
        let what = if reason.is_empty() { "call_failed" } else { "device_lost" };
        self.add(pid, at, what, 1, || format!("DXGI Present: 0x{hr:08X} {reason}").trim_end().to_owned());
    }
}

pub const FRAME_COMMIT: u8 = 11;
pub const FRAME_READ: u8 = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Commit {
    ctx: u16,
    queue: u16,
    serial: u32,
    number: u64,
}

fn parse_commit(bytes: &[u8], tid: u32, at: u64) -> Option<(u32, u64, Commit)> {
    let frame = u64::from_le_bytes(bytes.get(1..9)?.try_into().ok()?);
    let c = Commit {
        ctx: u16::from_le_bytes(bytes.get(9..11)?.try_into().ok()?),
        queue: u16::from_le_bytes(bytes.get(11..13)?.try_into().ok()?),
        serial: u32::from_le_bytes(bytes.get(13..17)?.try_into().ok()?),
        number: u64::from_le_bytes(bytes.get(17..25)?.try_into().ok()?),
    };
    if frame == 0 || c.number == 0 || c.serial == 0 {
        return None;
    }
    if bytes[0] == 0 {
        return Some((tid, at, c));
    }
    // A D3D11 completer can say which commit only after Present_Stop.
    let origin = u32::from_le_bytes(bytes.get(25..29)?.try_into().ok()?);
    let stamp = u64::from_le_bytes(bytes.get(29..37)?.try_into().ok()?);
    (origin != 0 && stamp <= at).then_some((origin, stamp, c))
}

// FrameRead has a version byte and two packed commit identities. These are
// in frame.read order, which differs from FrameCommit. Ignore appended fields.
fn parse_read(bytes: &[u8]) -> Option<(Commit, Commit)> {
    fn side(b: &[u8]) -> Option<Commit> {
        let c = Commit {
            ctx: u16::from_le_bytes(b[0..2].try_into().ok()?),
            serial: u32::from_le_bytes(b[2..6].try_into().ok()?),
            queue: u16::from_le_bytes(b[6..8].try_into().ok()?),
            number: u64::from_le_bytes(b[8..16].try_into().ok()?),
        };
        (c.serial != 0 && c.number != 0).then_some(c)
    }
    let writer = side(bytes.get(1..17)?)?;
    let reader = side(bytes.get(17..33)?)?;
    ((writer.ctx, writer.serial) != (reader.ctx, reader.serial)).then_some((writer, reader))
}

#[derive(Debug, Clone)]
pub struct FrameRead {
    pub qpc: u64,
    pub row: [u64; 8],
}

#[derive(Debug, Clone)]
pub struct FrameWay {
    pub row: [u64; 8],
    pub reads: Vec<FrameRead>,
    /// Selection hints only. These are never part of the wire row.
    pub sampled: bool,
    pub slow_rank: usize,
}

#[derive(Debug)]
struct Present {
    pid: u32,
    tid: u32,
    start: u64,
    elapsed: u64,
    end: Option<u64>,
    commit: Option<Commit>,
    reads: Vec<FrameRead>,
}

// DXGI and the user-mode driver have separate ETW buffers. Either stream
// can be ahead by a flush interval, even for calls that have already ended.
const PENDING: usize = 2048;
const EARLY_READS: usize = 256;

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Endpoint {
    qpc: u64,
    stop: bool,
    pid: u32,
    tid: u32,
}

impl Present {
    fn add_read(&mut self, read: FrameRead) {
        // A paused window can be composed indefinitely. Preserve its first
        // few distinct readers, then the latest one.
        if !self.reads.iter().any(|r| r.row == read.row) {
            if self.reads.len() == 4 {
                self.reads.pop();
            }
            self.reads.push(read);
        }
    }
}

pub const SLOWEST: usize = 8;
const PRESENTERS: usize = 64;

#[derive(Default, Debug)]
struct History {
    last_start: Option<u64>,
    // Only rows that left the regular sample. Each Present and its readers
    // have a single owner even while new FrameRead records are arriving.
    slowest: Vec<Present>,
}

/// Bound both incomplete calls and the rows sent to the host. When the run
/// gets long keep every second, then every fourth, etc., plus the last one.
#[derive(Debug, Default)]
pub struct Ways {
    hold: u64,
    newest: u64,
    endpoints: BinaryHeap<Reverse<Endpoint>>,
    reads: VecDeque<(u32, Commit, FrameRead)>,
    pending: VecDeque<Present>,
    // Until DXGI supplies both endpoints, start is the original DDI stamp.
    early: VecDeque<Present>,
    history: BTreeMap<u32, History>,
    rows: Vec<Present>,
    last: Option<Present>,
    stride: usize,
    seen: usize,
}

impl Ways {
    pub fn new(freq: u64) -> Self {
        Self { hold: freq.saturating_add(freq / 2), ..Self::default() }
    }

    pub fn start(&mut self, pid: u32, tid: u32, qpc: u64) {
        self.endpoint(Endpoint { qpc, stop: false, pid, tid });
    }

    pub fn stop(&mut self, pid: u32, tid: u32, qpc: u64) {
        self.endpoint(Endpoint { qpc, stop: true, pid, tid });
    }

    // A presenting thread can migrate between per-CPU ETW buffers. Give
    // both endpoints a flush interval and a half before pairing calls or
    // ranking durations. Under pressure close the oldest entries first.
    fn endpoint(&mut self, e: Endpoint) {
        self.newest = self.newest.max(e.qpc);
        self.endpoints.push(Reverse(e));
        self.drain(self.newest.saturating_sub(self.hold), 2 * PENDING);
    }

    fn drain(&mut self, through: u64, keep: usize) {
        while self.endpoints.len() > keep || self.endpoints.peek().is_some_and(|e| e.0.qpc <= through) {
            let Reverse(e) = self.endpoints.pop().unwrap();
            if e.stop {
                self.finish_call(e.pid, e.tid, e.qpc);
            } else {
                self.open_call(e.pid, e.tid, e.qpc);
            }
        }
    }

    fn open_call(&mut self, pid: u32, tid: u32, start: u64) {
        // A buffer later than the reorder window cannot move this
        // process's clock backwards or close a newer call.
        if self.history.get(&pid).and_then(|h| h.last_start).is_some_and(|last| start < last) {
            return;
        }
        // A missing stop cannot leave an older call open across another
        // present on this thread. Closed entries may still await a commit.
        self.pending.retain(|p| p.pid != pid || p.tid != tid || p.end.is_some());
        self.early.retain(|p| p.pid != pid || p.tid != tid || p.start >= start);
        if self.pending.len() >= PENDING {
            self.pending.pop_front();
        }
        let mut elapsed = 0;
        if self.history.len() < PRESENTERS || self.history.contains_key(&pid) {
            let history = self.history.entry(pid).or_default();
            if let Some(last) = history.last_start {
                elapsed = start.saturating_sub(last);
            }
            history.last_start = Some(start);
        }
        self.pending.push_back(Present {
            pid,
            tid,
            start,
            elapsed,
            end: None,
            commit: None,
            reads: Vec::new(),
        });
    }

    fn finish_call(&mut self, pid: u32, tid: u32, at: u64) {
        if let Some(i) = self
            .pending
            .iter()
            .rposition(|p| p.pid == pid && p.tid == tid && p.end.is_none() && p.start <= at)
        {
            let call = &mut self.pending[i];
            call.end = Some(at);
            if let Some(j) = self
                .early
                .iter()
                .position(|p| p.pid == pid && p.tid == tid && (call.start..=at).contains(&p.start))
            {
                let frame = self.early.remove(j).unwrap();
                self.take_ready(i, frame);
            }
        }
    }

    pub fn commit(&mut self, pid: u32, tid: u32, at: u64, bytes: &[u8]) {
        let Some((tid, stamp, commit)) = parse_commit(bytes, tid, at) else { return };
        // Avoid evicting each producer just before we process its stop
        // when both queues fill at once. Match the older half first.
        if self.early.len() == PENDING {
            self.drain(0, self.endpoints.len() / 2);
        }
        let mut frame = Present {
            pid,
            tid,
            start: stamp,
            elapsed: 0,
            end: None,
            commit: Some(commit),
            reads: Vec::new(),
        };
        self.reads.retain(|(reader_pid, producer, read)| {
            if at.saturating_sub(read.qpc) > self.hold {
                return false;
            }
            if *producer != commit {
                return true;
            }
            if *reader_pid != pid && at.abs_diff(read.qpc) <= self.hold {
                frame.add_read(read.clone());
            }
            false
        });
        if let Some(i) = self.pending.iter().rposition(|p| {
            p.pid == pid && p.tid == tid && p.start <= stamp && p.end.is_some_and(|end| stamp <= end)
        }) {
            self.take_ready(i, frame);
        } else {
            if self.early.len() == PENDING {
                self.early.pop_front();
            }
            self.early.push_back(frame);
        }
    }

    /// DWM lies outside the command. Keep a read only against an exact
    /// FrameCommit from the command, even when Present_Stop hasn't arrived.
    /// A compositor can observe the shared surface before the producer
    /// reports its commit. Hold a few unmatched identities for one window.
    pub fn read(&mut self, reader_pid: u32, qpc: u64, bytes: &[u8]) {
        let Some((w, r)) = parse_read(bytes) else { return };
        let mut frames = self
            .early
            .iter_mut()
            .rev()
            .chain(&mut self.last)
            .chain(self.rows.iter_mut().rev())
            .chain(self.history.values_mut().flat_map(|h| &mut h.slowest));
        let row = [
            u64::from(w.ctx),
            u64::from(w.serial),
            u64::from(w.queue),
            w.number,
            u64::from(r.ctx),
            u64::from(r.serial),
            u64::from(r.queue),
            r.number,
        ];
        let read = FrameRead { qpc, row };
        if let Some(p) = frames.find(|p| p.pid != reader_pid && p.commit == Some(w)) {
            p.add_read(read);
        } else {
            if self.reads.len() == EARLY_READS {
                self.reads.pop_front();
            }
            self.reads.push_back((reader_pid, w, read));
        }
    }

    fn evict(&mut self, p: Present) {
        let Some(history) = self.history.get_mut(&p.pid) else { return };
        let slow = &mut history.slowest;
        let pos = slow.partition_point(|other| (other.elapsed, other.start) >= (p.elapsed, p.start));
        if p.elapsed > 0 && pos < SLOWEST {
            slow.insert(pos, p);
            slow.truncate(SLOWEST);
        }
    }

    fn take_ready(&mut self, i: usize, mut p: Present) {
        let call = self.pending.remove(i).unwrap();
        p.start = call.start;
        p.elapsed = call.elapsed;
        p.end = call.end;
        self.stride = self.stride.max(1);
        if self.rows.len() == 300 {
            for (i, row) in std::mem::take(&mut self.rows).into_iter().enumerate() {
                if i.is_multiple_of(2) {
                    self.rows.push(row);
                } else {
                    self.evict(row);
                }
            }
            self.stride = self.stride.saturating_mul(2);
        }
        if let Some(last) = self.last.take() {
            self.evict(last);
        }
        if self.seen.is_multiple_of(self.stride) {
            self.rows.push(p);
        } else {
            self.last = Some(p);
        }
        self.seen = self.seen.saturating_add(1);
    }

    pub fn rows(mut self, folder: &guesthouse_lens_capture::FrameFolder) -> Vec<FrameWay> {
        self.drain(u64::MAX, 0);
        let regular = self.rows.into_iter().chain(self.last).map(|p| (true, p));
        let extra = self.history.into_values().flat_map(|h| h.slowest).map(|p| (false, p));
        let mut candidates: Vec<_> = regular.chain(extra).collect();
        candidates.sort_unstable_by_key(|(_, p)| (p.pid, std::cmp::Reverse((p.elapsed, p.start))));
        let mut ranks = BTreeMap::<u32, usize>::new();
        let mut rows: Vec<_> = candidates
            .into_iter()
            .filter_map(|(sampled, p)| {
                let c = p.commit?;
                // Present_Start also sees calls which never entered the driver. Number
                // these exactly as frame.times did, even when the DDI count differs.
                let frame = folder.present_number(p.pid, p.start)?;
                let rank = ranks.entry(p.pid).or_default();
                *rank += 1;
                let slow_rank = if p.elapsed > 0 { *rank } else { usize::MAX };
                if !sampled && slow_rank > SLOWEST {
                    return None;
                }
                let row = [
                    u64::from(p.pid),
                    frame,
                    p.start,
                    p.end?,
                    u64::from(c.ctx),
                    u64::from(c.queue),
                    u64::from(c.serial),
                    c.number,
                ];
                Some(FrameWay { row, reads: p.reads, sampled, slow_rank })
            })
            .collect();
        rows.sort_unstable_by_key(|r| r.row[2]);
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_new_malformed_and_absent_provider() {
        let mut faults = Faults::default();
        for bad in [
            &[][..],
            &[1],
            &[1, 0, 1, 0, 0, 0, 0],
            &[1, 99, 1, 0, 0, 0, 0],
            &[1, 1, 0, 0, 0, 0, 0],
            &[1, 1, 1, 0, 0, 0, b'x'],
        ] {
            faults.driver_fault(42, 0, bad);
        }
        assert!(faults.0.is_empty());
        faults.driver_fault(42, 100, &[0, 1, 1, 0, 0, 0]);
        faults.driver_fault(43, 99, &[2, 1, 4, 1, 0, 0, b'x', 0, 0xde]);
        faults.driver_fault(42, 130, &[1, 2, 1, 0, 0, 0, b'y', 0]);
        let f = &faults.0["left_out"];
        assert_eq!((f.count, f.pid, f.first_qpc, f.detail.as_str()), (261, 43, 99, "x"));
        assert_eq!(faults.0["stand_in"].detail, "y");
    }

    #[test]
    fn dxgi_result_is_an_hresult() {
        let mut faults = Faults::default();
        faults.present_stop(1, 1, &[0xff; 3]);
        for hr in [0u32, 1, 0x087a_0001, 0x887a_000a] {
            faults.present_stop(1, 1, &hr.to_le_bytes());
        }
        assert!(faults.0.is_empty());
        for hr in [0x887a_0005u32, 0x887a_0006, 0x887a_0007, 0x887a_0020, 0x8000_4005] {
            faults.present_stop(1, 2, &hr.to_le_bytes());
        }
        assert_eq!(faults.0["device_lost"].count, 4);
        assert!(faults.0["device_lost"].detail.contains("DXGI_ERROR_DEVICE_REMOVED"));
        assert_eq!(faults.0["call_failed"].count, 1);
    }

    #[test]
    fn frame_read_uses_the_two_full_commit_identities() {
        // The same bytes as the driver's host test, including queue zero on the reader.
        let mut bytes: Vec<u8> = (0..=32).collect();
        bytes[0] = 1;
        bytes[23..25].fill(0);
        for n in 0..bytes.len() {
            assert!(parse_read(&bytes[..n]).is_none());
        }
        let (w, r) = parse_read(&bytes).unwrap();
        assert_eq!(
            (w.ctx, w.serial, w.queue, w.number),
            (0x0201, 0x0605_0403, 0x0807, 0x100f_0e0d_0c0b_0a09)
        );
        assert_eq!((r.ctx, r.serial, r.queue, r.number), (0x1211, 0x1615_1413, 0, 0x201f_1e1d_1c1b_1a19));
        bytes[0] = 2;
        bytes.push(222);
        assert_eq!(parse_read(&bytes), Some((w, r)));
        for range in [3..7, 9..17, 19..23, 25..33] {
            let mut bad = bytes.clone();
            bad[range].fill(0);
            assert!(parse_read(&bad).is_none());
        }
        bytes.copy_within(1..7, 17);
        assert!(parse_read(&bytes).is_none());
    }

    fn read_event(commit: u64) -> [u8; 33] {
        let mut bytes = [0; 33];
        bytes[0] = 1;
        bytes[3] = 7;
        bytes[9..17].copy_from_slice(&commit.to_le_bytes());
        bytes[17] = 3;
        bytes[19] = 9;
        bytes[25] = 1;
        bytes
    }

    #[test]
    fn two_cpu_buffers_can_deliver_the_second_present_before_the_first() {
        let mut ways = Ways::new(1000);
        let mut folder = guesthouse_lens_capture::FrameFolder::new(1000, 20.0, false);
        let mut commit = [0; 25];
        commit[1] = 1;
        commit[13] = 7;
        for start in [100, 110, 120] {
            commit[17] = start as u8;
            ways.commit(42, 4, start + 1, &commit);
        }
        for start in [110, 100, 120] {
            ways.start(42, 4, start);
            ways.stop(42, 4, start + 2);
            folder.push_for(42, start, guesthouse_lens_capture::FoldEvent::Present, &mut |_| 0);
        }
        folder.finish(&mut |_| 0);
        let rows = ways.rows(&folder);
        assert_eq!(
            rows.iter().map(|w| (w.row[7], w.slow_rank)).collect::<Vec<_>>(),
            [(100, usize::MAX), (110, 2), (120, 1)]
        );
    }

    #[test]
    fn the_compositor_can_read_a_surface_before_the_driver_reports_its_present() {
        let mut ways = Ways::new(1000);
        let mut commit = [0; 25];
        commit[1] = 1;
        commit[13] = 7;
        commit[17] = 2;
        for i in 1..=1000 {
            ways.read(44, 1, &read_event(100 + i));
        }
        assert_eq!(ways.reads.len(), EARLY_READS);
        ways.read(44, 1, &read_event(2));
        ways.read(42, 2000, &read_event(2));
        ways.read(43, 2001, &read_event(2));
        ways.start(42, 4, 2000);
        ways.stop(42, 4, 2004);
        ways.commit(42, 4, 2003, &commit);
        ways.drain(u64::MAX, 0);
        let reads = &ways.rows[0].reads;
        assert_eq!(reads.iter().map(|r| r.qpc).collect::<Vec<_>>(), [2001]);
    }

    #[test]
    fn only_a_different_process_reading_a_present_of_this_run_is_kept() {
        let mut ways = Ways::default();
        ways.start(42, 4, 10);
        let mut commit = [0; 25];
        commit[1] = 1;
        commit[13] = 7;
        commit[17] = 2;
        ways.commit(42, 4, 11, &commit);
        let mut read = read_event(2);
        ways.read(42, 12, &read);
        for i in [1, 3, 7, 9] {
            read[i] += 1;
            ways.read(44, 13, &read);
            read[i] -= 1;
        }
        assert!(ways.pending[0].reads.is_empty());
        ways.read(44, 14, &read);
        ways.stop(42, 4, 15);
        ways.read(44, 16, &read);
        let first = &ways.rows[0].reads;
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].qpc, 14);
        assert_eq!(first[0].row, [0, 7, 0, 2, 3, 9, 0, 1]);
        for number in 2u64..=1000 {
            read[25..33].copy_from_slice(&number.to_le_bytes());
            ways.read(44, number + 16, &read);
        }
        let kept: Vec<_> = ways.rows[0].reads.iter().map(|r| r.row[7]).collect();
        assert_eq!(kept, [1, 2, 3, 1000]);
    }

    #[test]
    fn a_new_start_expires_an_unclosed_call_only_on_its_own_thread() {
        let mut ways = Ways::default();
        ways.start(42, 4, 10);
        ways.stop(42, 4, 11);
        ways.start(42, 4, 12);
        ways.start(42, 5, 13);
        ways.start(43, 4, 14);
        ways.start(42, 4, 15);
        assert_eq!(ways.pending.iter().map(|p| p.start).collect::<Vec<_>>(), [10, 13, 14, 15]);
        ways.stop(42, 4, 16);
        ways.stop(42, 4, 20);
        assert_eq!(ways.pending[0].end, Some(11));
    }

    #[test]
    fn commits_and_reads_can_arrive_a_buffer_ahead_of_dxgi_or_behind_it() {
        for first in [true, false] {
            let mut ways = Ways::default();
            let mut folder = guesthouse_lens_capture::FrameFolder::default();
            let mut commit = [0; 25];
            commit[1] = 1;
            commit[13] = 7;
            for dxgi in [first, !first] {
                for n in 1u64..=1000 {
                    let at = n * 10;
                    if dxgi {
                        ways.start(42, 4, at);
                        ways.stop(42, 4, at + 3);
                        folder.push_for(42, at, guesthouse_lens_capture::FoldEvent::Present, &mut |_| 0);
                    } else {
                        commit[17..25].copy_from_slice(&n.to_le_bytes());
                        ways.commit(42, 4, at + 1, &commit);
                        ways.read(44, at + 4, &read_event(n));
                    }
                }
            }
            folder.finish(&mut |_| 0);
            let rows = ways.rows(&folder);
            assert_eq!(rows.first().map(|w| w.row[1]), Some(1));
            assert_eq!(rows.last().map(|w| w.row[1]), Some(1000));
            for way in rows {
                assert_eq!(way.row[7], way.row[1]);
                assert_eq!(way.reads[0].row[3], way.row[1]);
            }
        }
    }

    #[test]
    fn a_full_reorder_window_does_not_evict_every_matching_commit() {
        let mut ways = Ways::new(1_000_000);
        let mut commit = [0; 25];
        commit[1] = 1;
        commit[13] = 7;
        for i in 1..=3 * PENDING as u64 {
            let at = i * 10;
            ways.start(42, 4, at);
            commit[17..25].copy_from_slice(&i.to_le_bytes());
            ways.commit(42, 4, at + 1, &commit);
            ways.stop(42, 4, at + 2);
            assert!(ways.early.len() <= PENDING && ways.endpoints.len() <= 2 * PENDING);
        }
        ways.drain(u64::MAX, 0);
        assert_eq!(ways.seen, 3 * PENDING);
    }

    #[test]
    fn long_runs_and_unmatched_presents_stay_bounded() {
        let mut ways = Ways::default();
        for start in 1..=5000 {
            ways.start(42, 4, start);
            ways.stop(42, 4, start);
        }
        assert_eq!(ways.pending.len(), PENDING);
        for start in 5001..=25000 {
            ways.start(42, 4, start);
            // The old prefix alone. A missing writer must never get a row.
            let mut bytes = [0; 25];
            bytes[1] = 1;
            bytes[13] = 7;
            ways.commit(42, 4, start, &bytes);
            bytes[17..25].copy_from_slice(&start.to_le_bytes());
            ways.commit(42, 4, start, &bytes);
            ways.stop(42, 4, start);
            ways.read(44, start + 1, &read_event(start));
        }
        assert_eq!(ways.seen, 20_000);
        assert!(ways.rows.len() <= 300);
        assert_eq!(ways.rows.first().unwrap().start, 5001);
        assert_eq!(ways.last.as_ref().or_else(|| ways.rows.last()).unwrap().start, 25000);
        for p in ways.rows.iter().chain(&ways.last) {
            assert_eq!(p.reads.len(), 1);
            assert_eq!(p.reads[0].row[3], p.start);
        }
    }

    #[test]
    fn only_a_commit_inside_its_own_present_matches_even_when_reported_late() {
        use guesthouse_lens_capture::{FoldEvent, FrameFolder};
        let mut folder = FrameFolder::default();
        for start in [10, 20, 30] {
            folder.push_for(42, start, FoldEvent::Present, &mut |_| 0);
        }
        folder.finish(&mut |_| 0);
        let mut bytes = vec![0];
        bytes.extend(1u64.to_le_bytes());
        bytes.extend(7u16.to_le_bytes());
        bytes.extend(0u16.to_le_bytes());
        bytes.extend(77u32.to_le_bytes());
        bytes.extend(31u64.to_le_bytes());
        let mut ways = Ways::default();
        ways.start(42, 4, 20);
        ways.commit(42, 5, 23, &bytes);
        ways.commit(43, 4, 23, &bytes);
        ways.stop(42, 4, 26);
        ways.start(42, 4, 30);
        ways.commit(42, 4, 32, &bytes);
        ways.stop(42, 4, 35);
        assert_eq!(ways.rows.len(), 1);
        bytes[0] = 2;
        bytes.extend(4u32.to_le_bytes());
        bytes.extend(23u64.to_le_bytes());
        for len in 0..bytes.len() {
            assert!(parse_commit(&bytes[..len], 9, 40).is_none());
        }
        bytes.push(222);
        ways.commit(42, 9, 40, &bytes);
        let rows: Vec<_> = ways.rows(&folder).into_iter().map(|w| w.row).collect();
        assert_eq!(rows, [[42, 2, 20, 26, 7, 0, 77, 31], [42, 3, 30, 35, 7, 0, 77, 31]]);
    }
}
