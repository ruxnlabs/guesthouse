//! DXGI and Guesthouse.Ruxnumd.Lens. The driver's events carry their version in
//! the first byte. New fields go after the known prefix. The PID comes from ETW.

use std::collections::BTreeMap;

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
    pub fn driver_fault(&mut self, pid: u32, at: u64, bytes: &[u8]) {
        let [version, kind, a, b, c, d, rest @ ..] = bytes else { return };
        let Some(&what) = KINDS.get(usize::from(*kind).wrapping_sub(1)) else { return };
        let count = u32::from_le_bytes([*a, *b, *c, *d]);
        if count == 0 {
            return;
        }
        let text = if *version == 0 {
            &[][..]
        } else {
            let Some(end) = rest.iter().take(121).position(|&b| b == 0) else { return };
            &rest[..end]
        };
        self.add(pid, at, what, count, || String::from_utf8_lossy(text).into_owned());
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

#[derive(Clone, Copy, Debug)]
struct Commit {
    frame: u64,
    ctx: u16,
    queue: u16,
    serial: u32,
    number: u64,
}

fn parse_commit(bytes: &[u8], tid: u32, at: u64) -> Option<(u32, u64, Commit)> {
    let c = Commit {
        frame: u64::from_le_bytes(bytes.get(1..9)?.try_into().ok()?),
        ctx: u16::from_le_bytes(bytes.get(9..11)?.try_into().ok()?),
        queue: u16::from_le_bytes(bytes.get(11..13)?.try_into().ok()?),
        serial: u32::from_le_bytes(bytes.get(13..17)?.try_into().ok()?),
        number: u64::from_le_bytes(bytes.get(17..25)?.try_into().ok()?),
    };
    if c.frame == 0 || c.number == 0 || c.serial == 0 {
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

#[derive(Debug)]
struct Present {
    pid: u32,
    tid: u32,
    start: u64,
    end: Option<u64>,
    commit: Option<Commit>,
}

/// Bound both incomplete calls and the rows sent to the host. When the run
/// gets long keep every second, then every fourth, etc., plus the last one.
#[derive(Debug, Default)]
pub struct Ways {
    pending: std::collections::VecDeque<Present>,
    rows: Vec<Present>,
    last: Option<Present>,
    stride: usize,
    seen: usize,
}

impl Ways {
    pub fn start(&mut self, pid: u32, tid: u32, start: u64) {
        if self.pending.len() >= 128 {
            self.pending.pop_front();
        }
        self.pending.push_back(Present { pid, tid, start, end: None, commit: None });
    }

    pub fn stop(&mut self, pid: u32, tid: u32, at: u64) {
        if let Some(i) = self
            .pending
            .iter()
            .rposition(|p| p.pid == pid && p.tid == tid && p.end.is_none() && p.start <= at)
        {
            self.pending[i].end = Some(at);
            self.take_ready(i);
        }
    }

    pub fn commit(&mut self, pid: u32, tid: u32, at: u64, bytes: &[u8]) {
        let Some((tid, stamp, commit)) = parse_commit(bytes, tid, at) else { return };
        if let Some(i) = self.pending.iter().rposition(|p| {
            p.pid == pid && p.tid == tid && p.start <= stamp && p.end.is_none_or(|end| stamp <= end)
        }) {
            self.pending[i].commit = Some(commit);
            self.take_ready(i);
        }
    }

    fn take_ready(&mut self, i: usize) {
        if self.pending[i].end.is_none() || self.pending[i].commit.is_none() {
            return;
        }
        let p = self.pending.remove(i).unwrap();
        self.stride = self.stride.max(1);
        if self.rows.len() == 300 {
            self.rows = std::mem::take(&mut self.rows).into_iter().step_by(2).collect();
            self.stride = self.stride.saturating_mul(2);
        }
        if self.seen.is_multiple_of(self.stride) {
            self.rows.push(p);
            self.last = None;
        } else {
            self.last = Some(p);
        }
        self.seen = self.seen.saturating_add(1);
    }

    pub fn rows(self, folder: &guesthouse_lens_capture::FrameFolder) -> Vec<[u64; 8]> {
        let mut rows: Vec<_> = self
            .rows
            .into_iter()
            .chain(self.last)
            .filter_map(|p| {
                let c = p.commit?;
                // Present_Start also sees calls which never entered the driver. Number
                // these exactly as frame.times did, even when the DDI count differs.
                let frame = folder.present_number(p.pid, p.start)?;
                Some([
                    u64::from(p.pid),
                    frame,
                    p.start,
                    p.end?,
                    u64::from(c.ctx),
                    u64::from(c.queue),
                    u64::from(c.serial),
                    c.number,
                ])
            })
            .collect();
        rows.sort_unstable_by_key(|r| r[2]);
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
    fn long_runs_and_unmatched_presents_stay_bounded() {
        let mut ways = Ways::default();
        for start in 1..=5000 {
            ways.start(42, 4, start);
            ways.stop(42, 4, start);
        }
        assert_eq!(ways.pending.len(), 128);
        for start in 5001..=25000 {
            ways.start(42, 4, start);
            // The old prefix alone. A missing writer must never get a row.
            let mut bytes = [0; 25];
            bytes[1] = 1;
            bytes[13] = 7;
            ways.commit(42, 4, start, &bytes);
            bytes[17] = 2;
            ways.commit(42, 4, start, &bytes);
            ways.stop(42, 4, start);
        }
        assert_eq!(ways.seen, 20_000);
        assert!(ways.rows.len() <= 300);
        assert_eq!(ways.rows.first().unwrap().start, 5001);
        assert_eq!(ways.last.as_ref().or_else(|| ways.rows.last()).unwrap().start, 25000);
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
        assert_eq!(ways.rows(&folder), [[42, 2, 20, 26, 7, 0, 77, 31], [42, 3, 30, 35, 7, 0, 77, 31]]);
    }
}
