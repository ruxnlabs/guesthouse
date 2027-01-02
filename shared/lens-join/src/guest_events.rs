//! Bounded decoders for untrusted guest Lens events (`frame.times`, `frame.profile`, `frame.way`).
//!
//! Every count, array length, string length, and numeric value from the guest is bounded and
//! validated so hostile guest payloads can never cause unbounded allocation, overflow, or panics.

use crate::clock::ClockModel;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

/// Hard caps protecting the host from hostile guest `frame.times` / `frame.way` payloads.
pub const MAX_FRAME_TIMES_EVENTS: usize = 16;
pub const MAX_DELTAS_B64_BYTES: usize = 24_576;
pub const MAX_FRAMES_PER_EVENT: usize = 32_768;
pub const MAX_TOTAL_FRAMES: usize = 65_536;
pub const MAX_UNIT_NS: u64 = 1_000_000_000;
/// Single frame duration cap (1 hour in ns).
pub const MAX_FRAME_DUR_NS: u64 = 3_600_000_000_000;
/// Maximum `busiest_thread_ms` accepted from `frame.profile` (1 hour).
pub const MAX_BUSIEST_THREAD_MS: f64 = 3_600_000.0;

/// One decoded guest frame interval mapped to Mac `mach_absolute_time` nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestFrame {
    pub pid: u32,
    pub frame: u64,
    pub start_mach_ns: u64,
    pub end_mach_ns: u64,
    pub dur_ns: u64,
}

/// Summary extracted from guest `frame.profile` events.
#[derive(Debug, Default, Clone)]
pub struct GuestProfileInfo {
    /// Per-PID `busiest_thread_ms` when `frame.profile` carries a `pid`.
    pub busiest_by_pid: BTreeMap<u32, f64>,
    /// Unscoped `busiest_thread_ms` when `frame.profile` has NO `pid` (used ONLY if a single
    /// process presented frames; never promoted from a PID-specific profile).
    pub busiest_global: Option<f64>,
    /// Primary guest PID seen in `frame.profile` (for zero-frame runs without `frame.times`).
    pub primary_pid: Option<u32>,
}

impl GuestProfileInfo {
    pub fn busiest_for(&self, pid: u32, single_presenter: bool) -> Option<f64> {
        self.busiest_by_pid
            .get(&pid)
            .copied()
            .or_else(|| single_presenter.then_some(self.busiest_global).flatten())
    }
}

/// Decoded guest `frame.times` intervals plus counts of frames excluded for crossing a VM pause or
/// offset transition.
#[derive(Debug, Default, Clone)]
pub struct DecodedFrameTimes {
    pub by_pid: BTreeMap<u32, Vec<GuestFrame>>,
    pub excluded_pause_by_pid: BTreeMap<u32, u64>,
}

/// Extracts all distinct non-zero PIDs declared in guest `frame.times` events, even when clock
/// alignment is unavailable.
pub fn extract_frame_times_pids(events: &[Value]) -> Vec<u32> {
    let mut seen = HashSet::new();
    let mut pids = Vec::new();
    for event in events.iter().filter(|e| is_guest_kind(e, "frame.times")).take(MAX_FRAME_TIMES_EVENTS) {
        let Some(pid) = event["data"]["pid"].as_u64().and_then(|p| u32::try_from(p).ok()).filter(|&p| p > 0)
        else {
            continue;
        };
        if seen.insert(pid) {
            pids.push(pid);
        }
    }
    pids
}

const MAX_FALLBACK_EVENTS: usize = 256;
const MAX_FALLBACK_GUEST_PIDS: usize = 64;

/// Extracts fallback guest PIDs from non-`frame.times` diagnostic events (`render.fault`,
/// `crash.dump`, `hang.stacks`, `frame.profile`, and Linux/structured `lens.status`) for
/// zero-frame runs without `frame.times`. Strictly bounded against untrusted guest payloads.
pub fn extract_fallback_guest_pids(events: &[Value]) -> Vec<u32> {
    fn push_pid(seen: &mut HashSet<u32>, pids: &mut Vec<u32>, raw: Option<u64>) {
        if pids.len() >= MAX_FALLBACK_GUEST_PIDS {
            return;
        }
        if let Some(pid) = raw.and_then(|p| u32::try_from(p).ok()).filter(|&p| p > 0)
            && seen.insert(pid)
        {
            pids.push(pid);
        }
    }

    let mut seen = HashSet::new();
    let mut pids = Vec::new();
    for event in events.iter().take(MAX_FALLBACK_EVENTS) {
        if pids.len() >= MAX_FALLBACK_GUEST_PIDS {
            break;
        }
        if event["source"].as_str() == Some("host") {
            continue;
        }
        let kind = event["kind"].as_str().unwrap_or("");
        if kind == "lens.status" {
            let data = &event["data"];
            let declares_pids = data["guest_os"].as_str() == Some("linux")
                || data.get("primary_pid").is_some()
                || data.get("pids").is_some();
            if !declares_pids {
                continue;
            }
            push_pid(&mut seen, &mut pids, data["primary_pid"].as_u64());
            push_pid(&mut seen, &mut pids, event["pid"].as_u64());
            push_pid(&mut seen, &mut pids, data["pid"].as_u64());
            if let Some(arr) = data["pids"].as_array() {
                for item in arr.iter().take(MAX_FALLBACK_GUEST_PIDS) {
                    push_pid(&mut seen, &mut pids, item.as_u64());
                }
            }
            continue;
        }
        if !matches!(kind, "render.fault" | "crash.dump" | "hang.stacks" | "frame.profile") {
            continue;
        }
        push_pid(&mut seen, &mut pids, event["pid"].as_u64());
        push_pid(&mut seen, &mut pids, event["data"]["pid"].as_u64());
    }
    pids
}

