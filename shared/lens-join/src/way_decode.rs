// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Bounded decoders for untrusted guest `frame.way` and `frame.read` events.

use crate::guest_events::is_guest_kind;
use guesthouse_lens_l0::KosmLensRow;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

/// Hard caps protecting the host from untrusted guest `frame.way` / `frame.read` payloads.
pub const MAX_FRAME_WAY_EVENTS: usize = 64;
pub const MAX_FRAME_WAY_ROWS_PER_EVENT: usize = 2048;
pub const MAX_TOTAL_FRAME_WAY_ROWS: usize = 16_384;

/// One parsed row from a guest `frame.way` event linking a DXGI present to a Kosmodrom commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestWayRow {
    pub pid: u32,
    pub frame: u64,
    pub present_start_qpc: u64,
    pub present_end_qpc: u64,
    pub ctx: u16,
    pub queue: u16,
    pub open_serial: u32,
    pub commit_no: u64,
}

/// Commit identity `(ctx, queue, open_serial, commit_no)` matching `frame.way`, `frame.read`,
/// `COMMIT`, `WAIT`, and `SHOW` rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProducerId {
    pub ctx: u16,
    pub queue: u16,
    pub open_serial: u32,
    pub commit_no: u64,
}

impl ProducerId {
    pub(crate) fn from_row(row: &KosmLensRow) -> Self {
        Self { ctx: row.ctx, queue: row.queue, open_serial: row.open_serial, commit_no: row.commit_no }
    }

    pub(crate) fn from_way(w: &GuestWayRow) -> Self {
        Self { ctx: w.ctx, queue: w.queue, open_serial: w.open_serial, commit_no: w.commit_no }
    }

    pub(crate) fn from_wait_target(row: &KosmLensRow) -> Self {
        let ctx = ((row.a >> 48) & 0xffff) as u16;
        let queue = ((row.a >> 32) & 0xffff) as u16;
        let open_serial = (row.a & 0xffff_ffff) as u32;
        Self { ctx, queue, open_serial, commit_no: row.b }
    }
}

/// One parsed row from a guest `frame.read` event linking a producer commit to a compositor
/// (DWM) reader commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestReadRow {
    pub producer: ProducerId,
    pub reader: ProducerId,
}

/// Parses guest `frame.way` events into per-PID rows. Accepts compact 8-element tuples, object
/// rows, and structure-of-arrays encodings.
pub fn decode_guest_frame_way(events: &[Value]) -> (BTreeMap<u32, Vec<GuestWayRow>>, bool) {
    let mut by_pid: BTreeMap<u32, Vec<GuestWayRow>> = BTreeMap::new();
    let mut seen_keys: HashSet<(u32, u64)> = HashSet::new();
    let mut total = 0usize;
    let mut saw_any_guest_event = false;

    for event in events.iter().filter(|e| is_guest_kind(e, "frame.way")).take(MAX_FRAME_WAY_EVENTS) {
        saw_any_guest_event = true;
        if total >= MAX_TOTAL_FRAME_WAY_ROWS {
            break;
        }
        let data = &event["data"];
        if let Some(rows) = data["rows"].as_array() {
            for item in rows.iter().take(MAX_FRAME_WAY_ROWS_PER_EVENT) {
                if total >= MAX_TOTAL_FRAME_WAY_ROWS {
                    break;
                }
                let parsed = parse_way_tuple(item).or_else(|| parse_way_object(item));
                if let Some(row) = parsed
                    && seen_keys.insert((row.pid, row.frame))
                {
                    by_pid.entry(row.pid).or_default().push(row);
                    total += 1;
                }
            }
        } else if let Some(frames) = data["frame"].as_array() {
            let (Some(ps), Some(pe), Some(ctx), Some(q), Some(os), Some(cno)) = (
                data["present_start_qpc"].as_array(),
                data["present_end_qpc"].as_array(),
                data["ctx"].as_array(),
                data["queue"].as_array(),
                data["open_serial"].as_array(),
                data["commit_no"].as_array(),
            ) else {
                continue;
            };
            let len = frames
                .len()
                .min(ps.len())
                .min(pe.len())
                .min(ctx.len())
                .min(q.len())
                .min(os.len())
                .min(cno.len())
                .min(MAX_FRAME_WAY_ROWS_PER_EVENT);
            let scalar_pid = data["pid"].as_u64().or_else(|| event["pid"].as_u64());
            let pid_arr = data["pid"].as_array();
            for i in 0..len {
                if total >= MAX_TOTAL_FRAME_WAY_ROWS {
                    break;
                }
                let pid_u64 = pid_arr.and_then(|a| a.get(i)?.as_u64()).or(scalar_pid);
                if let Some(row) = validate_way_row(
                    pid_u64,
                    frames[i].as_u64(),
                    ps[i].as_u64(),
                    pe[i].as_u64(),
                    ctx[i].as_u64(),
                    q[i].as_u64(),
                    os[i].as_u64(),
                    cno[i].as_u64(),
                ) && seen_keys.insert((row.pid, row.frame))
                {
                    by_pid.entry(row.pid).or_default().push(row);
                    total += 1;
                }
            }
        }
    }

    for rows in by_pid.values_mut() {
        rows.sort_by_key(|r| (r.frame, r.present_start_qpc));
    }
    (by_pid, saw_any_guest_event)
}

