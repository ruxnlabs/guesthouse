// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Non-numeric fact comparisons (signals, exit codes, faults, refused pipelines, bound, and
//! hotspots whose time per slow frame grew most).

use crate::run::{RunRecord, is_failure_signal, signal_precedence};
use crate::stats::median;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Non-numeric facts summarized for one side.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideFacts {
    pub signals: BTreeMap<String, usize>,
    pub exit_codes: BTreeMap<String, usize>,
    pub faults_total: u64,
    pub fault_kinds: BTreeMap<String, u64>,
    pub refused_pipelines_total: Option<u64>,
    pub bounds: BTreeMap<String, usize>,
}

/// A function whose time per slow frame (or run time without frames) grew most in AFTER.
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
    pub refused_pipelines_changed: bool,
    pub refused_pipelines_worse: bool,
    pub bound_changed: bool,
    pub new_hotspots: Vec<HotspotGrowth>,
    pub notes: Vec<String>,
}

impl FactChanges {
    pub fn any_worse(&self) -> bool {
        self.signal_worse || self.exit_worse || self.faults_worse || self.refused_pipelines_worse
    }

    pub fn any_changed(&self) -> bool {
        self.signal_changed
            || self.exit_changed
            || self.faults_changed
            || self.refused_pipelines_changed
            || self.bound_changed
            || !self.new_hotspots.is_empty()
    }
}

fn summarize_side_facts(runs: &[RunRecord]) -> SideFacts {
    let mut facts = SideFacts::default();
    let mut saw_refused = false;
    let mut refused_sum = 0u64;

    for r in runs {
        if let Some(sig) = &r.signal {
            *facts.signals.entry(sig.clone()).or_insert(0) += 1;
        }
        let exit_label = match (&r.exec_error, r.exit_code) {
            (Some(err), _) => format!("error:{err}"),
            (None, Some(code)) => format!("exit {code}"),
            (None, None) => "none".to_owned(),
        };
        *facts.exit_codes.entry(exit_label).or_insert(0) += 1;

        facts.faults_total = facts.faults_total.saturating_add(r.faults_total);
        for (kind, &cnt) in &r.fault_kinds {
            *facts.fault_kinds.entry(kind.clone()).or_insert(0) += cnt;
        }
        if let Some(refused) = r.refused_pipelines {
            saw_refused = true;
            refused_sum = refused_sum.saturating_add(refused);
        }
        if let Some(bound) = &r.bound {
            *facts.bounds.entry(bound.clone()).or_insert(0) += 1;
        }
    }
    if saw_refused {
        facts.refused_pipelines_total = Some(refused_sum);
    }
    facts
}

