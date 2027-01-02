//! Event envelope builder and bounded payload packer for `RESULT.lens_events`.
//!
//! Enforces:
//! - Scrubbing on every event (preserving numeric `[u64; 3]` `gpu.present` `data.token`)
//! - Per-event serialized size `<= 4096` UTF-8 bytes
//! - Total JSON array serialized size `<= 49_152` UTF-8 bytes (preserving `MAX_PAYLOAD = 65_536`)
//! - Priority pruning: `crash/hang/gpu > frame.profile/vram.alloc/spikes > proc`

use crate::scrub::scrub_event;
use serde_json::{Value, json};

pub const MAX_EVENT_LINE_BYTES: usize = 4096;
pub const MAX_LENS_EVENTS_BYTES: usize = 49_152;
/// How much of an inner list, such as a thread's frames, is kept before whole entries go.
const MIN_INNER_LEN: usize = 4;

/// Priority tier for pruning when `lens_events` exceeds [`MAX_LENS_EVENTS_BYTES`].
/// Higher tier is preserved first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EventPriority {
    Low = 1,
    Medium = 2,
    High = 3,
}

pub fn event_priority(event: &Value) -> EventPriority {
    let kind = event.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        // A game can have hundreds of them, and each only leaves something out of the picture.
        "gpu.fault" if event["data"]["reason"] == "kosm_pipeline_refused" => EventPriority::Medium,
        "crash.dump" | "hang.stacks" | "render.fault" | "gpu.fault" | "gpu.queue_stall" | "lens.status" => {
            EventPriority::High
        }
        "gpu.vram" => {
            let cap_exceeded = event.get("data").and_then(|d| d.get("cap_exceeded")).and_then(Value::as_bool);
            if cap_exceeded == Some(true) { EventPriority::High } else { EventPriority::Medium }
        }
        "clock.counter" | "frame.profile" | "frame.times" | "vram.alloc" | "vram.kosm_regions"
        | "gpu.present" | "gpu.pipelines" => EventPriority::Medium,
        _ => EventPriority::Low,
    }
}

/// Constructs a scrubbed V1 JSONL event object with the canonical 9-key envelope.
#[allow(clippy::too_many_arguments)]
pub fn make_v1_event(
    id: impl Into<String>,
    ts_ns: u64,
    guest_ts_ns: Option<u64>,
    source: &str,
    vm: impl Into<String>,
    kind: &str,
    pid: Option<u32>,
    proc_name: Option<&str>,
    data: Value,
) -> Value {
    let mut event = json!({
        "id": id.into(),
        "ts_ns": ts_ns,
        "guest_ts_ns": guest_ts_ns,
        "source": source,
        "vm": vm.into(),
        "kind": kind,
        "pid": pid,
        "proc": proc_name,
        "data": data,
    });
    scrub_event(&mut event);
    event
}

/// Scrubs, caps per-event size (`<= 4096` B), and priority-prunes events to `<= 49_152` B total.
/// Returns `(kept_events, dropped_count)` preserving relative order of kept events.
pub fn pack_events(events: Vec<Value>) -> (Vec<Value>, Option<u32>) {
    pack_events_with_limits(events, MAX_EVENT_LINE_BYTES, MAX_LENS_EVENTS_BYTES)
}

