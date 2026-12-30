//! Formatting helpers and shared constants for Host L0 JSONL telemetry.

pub const LENS_EVENTS_FILE: &str = "lens-events.jsonl";
pub const LENS_EVENTS_PREVIOUS_FILE: &str = "lens-events.1.jsonl";
pub const MAX_EVENT_LINE_BYTES: usize = 4096;
pub const DEFAULT_MAX_FILE_BYTES: u64 = 16 << 20;
/// Logs at or above this size reserve the last 25% of their byte budget in `StopAtCap` mode.
pub const PRESENT_BUDGET_MIN_FILE_BYTES: u64 = 8 << 20;
pub const OWNER_ONLY_MODE: u32 = 0o600;
pub const PRESENT_KIND: &str = "gpu.present";
pub const LOG_REDUCED_KIND: &str = "log.reduced";
pub const LOG_FULL_KIND: &str = "log.full";

/// Escapes `input` for embedding inside a JSON double-quoted string literal.
pub fn escape_json(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(&mut out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// Formats one canonical V1 host JSONL record terminated by `\n`.
pub fn format_host_line(
    pid: u32,
    vm_escaped: &str,
    id: u64,
    ts_ns: u64,
    kind: &str,
    data_json: &str,
) -> String {
    format!(
        "{{\"id\":\"h{pid}-{id}\",\"ts_ns\":{ts_ns},\"guest_ts_ns\":null,\"source\":\"host\",\
         \"vm\":\"{vm_escaped}\",\"kind\":\"{kind}\",\"pid\":null,\"proc\":null,\"data\":{data_json}}}\n"
    )
}

pub fn full_line_data(max_bytes: u64) -> String {
    format!("{{\"max_bytes\":{max_bytes}}}")
}

pub fn reduced_line_data(max_bytes: u64) -> String {
    format!("{{\"left_out\":[\"{PRESENT_KIND}\"],\"max_bytes\":{max_bytes}}}")
}

/// Worst-case byte length of a closing `log.full` line (including trailing `\n`).
pub fn max_full_line_bytes(pid: u32, vm_escaped: &str, max_bytes: u64) -> u64 {
    let data = full_line_data(max_bytes);
    format_host_line(pid, vm_escaped, u64::MAX, u64::MAX, LOG_FULL_KIND, &data).len() as u64
}

/// Formats a nanosecond duration as an integer fixed-1-decimal millisecond value (e.g. `16.4`),
/// guaranteeing valid JSON with zero floating-point `NaN`/`Infinity` risk.
pub fn format_tenths_ms(ns: u64) -> String {
    let tenths = ns.saturating_add(50_000) / 100_000;
    format!("{}.{}", tenths / 10, tenths % 10)
}
