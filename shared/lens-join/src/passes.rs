// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Deep-only `gpu.passes` aggregation: groups `PASS` rows by shader library hash, kind
//! (`render`/`compute`), and size (`width x height`). A render `PASS` row stands for one physical
//! render pass (low 32 bits of `b` = draws); a compute `PASS` row stands for a group of dispatches
//! between two guest barriers (low 32 bits of `b` = dispatches, `a` = hash of the biggest
//! dispatch's shader, `PASS_MIXED` if the group ran several shaders). Unknown `op` bits are
//! reported as unknown detail and never treated as an error.

use crate::intervals::{round_hundredths_ms, round_tenths_ms, share_tenths_pct};
use crate::make_host_event;
use crate::way::DeepContext;
use guesthouse_lens_l0::{
    KOSM_HOST_LENS_COMPUTE, KOSM_HOST_LENS_PASS_MIXED, KOSM_HOST_LENS_PASS_OVERLAP, KOSM_HOST_LENS_RENDER,
    KosmLensRow,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};

/// Maximum pass groups listed in one `gpu.passes` event (keeps row <= 4 KiB).
const MAX_GPU_PASS_GROUPS: usize = 16;
const KNOWN_PASS_OP_BITS: u32 = KOSM_HOST_LENS_PASS_OVERLAP | KOSM_HOST_LENS_PASS_MIXED;

#[derive(Default)]
struct PassGroupAcc {
    /// Number of PASS rows (render passes, or compute dispatch groups between barriers).
    count: u64,
    /// Low 32 bits of `b` summed: draws for render passes, dispatches for compute groups.
    ops: u64,
    total_ns: u64,
    overlapping: u64,
    mixed: u64,
    unknown_op_bits: u32,
}

pub(crate) fn build_gpu_passes_events(
    ctx: &DeepContext<'_>,
    passes_by_pid: &BTreeMap<u32, Vec<KosmLensRow>>,
    unmeasured_by_pid: &BTreeMap<u32, u64>,
    next_id: &mut impl FnMut(&str) -> String,
) -> Vec<Value> {
    let pass_pids: Vec<Option<u32>> = if !ctx.command_pids.is_empty() {
        let mut list: Vec<u32> = ctx.command_pids.iter().copied().collect();
        list.sort_unstable();
        list.into_iter().map(Some).collect()
    } else if let Some(pid) = ctx.fallback_pid.filter(|p| passes_by_pid.contains_key(p)) {
        vec![Some(pid)]
    } else if !passes_by_pid.is_empty() {
        vec![None]
    } else {
        Vec::new()
    };

    let mut events = Vec::new();
    for pid_opt in pass_pids {
        let (rows_for_pid, unmeasured, frames_count, union_gpu_ns): (Vec<KosmLensRow>, u64, u64, u64) =
            match pid_opt {
                Some(pid) => (
                    passes_by_pid.get(&pid).cloned().unwrap_or_default(),
                    unmeasured_by_pid.get(&pid).copied().unwrap_or(0),
                    ctx.frames_by_pid.get(&pid).map_or(0, |v| v.len() as u64),
                    ctx.gpu_total_by_pid.get(&pid).copied().unwrap_or(0),
                ),
                None => (
                    passes_by_pid.values().flatten().copied().collect(),
                    unmeasured_by_pid.values().copied().sum(),
                    0,
                    ctx.gpu_total_by_pid.values().copied().sum(),
                ),
            };
        if rows_for_pid.is_empty() && unmeasured == 0 {
            continue;
        }
        events.push(build_one_event(
            next_id("gp"),
            ctx,
            pid_opt,
            &rows_for_pid,
            unmeasured,
            frames_count,
            union_gpu_ns,
        ));
    }
    events
}

