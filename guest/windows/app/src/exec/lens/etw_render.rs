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
}
