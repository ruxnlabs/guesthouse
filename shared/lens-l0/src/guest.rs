//! What a guest's capture sends back, made fit to stand beside the host's own rows and in a terminal.

use serde_json::Value;
use std::fmt::Write as _;

/// Marks events that came from a guest as its own: from the machine `vm`, with `source` as `guest`, and with no
/// `id` that a row of the host's log could have. `primary_id`, the digest's name for one of them, changes with it.
/// An empty `vm` leaves the guest's word for its name.
pub fn mark_guest_events(events: &mut [Value], primary_id: Option<&mut String>, vm: &str) {
    for event in events.iter_mut().filter_map(Value::as_object_mut) {
        event.insert("source".to_owned(), "guest".into());
        if !vm.is_empty() {
            event.insert("vm".to_owned(), vm.into());
        }
        if let Some(Value::String(id)) = event.get_mut("id") {
            keep_off_host_ids(id);
        }
    }
    if let Some(id) = primary_id {
        keep_off_host_ids(id);
    }
}

/// Reserves every host-style ID prefix (`h-...` or `h<digits>-...`), covering log rows
/// (`h<pid>-<seq>`), join events (`h<pid>-gf-1`, `h<pid>-rf-1`, `h<pid>-fw-1`, `h<pid>-gp-1`,
/// `h<pid>-st-1`), and host status rows (`h-ring-ver`, `h-ask-err`).
fn keep_off_host_ids(id: &mut String) {
    let of_host = id.strip_prefix('h').is_some_and(|rest| {
        rest.starts_with('-')
            || rest
                .split_once('-')
                .is_some_and(|(digits, _)| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
    });
    if of_host {
        id.insert_str(0, "g-");
    }
}

/// A digest in one line for a person, or `None` if it has no signal. All of it is the guest's word, so it has to
/// go through `shown_short` of `guesthouse-basics` before it is printed.
pub fn digest_line(digest: &Value) -> Option<String> {
    let mut line = digest["signal"].as_str()?.to_owned();
    for (field, before) in [("exception", " "), ("own_frame", " in ")] {
        if let Some(text) = digest[field].as_str() {
            line.push_str(before);
            line.push_str(text);
        }
    }
    let frames = &digest["frames"];
    if let Some(count) = frames["count"].as_u64() {
        let _ = write!(line, ", {count} frames");
        for (field, name) in [("p50_ms", "p50"), ("p95_ms", "p95"), ("max_ms", "slowest")] {
            if let Some(ms) = frames[field].as_f64() {
                let _ = write!(line, ", {name} {ms:.1} ms");
            }
        }
        if let Some(slow @ 1..) = frames["spikes"].as_u64() {
            let _ = write!(line, ", {slow} slow");
        }
    }
    let gpu = &digest["gpu"];
    if gpu.is_object() {
        let bound_label = match gpu["bound"].as_str() {
            Some("gpu") => Some("GPU-bound"),
            Some("cpu") => Some("CPU-bound"),
            Some("wait") => Some("wait-bound"),
            _ => None,
        };
        if let Some(gpu_ms) = gpu["frame_ms"].as_f64().filter(|v| v.is_finite() && *v >= 0.0) {
            if let Some(frame_p50) = frames["p50_ms"].as_f64().filter(|v| v.is_finite() && *v > 0.0) {
                let _ = write!(line, ", GPU {gpu_ms:.1} ms of {frame_p50:.1} ms a frame");
            } else {
                let _ = write!(line, ", GPU {gpu_ms:.1} ms a frame");
            }
            if let Some(label) = bound_label {
                let _ = write!(line, ", {label}");
            }
        } else if let Some(busy) = gpu["busy_pct"].as_u64() {
            let _ = write!(line, ", GPU {busy}% busy");
            if let Some(label) = bound_label {
                let _ = write!(line, ", {label}");
            }
        }
    }
    if let Some(faults @ 1..) = digest["faults"].as_u64() {
        let noun = if faults == 1 { "graphics fault" } else { "graphics faults" };
        let _ = write!(line, ", {faults} {noun}");
    }
    let vram = &digest["vram"];
    if let Some(peak) = vram["peak_mb"].as_u64() {
        // What the Mac measured is of all the machine does, not only of the command.
        let whose =
            if vram["source"] == "host_metal" { "the machine's video memory" } else { "video memory" };
        let _ = write!(line, ", {whose} up to {peak} MB");
        if let Some(cap) = vram["cap_mb"].as_u64() {
            let _ = write!(line, " of {cap} MB");
        }
    }
    Some(line)
}