fn build_one_event(
    id: String,
    ctx: &DeepContext<'_>,
    pid: Option<u32>,
    rows: &[KosmLensRow],
    unmeasured: u64,
    frames_count: u64,
    union_gpu_ns: u64,
) -> Value {
    let mut groups: HashMap<(u64, u32, u16, u16), PassGroupAcc> = HashMap::new();
    let mut sum_pass_ns = 0u64;
    let mut last_ts = 0u64;
    let mut render_passes = 0u64;
    let mut compute_groups = 0u64;
    let mut compute_dispatches = 0u64;
    let mut mixed_groups = 0u64;
    let mut any_unknown_op_bits = 0u32;

    for row in rows {
        let dur_ns = row.t[2].saturating_sub(row.t[0]);
        if dur_ns == 0 {
            continue;
        }
        last_ts = last_ts.max(row.t[2]);
        sum_pass_ns = sum_pass_ns.saturating_add(dur_ns);
        let kind = row.what & 0xff;
        let width = ((row.b >> 48) & 0xffff) as u16;
        let height = ((row.b >> 32) & 0xffff) as u16;
        let low32 = row.b & 0xffff_ffff;
        let op_count = match kind {
            KOSM_HOST_LENS_COMPUTE => {
                let dispatches = low32.max(1);
                compute_groups = compute_groups.saturating_add(1);
                compute_dispatches = compute_dispatches.saturating_add(dispatches);
                dispatches
            }
            KOSM_HOST_LENS_RENDER => {
                render_passes = render_passes.saturating_add(1);
                low32
            }
            _ => low32,
        };

        let entry = groups.entry((row.a, kind, width, height)).or_default();
        entry.count = entry.count.saturating_add(1);
        entry.ops = entry.ops.saturating_add(op_count);
        entry.total_ns = entry.total_ns.saturating_add(dur_ns);
        if (row.op & KOSM_HOST_LENS_PASS_OVERLAP) != 0 {
            entry.overlapping = entry.overlapping.saturating_add(1);
        }
        if (row.op & KOSM_HOST_LENS_PASS_MIXED) != 0 {
            entry.mixed = entry.mixed.saturating_add(1);
            mixed_groups = mixed_groups.saturating_add(1);
        }
        let unknown = row.op & !KNOWN_PASS_OP_BITS;
        if unknown != 0 {
            entry.unknown_op_bits |= unknown;
            any_unknown_op_bits |= unknown;
        }
    }

    let mut ranked: Vec<((u64, u32, u16, u16), PassGroupAcc)> = groups.into_iter().collect();
    ranked.sort_by(|a, b| b.1.total_ns.cmp(&a.1.total_ns).then_with(|| a.0.cmp(&b.0)));

    let denom_ns = if union_gpu_ns > 0 { union_gpu_ns } else { sum_pass_ns };
    let group_values: Vec<Value> = ranked
        .into_iter()
        .take(MAX_GPU_PASS_GROUPS)
        .map(|((hash, kind, width, height), acc)| {
            let mut obj = Map::new();
            obj.insert("hash".into(), json!(format!("{hash:016x}")));
            obj.insert("kind".into(), json!(pass_kind_name(kind)));
            if width > 0 || height > 0 {
                obj.insert("size".into(), json!(format!("{width}x{height}")));
            } else {
                obj.insert("size".into(), Value::Null);
            }
            obj.insert("count".into(), json!(acc.count));
            if kind == KOSM_HOST_LENS_COMPUTE {
                obj.insert("groups".into(), json!(acc.count));
                obj.insert("dispatches".into(), json!(acc.ops));
            } else if kind == KOSM_HOST_LENS_RENDER && acc.ops > 0 {
                obj.insert("draws".into(), json!(acc.ops));
            }
            obj.insert("total_ms".into(), json!(round_tenths_ms(acc.total_ns)));
            if let Some(per_frame) = acc.total_ns.checked_div(frames_count) {
                obj.insert("per_frame_ms".into(), json!(round_hundredths_ms(per_frame)));
            }
            obj.insert("share_pct".into(), json!(share_tenths_pct(acc.total_ns, denom_ns)));
            if acc.overlapping > 0 {
                obj.insert("overlapping".into(), json!(acc.overlapping));
            }
            if acc.mixed > 0 {
                obj.insert("mixed".into(), json!(acc.mixed));
            }
            if acc.unknown_op_bits != 0 {
                obj.insert("unknown_detail".into(), json!(format!("{:#x}", acc.unknown_op_bits)));
            }
            Value::Object(obj)
        })
        .collect();

    let mut data = Map::new();
    data.insert("pid".into(), pid.map_or(Value::Null, |p| json!(p)));
    data.insert("passes_measured".into(), json!(rows.len() as u64));
    data.insert("render_passes".into(), json!(render_passes));
    data.insert("compute_groups".into(), json!(compute_groups));
    data.insert("compute_dispatches".into(), json!(compute_dispatches));
    if mixed_groups > 0 {
        data.insert("mixed_groups".into(), json!(mixed_groups));
    }
    if any_unknown_op_bits != 0 {
        data.insert("unknown_detail".into(), json!(format!("{:#x}", any_unknown_op_bits)));
    }
    data.insert("unmeasured".into(), json!(unmeasured));
    if frames_count > 0 {
        data.insert("frames".into(), json!(frames_count));
    }
    data.insert("gpu_union_ms".into(), json!(round_tenths_ms(union_gpu_ns)));
    data.insert("groups".into(), Value::Array(group_values));
    data.insert(
        "note".into(),
        json!(
            "Times are per render pass and per group of compute dispatches between barriers; there is no time per draw inside a render pass and none for a single dispatch among parallel ones. Passes may overlap across queues, so shares can add up to over 100 %."
        ),
    );

    let ts_wall = ctx.clock.mach_to_wall_ns(last_ts).filter(|&t| t > 0).unwrap_or(ctx.fallback_wall_ns);
    make_host_event(
        id,
        ts_wall,
        ctx.clock.host_wall_to_guest_ns(ts_wall),
        ctx.vm_name,
        "gpu.passes",
        pid,
        Value::Object(data),
    )
}

fn pass_kind_name(kind: u32) -> &'static str {
    match kind {
        KOSM_HOST_LENS_RENDER => "render",
        KOSM_HOST_LENS_COMPUTE => "compute",
        _ => "other",
    }
}