/// Decodes all guest `frame.times` events into per-PID sorted, deduplicated [`GuestFrame`] lists,
/// mapping both endpoints of every frame individually and excluding any frame that crosses a VM
/// pause or uncertain `counter_offset` transition.
pub fn decode_frame_times(events: &[Value], clock: &ClockModel) -> BTreeMap<u32, Vec<GuestFrame>> {
    decode_frame_times_detailed(events, clock).by_pid
}

/// Like [`decode_frame_times`], also returning how many frames per PID were excluded because they
/// crossed a VM pause or uncertain offset jump.
pub fn decode_frame_times_detailed(events: &[Value], clock: &ClockModel) -> DecodedFrameTimes {
    let mut by_pid: BTreeMap<u32, Vec<GuestFrame>> = BTreeMap::new();
    let mut excluded_pause_by_pid: BTreeMap<u32, u64> = BTreeMap::new();
    let mut seen_keys: HashSet<(u32, u64)> = HashSet::new();
    let mut total_frames = 0usize;

    for event in events.iter().filter(|e| is_guest_kind(e, "frame.times")).take(MAX_FRAME_TIMES_EVENTS) {
        if total_frames >= MAX_TOTAL_FRAMES {
            break;
        }
        let data = &event["data"];
        let Some(pid) = data["pid"].as_u64().and_then(|p| u32::try_from(p).ok()).filter(|&p| p > 0) else {
            continue;
        };
        let Some(from_qpc) = data["from_qpc"].as_u64() else {
            continue;
        };
        let Some(first) = data["first"].as_u64().filter(|&f| f >= 1) else {
            continue;
        };
        let Some(count) = data["count"].as_u64().filter(|&c| c >= 2) else {
            continue;
        };
        let Some(unit_ns) = data["unit_ns"].as_u64().filter(|&u| (1..=MAX_UNIT_NS).contains(&u)) else {
            continue;
        };
        let Some(deltas_b64) = data["deltas"].as_str() else {
            continue;
        };
        if deltas_b64.len() > MAX_DELTAS_B64_BYTES {
            continue;
        }
        if clock.alignment() == crate::clock::ClockAlignment::None {
            continue;
        }
        let Some(expected_deltas) = usize::try_from(count - 1).ok() else {
            continue;
        };
        if expected_deltas == 0 || expected_deltas > MAX_FRAMES_PER_EVENT {
            continue;
        }
        let Some(raw_bytes) = decode_base64(deltas_b64) else {
            continue;
        };
        let Some(deltas) = decode_uleb128_list_strict(&raw_bytes, expected_deltas) else {
            continue;
        };
        if deltas.len() != expected_deltas {
            continue;
        }
        let cmd_window = clock.command_window_mach_ns();
        let entry = by_pid.entry(pid).or_default();
        let mut cum_ns = 0u64;
        for (idx, delta_units) in deltas.into_iter().enumerate() {
            if total_frames >= MAX_TOTAL_FRAMES {
                break;
            }
            let Some(dur_ns) = delta_units.checked_mul(unit_ns) else {
                break;
            };
            if dur_ns > MAX_FRAME_DUR_NS {
                break;
            }
            let Some(next_cum_ns) = cum_ns.checked_add(dur_ns) else {
                break;
            };
            // `from_qpc` is Present `first`; `deltas[idx]` spans Present `first + idx` to
            // Present `first + idx + 1`, so the frame ending at that present is `first + idx + 1`.
            let Some(frame_no) = first.checked_add(idx as u64).and_then(|n| n.checked_add(1)) else {
                break;
            };
            let start = clock.qpc_plus_ns_to_mach_ns(from_qpc, cum_ns);
            let end = clock.qpc_plus_ns_to_mach_ns(from_qpc, next_cum_ns);
            cum_ns = next_cum_ns;

            if dur_ns == 0 {
                continue;
            }
            let expected_mach_dur = clock.scale_dur_ns(dur_ns);
            match (start, end) {
                (Some(s), Some(e))
                    if !s.uncertain
                        && !e.uncertain
                        && s.segment == e.segment
                        && e.mach_ns >= s.mach_ns
                        && expected_mach_dur.is_some_and(|exp| {
                            e.mach_ns.saturating_sub(s.mach_ns).abs_diff(exp) <= 1_000
                        }) =>
                {
                    if let Some((win_start, win_end)) = cmd_window {
                        // A frame counts only if it genuinely overlaps the command AND both ends
                        // lie within the command with a tolerance of at most one frame (capped at
                        // half the command span so a hostile frame longer than the command cannot
                        // inflate its own tolerance).
                        let cmd_dur = win_end.saturating_sub(win_start);
                        let tol = dur_ns.min(cmd_dur / 2);
                        let lo = win_start.saturating_sub(tol);
                        let hi = win_end.saturating_add(tol);
                        if e.mach_ns <= win_start || s.mach_ns >= win_end || s.mach_ns < lo || e.mach_ns > hi
                        {
                            continue;
                        }
                    }
                    if seen_keys.insert((pid, frame_no)) {
                        entry.push(GuestFrame {
                            pid,
                            frame: frame_no,
                            start_mach_ns: s.mach_ns,
                            end_mach_ns: e.mach_ns,
                            dur_ns,
                        });
                        total_frames += 1;
                    }
                }
                _ => {
                    *excluded_pause_by_pid.entry(pid).or_insert(0) += 1;
                }
            }
        }
    }

    for frames in by_pid.values_mut() {
        frames.sort_by_key(|f| (f.start_mach_ns, f.frame));
    }
    by_pid.retain(|_, v| !v.is_empty());
    DecodedFrameTimes { by_pid, excluded_pause_by_pid }
}

