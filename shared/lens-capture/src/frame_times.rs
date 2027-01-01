//! The data of a `frame.times` event. Presents are numbered from 1 within each process.
//! The first is at `from_qpc`. There are `count - 1` unsigned deltas to successive presents.
//! Adjacent windows share their boundary present so no interval between them is lost.

use serde::{Deserialize, Serialize};

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const UNIT_NS: u64 = 1_000;
// Leaves 496 bytes of a 4096-byte event for the envelope and the other fields.
const MAX_BYTES: usize = 2_700;
const MAX_WINDOWS: usize = 3;

/// Pack unsigned time differences, in units of `unit_ns`, as canonical LEB128 bytes
/// followed by standard base64 with padding. The first present has no delta.
pub fn pack_deltas(deltas: &[u64]) -> String {
    let mut bytes = Vec::new();
    for &delta in deltas {
        let mut n = delta;
        while n >= 128 {
            bytes.push((n as u8) | 128);
            n >>= 7;
        }
        bytes.push(n as u8);
    }
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let mut word = 0u32;
        for (i, &byte) in chunk.iter().enumerate() {
            word |= u32::from(byte) << (16 - 8 * i);
        }
        for i in 0..4 {
            text.push(if i <= chunk.len() {
                ALPHABET[(word >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    text
}

/// Read what [`pack_deltas`] wrote. Reject incomplete, overflowing and non-canonical
/// encodings or strings larger than a complete Lens event (4096 bytes).
/// Values are still in the event's units, without the initial QPC reading.
pub fn unpack_deltas(text: &str) -> Option<Vec<u64>> {
    if text.len() > crate::MAX_EVENT_LINE_BYTES || !text.len().is_multiple_of(4) {
        return None;
    }
    let mut deltas = Vec::new();
    let (mut value, mut shift) = (0u64, 0);
    let (mut bits, mut left) = (0u16, 0);
    let body = text.trim_end_matches('=');
    for ch in body.bytes() {
        let six = ALPHABET.iter().position(|&b| b == ch)?;
        bits = bits << 6 | six as u16;
        left += 6;
        if left < 8 {
            continue;
        }
        left -= 8;
        let byte = (bits >> left) as u8;
        if (shift == 63 && byte > 1) || (shift > 0 && byte == 0) {
            return None;
        }
        value |= u64::from(byte & 127) << shift;
        if byte & 128 == 0 {
            deltas.push(value);
            (value, shift) = (0, 0);
        } else {
            shift += 7;
        }
    }
    let padding = text.len() - body.len();
    (shift == 0 && left <= 4 && padding == left / 2 && bits & ((1 << left) - 1) == 0).then_some(deltas)
}

/// One contiguous window of DXGI Present_Start times of a single process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameTimes {
    pub pid: u32,
    pub from_qpc: u64,
    pub first: u64,
    pub count: u64,
    pub unit_ns: u64,
    pub deltas: String,
}

impl FrameTimes {
    /// Nanoseconds from `from_qpc` for every present, including zero for the first.
    /// No allocation depends on an untrusted count.
    pub fn offsets_ns(&self) -> Option<Vec<u64>> {
        let deltas = unpack_deltas(&self.deltas)?;
        if self.first == 0 || self.unit_ns == 0 || self.count != 1 + deltas.len() as u64 {
            return None;
        }
        let mut times = Vec::with_capacity(deltas.len() + 1);
        let mut offset = 0u64;
        times.push(offset);
        for delta in deltas {
            offset = offset.checked_add(delta.checked_mul(self.unit_ns)?)?;
            times.push(offset);
        }
        Some(times)
    }
}

struct Series<'a> {
    pid: u32,
    done: &'a [u64],
    slots: usize,
}

impl Series<'_> {
    fn window(&self, freq: u64, start: usize, end: usize) -> FrameTimes {
        let from_qpc = self.done[start];
        let (mut last, mut bytes) = (0, 0);
        let mut deltas = Vec::new();
        for &at in &self.done[start + 1..end] {
            // Round absolute offsets. Rounding each interval would accumulate drift.
            let elapsed = u128::from(at - from_qpc) * u128::from(1_000_000_000 / UNIT_NS);
            let offset = (elapsed + u128::from(freq / 2)) / u128::from(freq);
            // The public decoder returns nanoseconds.
            if offset > u128::from(u64::MAX / UNIT_NS) {
                break;
            }
            let offset = offset as u64;
            let delta = offset - last;
            bytes += (64 - delta.leading_zeros() as usize).max(1).div_ceil(7);
            if bytes > MAX_BYTES {
                break;
            }
            deltas.push(delta);
            last = offset;
        }
        FrameTimes {
            pid: self.pid,
            from_qpc,
            first: start as u64 + 1,
            count: deltas.len() as u64 + 1,
            unit_ns: UNIT_NS,
            deltas: pack_deltas(&deltas),
        }
    }

    /// Earliest start that still includes the present at `last`. A delta
    /// between rounded offsets is at most the interval rounded up.
    fn lead_in(&self, freq: u64, last: usize, mut bytes: usize) -> usize {
        let scale = u128::from(1_000_000_000 / UNIT_NS);
        let mut i = last;
        while i > 0 {
            let us = |dt| (u128::from(dt) * scale).div_ceil(u128::from(freq));
            if us(self.done[last] - self.done[i - 1]) > u128::from(u64::MAX / UNIT_NS) {
                break;
            }
            let delta = us(self.done[i] - self.done[i - 1]) as u64;
            let width = (64 - delta.leading_zeros() as usize).max(1).div_ceil(7);
            let Some(left) = bytes.checked_sub(width) else { break };
            bytes = left;
            i -= 1;
        }
        i
    }

    fn windows(&self, freq: u64) -> Vec<FrameTimes> {
        let n = self.done.len();
        let mut result = Vec::new();
        let mut start = 0;
        for _ in 0..self.slots {
            let window = self.window(freq, start, n);
            if window.count == 1 {
                // Even a single interval overflowed the time representation.
                break;
            }
            start += window.count as usize - 1;
            result.push(window);
            if start == n - 1 {
                return result;
            }
        }
        // A long run can change speed. Measure each window where it will be
        // used. Reserve room for context before the slowest interval even if it
        // falls at the very start of the final window.
        let slow = self.done.windows(2).enumerate().max_by_key(|(_, w)| w[1] - w[0]).unwrap().0;
        let mut tail = self.lead_in(freq, n - 1, MAX_BYTES);
        let in_tail = tail <= slow.saturating_sub(16);
        let head = result.first().map_or(0, |w| w.count as usize - 1);
        let mut starts = Vec::new();
        if self.slots == 3 {
            starts.push(0);
        }
        if in_tail || (self.slots == 3 && slow < head) {
            if self.slots == 3 {
                let middle = head + tail.saturating_sub(head) / 2;
                starts.push(self.lead_in(freq, middle, MAX_BYTES / 2).max(head));
            } else if self.slots == 2 {
                starts.push(0);
            }
        } else {
            // With a single slot and distant anchors, keep the slow frame.
            starts.push(self.lead_in(freq, slow + 1, MAX_BYTES / 2));
            tail = tail.max(slow + 1);
        }
        if self.slots > 1 || in_tail {
            starts.push(tail);
        }
        starts.sort_unstable();
        starts.dedup();
        result.clear();
        for (i, &from) in starts.iter().enumerate() {
            let end = starts.get(i + 1).map_or(n, |next| next + 1);
            let window = self.window(freq, from, end);
            if window.count > 1 {
                result.push(window);
            }
        }
        result
    }
}

pub(crate) fn windows<'a>(freq: u64, processes: impl Iterator<Item = (u32, &'a [u64])>) -> Vec<FrameTimes> {
    let mut series: Vec<_> = processes
        .filter(|(_, done)| done.len() > 1)
        .map(|(pid, done)| Series { pid, done, slots: 0 })
        .collect();
    series.sort_by_key(|s| (std::cmp::Reverse(s.done.len()), s.pid));
    series.truncate(MAX_WINDOWS);
    for s in &mut series {
        s.slots = 1;
    }
    for _ in series.len()..MAX_WINDOWS {
        let Some(s) = series
            .iter_mut()
            .filter(|s| {
                let chunks = s.windows(freq);
                chunks.iter().map(|w| w.count - 1).sum::<u64>() < (s.done.len() - 1) as u64
            })
            .max_by_key(|s| s.done.len() / s.slots)
        else {
            break;
        };
        s.slots += 1;
    }
    series.iter().flat_map(|s| s.windows(freq)).collect()
}

#[cfg(test)]
#[path = "frame_times_tests.rs"]
mod tests;
