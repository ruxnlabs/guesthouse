// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Non-numeric fact comparisons (signals, exit codes, hard faults, refused pipelines, lost frames,
//! bound, GPU-bound frame share, unclear render faults, and hotspots whose time per slow frame
//! grew most).

use crate::run::RunRecord;
use crate::stats::median;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Non-numeric facts summarized for one side.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideFacts {
    pub signals: BTreeMap<String, usize>,
    pub exit_codes: BTreeMap<String, usize>,
    pub faults_total: u64,
    pub fault_kinds: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub unclear_faults_total: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unclear_fault_kinds: BTreeMap<String, u64>,
    pub refused_pipelines_total: Option<u64>,
    pub bounds: BTreeMap<String, usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_bound_frames_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_frames_total: Option<u64>,
    pub runs_with_frames: usize,
}

/// One hard operational failure that regressed in AFTER and triggers exit code 1 (`worse_by: "facts"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactRegression {
    pub kind: String,
    pub before_affected: usize,
    pub before_runs: usize,
    pub after_affected: usize,
    pub after_runs: usize,
    pub less_than_half_after: bool,
    pub summary: String,
}

/// A function whose time per slow frame (or whole-run time without frames) grew most in AFTER.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HotspotGrowth {
    pub frame: String,
    pub before_ms: f64,
    pub after_ms: f64,
    pub growth_ms: f64,
    pub after_on_ms: f64,
    pub after_off_ms: f64,
    pub per_slow_frame: bool,
    pub is_new: bool,
}

/// Non-numeric fact differences between BEFORE and AFTER.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FactChanges {
    pub before: SideFacts,
    pub after: SideFacts,
    pub signal_changed: bool,
    pub signal_worse: bool,
    pub exit_changed: bool,
    pub exit_worse: bool,
    pub faults_changed: bool,
    pub faults_worse: bool,
    #[serde(default)]
    pub unclear_faults_changed: bool,
    pub refused_pipelines_changed: bool,
    pub refused_pipelines_worse: bool,
    pub frames_lost: bool,
    pub bound_changed: bool,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub regressions: Vec<FactRegression>,
    pub new_hotspots: Vec<HotspotGrowth>,
    pub notes: Vec<String>,
}

impl FactChanges {
    pub fn any_worse(&self) -> bool {
        !self.regressions.is_empty()
    }

    pub fn any_changed(&self) -> bool {
        self.signal_changed
            || self.exit_changed
            || self.faults_changed
            || self.unclear_faults_changed
            || self.refused_pipelines_changed
            || self.frames_lost
            || self.bound_changed
            || !self.regressions.is_empty()
            || !self.new_hotspots.is_empty()
            || !self.notes.is_empty()
    }
}

fn exit_label(r: &RunRecord) -> String {
    match (&r.exec_error, r.exit_code) {
        (Some(err), _) => format!("error:{err}"),
        (None, Some(code)) => format!("exit {code}"),
        (None, None) => "none".to_owned(),
    }
}

fn is_bad_exit(r: &RunRecord) -> bool {
    r.exec_error.is_some() || r.exit_code.is_some_and(|c| c != 0)
}

fn summarize_side_facts(runs: &[RunRecord]) -> SideFacts {
    let mut facts = SideFacts::default();
    let mut saw_refused = false;
    let mut refused_sum = 0u64;
    let mut saw_gbf = false;
    let mut gbf_sum = 0u64;
    let mut gft_sum = 0u64;

    for r in runs {
        if let Some(sig) = &r.signal {
            let e = facts.signals.entry(sig.clone()).or_insert(0);
            *e = e.saturating_add(1);
        }
        let lbl = exit_label(r);
        let e = facts.exit_codes.entry(lbl).or_insert(0);
        *e = e.saturating_add(1);

        facts.faults_total = facts.faults_total.saturating_add(r.faults_total);
        for (kind, &cnt) in &r.fault_kinds {
            let entry = facts.fault_kinds.entry(kind.clone()).or_insert(0);
            *entry = entry.saturating_add(cnt);
        }
        facts.unclear_faults_total = facts.unclear_faults_total.saturating_add(r.unclear_faults_total);
        for (kind, &cnt) in &r.unclear_fault_kinds {
            let entry = facts.unclear_fault_kinds.entry(kind.clone()).or_insert(0);
            *entry = entry.saturating_add(cnt);
        }
        if let Some(refused) = r.refused_pipelines {
            saw_refused = true;
            refused_sum = refused_sum.saturating_add(refused);
        }
        if let Some(bound) = &r.bound {
            let e = facts.bounds.entry(bound.clone()).or_insert(0);
            *e = e.saturating_add(1);
        }
        if let (Some(gbf), Some(gft)) = (r.gpu_bound_frames, r.gpu_frames_total) {
            saw_gbf = true;
            gbf_sum = gbf_sum.saturating_add(gbf);
            gft_sum = gft_sum.saturating_add(gft);
        }
        if r.has_rendering_frames() {
            facts.runs_with_frames = facts.runs_with_frames.saturating_add(1);
        }
    }
    if saw_refused {
        facts.refused_pipelines_total = Some(refused_sum);
    }
    if saw_gbf {
        facts.gpu_bound_frames_total = Some(gbf_sum);
        facts.gpu_frames_total = Some(gft_sum);
    }
    facts
}