/// Reads `busiest_thread_ms` and optional primary PID from guest `frame.profile` events.
pub fn decode_profile_info(events: &[Value]) -> GuestProfileInfo {
    let mut info = GuestProfileInfo::default();
    for event in events.iter().filter(|e| is_guest_kind(e, "frame.profile")) {
        let pid = event["pid"]
            .as_u64()
            .or_else(|| event["data"]["pid"].as_u64())
            .and_then(|p| u32::try_from(p).ok())
            .filter(|&p| p > 0);
        if info.primary_pid.is_none() {
            info.primary_pid = pid;
        }
        let busiest = event["data"]["busiest_thread_ms"]
            .as_f64()
            .filter(|&ms| ms.is_finite() && (0.0..=MAX_BUSIEST_THREAD_MS).contains(&ms));
        if let Some(ms) = busiest {
            if let Some(p) = pid {
                info.busiest_by_pid.entry(p).or_insert(ms);
            } else {
                info.busiest_global.get_or_insert(ms);
            }
        }
    }
    info
}

pub(crate) fn is_guest_kind(event: &Value, kind: &str) -> bool {
    event["kind"].as_str() == Some(kind) && event["source"].as_str() != Some("host")
}

/// Strict RFC 4648 base64 decoder (valid padded or unpadded form, rejecting non-base64 bytes,
/// surplus padding, or non-zero trailing pad bits).
pub fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    let mut pad_count = 0usize;
    let mut out = Vec::with_capacity((bytes.len() / 4 + 1) * 3);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;

    for &b in bytes {
        if b == b'=' {
            pad_count += 1;
            continue;
        }
        if pad_count > 0 {
            return None;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    let data_len = bytes.len() - pad_count;
    let valid_pad = match data_len % 4 {
        0 => pad_count == 0,
        2 => pad_count == 0 || pad_count == 2,
        3 => pad_count == 0 || pad_count == 1,
        _ => false,
    };
    if !valid_pad {
        return None;
    }
    // Reject non-zero trailing pad bits (non-canonical base64).
    if acc != 0 {
        return None;
    }
    Some(out)
}

/// Encodes unsigned integers as LEB128 then RFC 4648 base64 (used by tests and callers).
pub fn encode_uleb128_base64(values: &[u64]) -> String {
    let mut raw = Vec::with_capacity(values.len() * 2);
    for &mut_val in values {
        let mut v = mut_val;
        loop {
            let mut byte = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                byte |= 0x80;
            }
            raw.push(byte);
            if v == 0 {
                break;
            }
        }
    }
    encode_base64(&raw)
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Decodes unsigned LEB128 integers strictly, returning `None` if any varint is truncated,
/// overflows `u64`, or if trailing bytes remain past `limit`.
pub fn decode_uleb128_list_strict(bytes: &[u8], limit: usize) -> Option<Vec<u64>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        if out.len() >= limit {
            return None;
        }
        let mut val = 0u64;
        let mut shift = 0u32;
        let mut finished = false;
        while pos < bytes.len() {
            let byte = bytes[pos];
            pos += 1;
            let low = u64::from(byte & 0x7f);
            if shift == 63 && low > 1 {
                return None;
            }
            if shift >= 64 {
                return None;
            }
            val |= low << shift;
            if (byte & 0x80) == 0 {
                finished = true;
                break;
            }
            shift += 7;
        }
        if !finished {
            return None;
        }
        out.push(val);
    }
    Some(out)
}

/// Decodes up to `limit` unsigned LEB128 integers, returning an empty list on truncated or
/// overflowing inputs.
pub fn decode_uleb128_list(bytes: &[u8], limit: usize) -> Vec<u64> {
    decode_uleb128_list_strict(bytes, limit).unwrap_or_default()
}