/// Parses guest `frame.read` events:
/// `{"rows": [[producer_ctx, producer_open_serial, producer_queue, producer_commit_no,
///             reader_ctx, reader_open_serial, reader_queue, reader_commit_no], ...]}`.
pub fn decode_guest_frame_read(events: &[Value]) -> (Vec<GuestReadRow>, bool) {
    let mut out = Vec::new();
    let mut saw_any = false;

    for event in events.iter().filter(|e| is_guest_kind(e, "frame.read")).take(MAX_FRAME_WAY_EVENTS) {
        saw_any = true;
        if out.len() >= MAX_TOTAL_FRAME_WAY_ROWS {
            break;
        }
        let Some(rows) = event["data"]["rows"].as_array() else {
            continue;
        };
        for item in rows.iter().take(MAX_FRAME_WAY_ROWS_PER_EVENT) {
            if out.len() >= MAX_TOTAL_FRAME_WAY_ROWS {
                break;
            }
            if let Some(row) = parse_read_tuple(item).or_else(|| parse_read_object(item)) {
                out.push(row);
            }
        }
    }
    (out, saw_any)
}

fn parse_read_tuple(item: &Value) -> Option<GuestReadRow> {
    let arr = item.as_array()?;
    if arr.len() < 8 {
        return None;
    }
    validate_read_row(
        arr[0].as_u64(),
        arr[1].as_u64(),
        arr[2].as_u64(),
        arr[3].as_u64(),
        arr[4].as_u64(),
        arr[5].as_u64(),
        arr[6].as_u64(),
        arr[7].as_u64(),
    )
}

fn parse_read_object(item: &Value) -> Option<GuestReadRow> {
    let obj = item.as_object()?;
    validate_read_row(
        obj.get("producer_ctx").and_then(Value::as_u64),
        obj.get("producer_open_serial").and_then(Value::as_u64),
        obj.get("producer_queue").and_then(Value::as_u64),
        obj.get("producer_commit_no").and_then(Value::as_u64),
        obj.get("reader_ctx").and_then(Value::as_u64),
        obj.get("reader_open_serial").and_then(Value::as_u64),
        obj.get("reader_queue").and_then(Value::as_u64),
        obj.get("reader_commit_no").and_then(Value::as_u64),
    )
}

#[allow(clippy::too_many_arguments)]
fn validate_read_row(
    p_ctx: Option<u64>,
    p_open_serial: Option<u64>,
    p_queue: Option<u64>,
    p_commit_no: Option<u64>,
    r_ctx: Option<u64>,
    r_open_serial: Option<u64>,
    r_queue: Option<u64>,
    r_commit_no: Option<u64>,
) -> Option<GuestReadRow> {
    let producer = ProducerId {
        ctx: u16::try_from(p_ctx?).ok()?,
        open_serial: u32::try_from(p_open_serial?).ok()?,
        queue: u16::try_from(p_queue?).ok()?,
        commit_no: p_commit_no.filter(|&c| c > 0)?,
    };
    let reader = ProducerId {
        ctx: u16::try_from(r_ctx?).ok()?,
        open_serial: u32::try_from(r_open_serial?).ok()?,
        queue: u16::try_from(r_queue?).ok()?,
        commit_no: r_commit_no.filter(|&c| c > 0)?,
    };
    Some(GuestReadRow { producer, reader })
}

fn parse_way_tuple(item: &Value) -> Option<GuestWayRow> {
    let arr = item.as_array()?;
    if arr.len() < 8 {
        return None;
    }
    validate_way_row(
        arr[0].as_u64(),
        arr[1].as_u64(),
        arr[2].as_u64(),
        arr[3].as_u64(),
        arr[4].as_u64(),
        arr[5].as_u64(),
        arr[6].as_u64(),
        arr[7].as_u64(),
    )
}

fn parse_way_object(item: &Value) -> Option<GuestWayRow> {
    let obj = item.as_object()?;
    validate_way_row(
        obj.get("pid").and_then(Value::as_u64),
        obj.get("frame").and_then(Value::as_u64),
        obj.get("present_start_qpc").and_then(Value::as_u64),
        obj.get("present_end_qpc").and_then(Value::as_u64),
        obj.get("ctx").and_then(Value::as_u64),
        obj.get("queue").and_then(Value::as_u64),
        obj.get("open_serial").and_then(Value::as_u64),
        obj.get("commit_no").and_then(Value::as_u64),
    )
}

#[allow(clippy::too_many_arguments)]
fn validate_way_row(
    pid: Option<u64>,
    frame: Option<u64>,
    present_start_qpc: Option<u64>,
    present_end_qpc: Option<u64>,
    ctx: Option<u64>,
    queue: Option<u64>,
    open_serial: Option<u64>,
    commit_no: Option<u64>,
) -> Option<GuestWayRow> {
    let pid = u32::try_from(pid?).ok().filter(|&p| p > 0)?;
    let frame = frame?;
    let present_start_qpc = present_start_qpc?;
    let present_end_qpc = present_end_qpc?;
    if present_end_qpc > 0 && present_end_qpc < present_start_qpc {
        return None;
    }
    let ctx = u16::try_from(ctx?).ok()?;
    let queue = u16::try_from(queue?).ok()?;
    let open_serial = u32::try_from(open_serial?).ok()?;
    let commit_no = commit_no?;
    Some(GuestWayRow { pid, frame, present_start_qpc, present_end_qpc, ctx, queue, open_serial, commit_no })
}