fn rate(affected: usize, total: usize) -> f64 {
    if total == 0 { 0.0 } else { affected as f64 / total as f64 }
}

pub(crate) fn compare_facts(before: &[RunRecord], after: &[RunRecord]) -> FactChanges {
    let b = summarize_side_facts(before);
    let a = summarize_side_facts(after);
    let mut notes = Vec::new();
    let mut regressions = Vec::new();
    let b_len = before.len();
    let a_len = after.len();

    // 1. Hard failure signals that a good run never has (checked in diagnostic severity order).
    const HARD_SIGNALS: [&str; 5] = ["crash", "hang", "gpu_stall", "render_fault", "program_failed"];
    let mut signal_worse = false;
    let mut program_failed_after_runs = 0usize;
    for &sig in &HARD_SIGNALS {
        let b_cnt = before.iter().filter(|r| r.signal.as_deref() == Some(sig)).count();
        let a_cnt = after.iter().filter(|r| r.signal.as_deref() == Some(sig)).count();
        let worse = (b_cnt == 0 && a_cnt > 0) || (rate(a_cnt, a_len) > rate(b_cnt, b_len) + 1e-9);
        if worse {
            signal_worse = true;
            if sig == "program_failed" {
                program_failed_after_runs = a_cnt;
            }
            regressions.push(FactRegression {
                kind: sig.to_owned(),
                before_affected: b_cnt,
                before_runs: b_len,
                after_affected: a_cnt,
                after_runs: a_len,
                less_than_half_after: a_cnt.saturating_mul(2) < a_len,
                summary: format!("signal `{sig}`"),
            });
        }
    }
    let signal_changed = b.signals.keys().collect::<BTreeSet<_>>()
        != a.signals.keys().collect::<BTreeSet<_>>()
        || signal_worse;
    if signal_changed {
        notes.push(format!(
            "signal: BEFORE {} -> AFTER {}",
            fmt_count_map(&b.signals),
            fmt_count_map(&a.signals)
        ));
    }

    // 2. Frames lost (BEFORE rendered frames, AFTER lost frames on more runs or altogether).
    let b_missing_frames = b_len.saturating_sub(b.runs_with_frames);
    let a_missing_frames = a_len.saturating_sub(a.runs_with_frames);
    let frames_lost = b.runs_with_frames > 0
        && (a.runs_with_frames == 0
            || (b_missing_frames == 0 && a_missing_frames > 0)
            || rate(a_missing_frames, a_len) > rate(b_missing_frames, b_len) + 1e-9);
    if frames_lost {
        regressions.push(FactRegression {
            kind: "frames_lost".to_owned(),
            before_affected: b_missing_frames,
            before_runs: b_len,
            after_affected: a_missing_frames,
            after_runs: a_len,
            less_than_half_after: a_missing_frames.saturating_mul(2) < a_len,
            summary: "frames missing".to_owned(),
        });
        notes.push(format!(
            "frames: BEFORE present in {}/{b_len} runs -> AFTER present in {}/{a_len} runs",
            b.runs_with_frames, a.runs_with_frames
        ));
    }

    // 3. Refused pipelines (hard failure: draws are silently dropped by Metal).
    let b_ref_runs = before.iter().filter(|r| r.refused_pipelines.is_some_and(|v| v > 0)).count();
    let a_ref_runs = after.iter().filter(|r| r.refused_pipelines.is_some_and(|v| v > 0)).count();
    let b_ref_vals: Vec<f64> = before.iter().filter_map(|r| r.refused_pipelines.map(|v| v as f64)).collect();
    let a_ref_vals: Vec<f64> = after.iter().filter_map(|r| r.refused_pipelines.map(|v| v as f64)).collect();
    let b_ref_med = if b_ref_vals.is_empty() { 0.0 } else { median(&b_ref_vals) };
    let a_ref_med = if a_ref_vals.is_empty() { 0.0 } else { median(&a_ref_vals) };
    let b_ref_tot = b.refused_pipelines_total.unwrap_or(0);
    let a_ref_tot = a.refused_pipelines_total.unwrap_or(0);
    let refused_pipelines_worse = (b_ref_runs == 0 && a_ref_runs > 0)
        || rate(a_ref_runs, a_len) > rate(b_ref_runs, b_len) + 1e-9
        || (a_ref_runs > 0 && a_ref_med > b_ref_med + 1e-9);
    let refused_pipelines_changed = refused_pipelines_worse
        || (b_ref_tot == 0) != (a_ref_tot == 0)
        || (b_ref_med - a_ref_med).abs() > 1e-9;
    if refused_pipelines_worse {
        regressions.push(FactRegression {
            kind: "refused_pipeline".to_owned(),
            before_affected: b_ref_runs,
            before_runs: b_len,
            after_affected: a_ref_runs,
            after_runs: a_len,
            less_than_half_after: a_ref_runs.saturating_mul(2) < a_len,
            summary: "refused pipeline".to_owned(),
        });
    }
    if refused_pipelines_changed {
        notes.push(format!(
            "refused pipelines: BEFORE {b_ref_runs}/{b_len} runs (total {b_ref_tot}) -> AFTER {a_ref_runs}/{a_len} runs (total {a_ref_tot})"
        ));
    }

    // 4. Hard faults (`render.fault` excluding `effect: "unclear"`, hard `gpu.fault`,
    //    hard `gpu.queue_stall`, `digest.faults`).
    let b_fault_runs = before.iter().filter(|r| r.faults_total > 0).count();
    let a_fault_runs = after.iter().filter(|r| r.faults_total > 0).count();
    let b_fault_med = if before.is_empty() {
        0.0
    } else {
        median(&before.iter().map(|r| r.faults_total as f64).collect::<Vec<_>>())
    };
    let a_fault_med = if after.is_empty() {
        0.0
    } else {
        median(&after.iter().map(|r| r.faults_total as f64).collect::<Vec<_>>())
    };
    let new_fault_kinds: Vec<&String> =
        a.fault_kinds.keys().filter(|k| !b.fault_kinds.contains_key(*k)).collect();
    let new_fault_runs = if new_fault_kinds.is_empty() {
        0
    } else {
        after.iter().filter(|r| new_fault_kinds.iter().any(|k| r.fault_kinds.contains_key(*k))).count()
    };
    let faults_worse = !new_fault_kinds.is_empty()
        || (b_fault_runs == 0 && a_fault_runs > 0)
        || rate(a_fault_runs, a_len) > rate(b_fault_runs, b_len) + 1e-9
        || (a_fault_runs > 0 && a_fault_med > b_fault_med + 1e-9);
    let faults_changed =
        faults_worse || b.fault_kinds != a.fault_kinds || (b_fault_med - a_fault_med).abs() > 1e-9;
    if faults_worse {
        let affected = if !new_fault_kinds.is_empty() && new_fault_runs > 0 && a_fault_runs <= b_fault_runs {
            new_fault_runs
        } else {
            a_fault_runs
        };
        let detail = if !new_fault_kinds.is_empty() {
            format!(
                "render/GPU fault ({})",
                new_fault_kinds.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
            )
        } else {
            "render/GPU fault".to_owned()
        };
        regressions.push(FactRegression {
            kind: "render_fault".to_owned(),
            before_affected: b_fault_runs,
            before_runs: b_len,
            after_affected: affected,
            after_runs: a_len,
            less_than_half_after: affected.saturating_mul(2) < a_len,
            summary: detail,
        });
    }
    if faults_changed {
        notes.push(format!(
            "faults: BEFORE {b_fault_runs}/{b_len} runs, total {} ({}) -> AFTER {a_fault_runs}/{a_len} runs, total {} ({})",
            b.faults_total,
            fmt_u64_map(&b.fault_kinds),
            a.faults_total,
            fmt_u64_map(&a.fault_kinds)
        ));
    }

    // 4b. Informational `render.fault` events marked `effect: "unclear"` (never exit 1 on their own).
    let b_unclear_runs = before.iter().filter(|r| r.unclear_faults_total > 0).count();
    let a_unclear_runs = after.iter().filter(|r| r.unclear_faults_total > 0).count();
    let unclear_faults_changed = b.unclear_faults_total != a.unclear_faults_total
        || b_unclear_runs != a_unclear_runs
        || b.unclear_fault_kinds != a.unclear_fault_kinds;
    if unclear_faults_changed {
        notes.push(format!(
            "unclear render faults (non-fatal): BEFORE {b_unclear_runs}/{b_len} runs, total {} ({}) -> AFTER {a_unclear_runs}/{a_len} runs, total {} ({})",
            b.unclear_faults_total,
            fmt_u64_map(&b.unclear_fault_kinds),
            a.unclear_faults_total,
            fmt_u64_map(&a.unclear_fault_kinds)
        ));
    }

    // 5. Exit code / exec error regressions (higher failure rate or a new non-zero exit / error).
    let b_fail_runs = before.iter().filter(|r| is_bad_exit(r)).count();
    let a_fail_runs = after.iter().filter(|r| is_bad_exit(r)).count();
    let new_bad_exit_runs =
        after.iter().filter(|r| is_bad_exit(r) && !b.exit_codes.contains_key(&exit_label(r))).count();
    let exit_worse = (b_fail_runs == 0 && a_fail_runs > 0)
        || rate(a_fail_runs, a_len) > rate(b_fail_runs, b_len) + 1e-9
        || new_bad_exit_runs > 0;
    let exit_changed = exit_worse
        || b.exit_codes.keys().collect::<BTreeSet<_>>() != a.exit_codes.keys().collect::<BTreeSet<_>>();
    if exit_worse {
        let already_same_as_program_failed =
            program_failed_after_runs == a_fail_runs && new_bad_exit_runs == 0 && a_fail_runs > 0;
        if !already_same_as_program_failed {
            let affected = if rate(a_fail_runs, a_len) > rate(b_fail_runs, b_len) + 1e-9 {
                a_fail_runs
            } else {
                new_bad_exit_runs.max(a_fail_runs)
            };
            let summary = if new_bad_exit_runs > 0 && b_fail_runs > 0 && a_fail_runs == b_fail_runs {
                "different exit code/error".to_owned()
            } else {
                "non-zero exit or error".to_owned()
            };
            regressions.push(FactRegression {
                kind: "exit_code".to_owned(),
                before_affected: b_fail_runs,
                before_runs: b_len,
                after_affected: affected,
                after_runs: a_len,
                less_than_half_after: affected.saturating_mul(2) < a_len,
                summary,
            });
        }
    }
    if exit_changed {
        notes.push(format!(
            "exit: BEFORE {} -> AFTER {}",
            fmt_count_map(&b.exit_codes),
            fmt_count_map(&a.exit_codes)
        ));
    }

    // 6. Bound and `gpu_bound_frames` share (informational only; does not trigger exit 1 on its own).
    let bound_changed = !b.bounds.is_empty()
        && !a.bounds.is_empty()
        && b.bounds.keys().collect::<BTreeSet<_>>() != a.bounds.keys().collect::<BTreeSet<_>>();
    if bound_changed {
        notes.push(format!(
            "bound: BEFORE {} -> AFTER {}",
            fmt_count_map(&b.bounds),
            fmt_count_map(&a.bounds)
        ));
    }
    if let (Some(b_gbf), Some(b_gft), Some(a_gbf), Some(a_gft)) = (
        b.gpu_bound_frames_total,
        b.gpu_frames_total.filter(|&t| t > 0),
        a.gpu_bound_frames_total,
        a.gpu_frames_total.filter(|&t| t > 0),
    ) {
        let b_pct = 100.0 * b_gbf as f64 / b_gft as f64;
        let a_pct = 100.0 * a_gbf as f64 / a_gft as f64;
        if bound_changed || (a_pct - b_pct).abs() >= 5.0 || (b_gbf == 0) != (a_gbf == 0) {
            notes.push(format!(
                "gpu-bound frames: BEFORE {b_gbf}/{b_gft} ({b_pct:.1} %) -> AFTER {a_gbf}/{a_gft} ({a_pct:.1} %)"
            ));
        }
    }

    // 7. Hotspots (only compare runs with the same normalization scope: per-slow-frame vs whole-run).
    let new_hotspots = compare_hotspots(before, after);

    FactChanges {
        before: b,
        after: a,
        signal_changed,
        signal_worse,
        exit_changed,
        exit_worse,
        faults_changed,
        faults_worse,
        unclear_faults_changed,
        refused_pipelines_changed,
        refused_pipelines_worse,
        frames_lost,
        bound_changed,
        regressions,
        new_hotspots,
        notes,
    }
}