pub(crate) fn compare_facts(before: &[RunRecord], after: &[RunRecord]) -> FactChanges {
    let b = summarize_side_facts(before);
    let a = summarize_side_facts(after);
    let mut notes = Vec::new();

    // Signal
    let signal_changed =
        b.signals.keys().collect::<BTreeSet<_>>() != a.signals.keys().collect::<BTreeSet<_>>();
    let b_worst_sig = b.signals.keys().map(|s| signal_precedence(s)).max().unwrap_or(0);
    let a_worst_failure =
        a.signals.keys().filter(|s| is_failure_signal(s)).map(|s| signal_precedence(s)).max().unwrap_or(0);
    let new_failure_signal = a.signals.keys().any(|s| is_failure_signal(s) && !b.signals.contains_key(s));
    let signal_worse = (a_worst_failure > b_worst_sig) || new_failure_signal;
    if signal_changed || signal_worse {
        notes.push(format!(
            "signal: BEFORE {} -> AFTER {}",
            fmt_count_map(&b.signals),
            fmt_count_map(&a.signals)
        ));
    }

    // Exit code / exec error
    let exit_changed =
        b.exit_codes.keys().collect::<BTreeSet<_>>() != a.exit_codes.keys().collect::<BTreeSet<_>>();
    let failure_rate = |runs: &[RunRecord]| -> f64 {
        if runs.is_empty() {
            return 0.0;
        }
        let fails = runs.iter().filter(|r| r.exec_error.is_some() || r.exit_code != Some(0)).count();
        fails as f64 / runs.len() as f64
    };
    let b_fail = failure_rate(before);
    let a_fail = failure_rate(after);
    let exit_worse = (b_fail == 0.0 && a_fail > 0.0) || (a_fail > b_fail + 1e-9 && a_fail >= 0.5);
    if exit_changed {
        notes.push(format!(
            "exit: BEFORE {} -> AFTER {}",
            fmt_count_map(&b.exit_codes),
            fmt_count_map(&a.exit_codes)
        ));
    }

    // Faults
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
    let new_fault_kind = a.fault_kinds.keys().any(|k| !b.fault_kinds.contains_key(k));
    let faults_changed = b.fault_kinds != a.fault_kinds || (b_fault_med - a_fault_med).abs() > 1e-9;
    let faults_worse =
        new_fault_kind || (b.faults_total == 0 && a.faults_total > 0) || (a_fault_med > b_fault_med + 1e-9);
    if faults_changed {
        notes.push(format!(
            "faults: BEFORE {} ({}) -> AFTER {} ({})",
            b.faults_total,
            fmt_u64_map(&b.fault_kinds),
            a.faults_total,
            fmt_u64_map(&a.fault_kinds)
        ));
    }

    // Refused pipelines
    let b_ref_vals: Vec<f64> = before.iter().filter_map(|r| r.refused_pipelines.map(|v| v as f64)).collect();
    let a_ref_vals: Vec<f64> = after.iter().filter_map(|r| r.refused_pipelines.map(|v| v as f64)).collect();
    let (refused_pipelines_changed, refused_pipelines_worse) = if !b_ref_vals.is_empty()
        && !a_ref_vals.is_empty()
    {
        let bm = median(&b_ref_vals);
        let am = median(&a_ref_vals);
        let b_tot = b.refused_pipelines_total.unwrap_or(0);
        let a_tot = a.refused_pipelines_total.unwrap_or(0);
        let changed = (bm - am).abs() > 1e-9 || (b_tot == 0) != (a_tot == 0);
        let worse = (b_tot == 0 && a_tot > 0) || am > bm + 1e-9;
        if changed {
            notes.push(format!(
                "refused pipelines: BEFORE median {bm:.1} (total {b_tot}) -> AFTER median {am:.1} (total {a_tot})"
            ));
        }
        (changed, worse)
    } else {
        (false, false)
    };

    // Bound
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

    // Hotspots whose time per slow frame grew most.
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
        refused_pipelines_changed,
        refused_pipelines_worse,
        bound_changed,
        new_hotspots,
        notes,
    }
}

fn compare_hotspots(before: &[RunRecord], after: &[RunRecord]) -> Vec<HotspotGrowth> {
    let before_with_hs: Vec<&RunRecord> = before.iter().filter(|r| !r.hotspots.is_empty()).collect();
    let after_with_hs: Vec<&RunRecord> = after.iter().filter(|r| !r.hotspots.is_empty()).collect();
    if after_with_hs.is_empty() {
        return Vec::new();
    }

    let mut all_frames: BTreeSet<&str> = BTreeSet::new();
    for r in after_with_hs.iter().chain(before_with_hs.iter()) {
        for h in &r.hotspots {
            all_frames.insert(h.frame.as_str());
        }
    }

    let mut grown = Vec::new();
    for frame in all_frames {
        let before_vals: Vec<f64> = before_with_hs
            .iter()
            .map(|r| r.hotspots.iter().find(|h| h.frame == frame).map_or(0.0, |h| h.total_ms_per_slow_frame))
            .collect();
        let after_totals: Vec<f64> = after_with_hs
            .iter()
            .map(|r| r.hotspots.iter().find(|h| h.frame == frame).map_or(0.0, |h| h.total_ms_per_slow_frame))
            .collect();
        let after_ons: Vec<f64> = after_with_hs
            .iter()
            .map(|r| r.hotspots.iter().find(|h| h.frame == frame).map_or(0.0, |h| h.on_ms_per_slow_frame))
            .collect();
        let after_offs: Vec<f64> = after_with_hs
            .iter()
            .map(|r| r.hotspots.iter().find(|h| h.frame == frame).map_or(0.0, |h| h.off_ms_per_slow_frame))
            .collect();

        let b_med = if before_vals.is_empty() { 0.0 } else { median(&before_vals) };
        let a_med = median(&after_totals);
        let growth = a_med - b_med;
        let is_new = b_med == 0.0 && a_med > 0.0;
        let significant = growth >= 0.5 && (is_new || a_med >= b_med * 1.25);
        if significant {
            let per_slow_frame = after_with_hs
                .iter()
                .flat_map(|r| r.hotspots.iter())
                .find(|h| h.frame == frame)
                .is_none_or(|h| h.per_slow_frame);
            grown.push(HotspotGrowth {
                frame: frame.to_owned(),
                before_ms: b_med,
                after_ms: a_med,
                growth_ms: growth,
                after_on_ms: median(&after_ons),
                after_off_ms: median(&after_offs),
                per_slow_frame,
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