pub fn pack_events_with_limits(
    events: Vec<Value>,
    max_item_bytes: usize,
    max_total_bytes: usize,
) -> (Vec<Value>, Option<u32>) {
    struct Entry {
        idx: usize,
        priority: EventPriority,
        size: usize,
        value: Value,
    }

    let mut dropped: u32 = 0;
    let mut items = Vec::with_capacity(events.len());
    for (idx, mut event) in events.into_iter().enumerate() {
        scrub_event(&mut event);
        let size = match shrink_item_to_limit(&mut event, max_item_bytes) {
            Some(len) => len,
            None => {
                dropped = dropped.saturating_add(1);
                continue;
            }
        };
        let priority = event_priority(&event);
        items.push(Entry { idx, priority, size, value: event });
    }

    let total_json_len = |list: &[Entry]| -> usize {
        if list.is_empty() {
            2
        } else {
            2 + list.iter().map(|e| e.size).sum::<usize>() + list.len().saturating_sub(1)
        }
    };

    if total_json_len(&items) <= max_total_bytes {
        let kept = items.into_iter().map(|e| e.value).collect();
        return (kept, (dropped > 0).then_some(dropped));
    }

    // Select entries greedily by highest priority first (breaking ties by keeping earlier
    // diagnostic events first), then re-sort kept items back to original chronological order.
    let mut by_priority: Vec<Entry> = items;
    by_priority.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.idx.cmp(&b.idx)));

    let mut kept = Vec::new();
    let mut current_bytes = 2usize; // "[]"
    for entry in by_priority {
        let added = entry.size + usize::from(!kept.is_empty());
        if current_bytes + added <= max_total_bytes {
            current_bytes += added;
            kept.push(entry);
        } else {
            dropped = dropped.saturating_add(1);
        }
    }
    kept.sort_by_key(|e| e.idx);
    let out: Vec<Value> = kept.into_iter().map(|e| e.value).collect();
    debug_assert!(
        serde_json::to_vec(&out).is_ok_and(|b| b.len() <= max_total_bytes),
        "packed events exceeded max_total_bytes"
    );
    (out, (dropped > 0).then_some(dropped))
}

/// Halves the lists that the entries of `data`'s arrays have, but leaves [`MIN_INNER_LEN`] of each. Whether any
/// was longer than that.
fn shorten_inner_lists(event: &mut Value) -> bool {
    let Some(Value::Object(data)) = event.get_mut("data") else { return false };
    let entries = data.values_mut().filter_map(Value::as_array_mut).flatten();
    let inner = entries.filter_map(Value::as_object_mut).flat_map(|entry| entry.values_mut());
    let mut changed = false;
    for list in inner.filter_map(Value::as_array_mut).filter(|list| list.len() > MIN_INNER_LEN) {
        list.truncate((list.len() / 2).max(MIN_INNER_LEN));
        changed = true;
    }
    changed
}

fn shrink_item_to_limit(event: &mut Value, max_item_bytes: usize) -> Option<usize> {
    let len = serde_json::to_vec(event).ok()?.len();
    if len <= max_item_bytes {
        return Some(len);
    }
    let is_gpu_present = event.get("kind").and_then(Value::as_str) == Some("gpu.present");
    // Trim oversized arrays inside `data` (for example deep thread stacks or hotspot lists),
    // never halving numeric `[u64; 3]` `data.token` arrays on `gpu.present` events.
    // Lists inside the entries of such an array (the frames of each thread) go first, down to a few.
    loop {
        let mut changed = shorten_inner_lists(event);
        if let Some(Value::Object(data)) = event.get_mut("data").filter(|_| !changed) {
            for (key, value) in data.iter_mut() {
                if is_gpu_present
                    && key == "token"
                    && matches!(value, Value::Array(arr) if arr.len() == 3 && arr.iter().all(Value::is_u64))
                {
                    continue;
                }
                if let Value::Array(arr) = value
                    && arr.len() > 1
                {
                    let new_len = (arr.len() / 2).max(1);
                    arr.truncate(new_len);
                    changed = true;
                }
            }
        }
        let now = serde_json::to_vec(event).ok()?.len();
        if now <= max_item_bytes {
            return Some(now);
        }
        if !changed {
            break;
        }
    }
    // Also truncate long string fields inside `data`.
    if let Some(Value::Object(data)) = event.get_mut("data") {
        for value in data.values_mut() {
            if let Value::String(text) = value
                && text.len() > 128
            {
                let cut = text.floor_char_boundary(128);
                text.truncate(cut);
            }
        }
    }
    let now = serde_json::to_vec(event).ok()?.len();
    (now <= max_item_bytes).then_some(now)
}

#[cfg(test)]
#[path = "budget_tests.rs"]
mod tests;