fn compare_hotspots(before: &[RunRecord], after: &[RunRecord]) -> Vec<HotspotGrowth> {
    let after_with_hs: Vec<&RunRecord> = after.iter().filter(|r| !r.hotspots.is_empty()).collect();
    if after_with_hs.is_empty() {
        return Vec::new();
    }
    let after_has_psf = after_with_hs.iter().any(|r| r.hotspots.iter().any(|h| h.per_slow_frame));
    let after_has_whole = after_with_hs.iter().any(|r| r.hotspots.iter().any(|h| !h.per_slow_frame));
    // Pick the scope present in AFTER (prefer per-slow-frame when rendering).
    let target_psf = if after_has_psf {
        true
    } else if after_has_whole {
        false
    } else {
        return Vec::new();
    };

    let after_scoped: Vec<&RunRecord> = after_with_hs
        .into_iter()
        .filter(|r| r.hotspots.iter().any(|h| h.per_slow_frame == target_psf))
        .collect();
    let before_with_hs: Vec<&RunRecord> = before.iter().filter(|r| !r.hotspots.is_empty()).collect();
    let before_scoped: Vec<&RunRecord> = before_with_hs
        .iter()
        .copied()
        .filter(|r| r.hotspots.iter().any(|h| h.per_slow_frame == target_psf))
        .collect();
    // Never subtract whole-run hotspots from per-slow-frame hotspots (or vice versa).
    if !before_with_hs.is_empty() && before_scoped.is_empty() {
        return Vec::new();
    }

    let mut all_frames: BTreeSet<&str> = BTreeSet::new();
    for r in after_scoped.iter().chain(before_scoped.iter()) {
        for h in &r.hotspots {
            if h.per_slow_frame == target_psf {
                all_frames.insert(h.frame.as_str());
            }
        }
    }

    let mut grown = Vec::new();
    for frame in all_frames {
        let before_vals: Vec<f64> = before_scoped
            .iter()
            .map(|r| {
                r.hotspots
                    .iter()
                    .find(|h| h.frame == frame && h.per_slow_frame == target_psf)
                    .map_or(0.0, |h| h.total_ms_per_slow_frame)
            })
            .collect();
        let after_totals: Vec<f64> = after_scoped
            .iter()
            .map(|r| {
                r.hotspots
                    .iter()
                    .find(|h| h.frame == frame && h.per_slow_frame == target_psf)
                    .map_or(0.0, |h| h.total_ms_per_slow_frame)
            })
            .collect();
        let after_ons: Vec<f64> = after_scoped
            .iter()
            .map(|r| {
                r.hotspots
                    .iter()
                    .find(|h| h.frame == frame && h.per_slow_frame == target_psf)
                    .map_or(0.0, |h| h.on_ms_per_slow_frame)
            })
            .collect();
        let after_offs: Vec<f64> = after_scoped
            .iter()
            .map(|r| {
                r.hotspots
                    .iter()
                    .find(|h| h.frame == frame && h.per_slow_frame == target_psf)
                    .map_or(0.0, |h| h.off_ms_per_slow_frame)
            })
            .collect();

        let b_med = if before_vals.is_empty() { 0.0 } else { median(&before_vals) };
        let a_med = median(&after_totals);
        let growth = a_med - b_med;
        let is_new = b_med == 0.0 && a_med > 0.0;
        let significant = growth >= 0.5 && (is_new || a_med >= b_med * 1.25);
        if significant {
            grown.push(HotspotGrowth {
                frame: frame.to_owned(),
                before_ms: b_med,
                after_ms: a_med,
                growth_ms: growth,
                after_on_ms: median(&after_ons),
                after_off_ms: median(&after_offs),
                per_slow_frame: target_psf,
                is_new,
            });
        }
    }

    grown.sort_by(|a, b| b.growth_ms.total_cmp(&a.growth_ms).then_with(|| a.frame.cmp(&b.frame)));
    grown.truncate(5);
    grown
}

fn fmt_count_map(map: &BTreeMap<String, usize>) -> String {
    if map.is_empty() {
        return "none".to_owned();
    }
    map.iter().map(|(k, v)| format!("{v}x {k}")).collect::<Vec<_>>().join(", ")
}

fn fmt_u64_map(map: &BTreeMap<String, u64>) -> String {
    if map.is_empty() {
        return "none".to_owned();
    }
    map.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join(", ")
}
