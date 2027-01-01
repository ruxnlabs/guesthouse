// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Concise ten-second human text rendering for [`CompareReport`].

use crate::compare::{
    CompareReport, CompareVerdict, FamilyPolicy, MetricComparison, MetricId, MetricVerdict, MissingMetric,
    WorseBy,
};
use crate::facts::FactChanges;
use std::fmt::Write as _;

fn interval_brackets(open: [bool; 2]) -> (char, char) {
    (if open[0] { '(' } else { '[' }, if open[1] { ')' } else { ']' })
}

fn clean_zero(v: f64) -> f64 {
    if v == 0.0 { 0.0 } else { v }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_summary_line(
    verdict: CompareVerdict,
    worse_by: Option<WorseBy>,
    family_policy: FamilyPolicy,
    metrics: &[MetricComparison],
    missing_metrics: &[MissingMetric],
    facts: &FactChanges,
    before_n: usize,
    after_n: usize,
    missing_rendering_p50: bool,
) -> String {
    let highlight = |target: MetricVerdict| -> Option<&MetricComparison> {
        metrics.iter().filter(|m| m.verdict == target).max_by(|a, b| {
            let prio = |id: MetricId| if id == MetricId::FrameP50Ms { 2 } else { 1 };
            prio(a.metric)
                .cmp(&prio(b.metric))
                .then_with(|| a.pct_change.unwrap_or(0.0).abs().total_cmp(&b.pct_change.unwrap_or(0.0).abs()))
        })
    };
    let primary_scope_note = if family_policy == FamilyPolicy::PrimaryOnly
        && metrics.iter().any(|m| m.verdict == MetricVerdict::NotJudged)
    {
        " (primary metric only; 6+ runs a side judges all metrics)"
    } else {
        ""
    };

    match verdict {
        CompareVerdict::Slower => match worse_by {
            Some(WorseBy::Metrics) => {
                if let Some(m) = highlight(MetricVerdict::Slower) {
                    let base = format!("AFTER is slower (metrics): {}", fmt_metric_headline(m));
                    if let Some(f) = highlight(MetricVerdict::Faster) {
                        format!("{base} (mixed: {} faster)", f.label)
                    } else {
                        base
                    }
                } else {
                    "AFTER is slower (metrics).".to_owned()
                }
            }
            Some(WorseBy::Facts) | None => {
                if let Some(reg) = facts.regressions.first() {
                    let chance = if reg.less_than_half_after {
                        " (fewer than half of runs; chance can do that too)"
                    } else {
                        ""
                    };
                    let prev = if reg.before_affected > 0 {
                        format!(" (was {} of {})", reg.before_affected, reg.before_runs)
                    } else {
                        String::new()
                    };
                    format!(
                        "AFTER regressed (facts): {} in {} of {} runs{prev}{chance}",
                        reg.summary, reg.after_affected, reg.after_runs
                    )
                } else {
                    "AFTER regressed (facts).".to_owned()
                }
            }
        },
        CompareVerdict::Faster => {
            if let Some(m) = highlight(MetricVerdict::Faster) {
                format!("AFTER is faster: {}{primary_scope_note}", fmt_metric_headline(m))
            } else {
                format!("AFTER is faster.{primary_scope_note}")
            }
        }
        CompareVerdict::Same => {
            if let Some(m) = metrics
                .iter()
                .find(|m| m.metric == MetricId::FrameP50Ms && m.verdict == MetricVerdict::Same)
                .or_else(|| metrics.iter().find(|m| m.verdict == MetricVerdict::Same))
            {
                format!("No meaningful change: {}{primary_scope_note}", fmt_metric_headline(m))
            } else {
                format!("No meaningful change.{primary_scope_note}")
            }
        }
        CompareVerdict::Unclear => {
            if family_policy == FamilyPolicy::BelowMinimum {
                return format!(
                    "Unclear ({before_n} BEFORE vs {after_n} AFTER runs): need at least 4 runs a side for the primary metric, or 6 for all metrics."
                );
            }
            let open_judged: Vec<&MetricComparison> =
                metrics.iter().filter(|m| m.verdict == MetricVerdict::Unclear).collect();
            if missing_rendering_p50 {
                if let Some(mm) = missing_metrics.iter().find(|m| m.metric == MetricId::FrameP50Ms) {
                    return format!(
                        "Unclear: runs drew frames but frame p50 is only on {}.",
                        mm.present_on.to_ascii_uppercase()
                    );
                }
                return "Unclear: runs drew frames without frame p50 (cannot declare same from duration)."
                    .to_owned();
            }
            if !missing_metrics.is_empty() && open_judged.is_empty() {
                let names: Vec<String> = missing_metrics
                    .iter()
                    .map(|m| format!("{} (only on {})", m.label, m.present_on.to_ascii_uppercase()))
                    .collect();
                return format!("Unclear: missing on one side: {}.", names.join(", "));
            }
            if open_judged.len() == 1 && missing_metrics.is_empty() {
                let m = open_judged[0];
                let need =
                    m.runs_needed_per_side.map(|n| format!("; need ~{n} runs a side")).unwrap_or_default();
                return format!("Unclear: {}{need}", fmt_metric_headline(m));
            }
            let mut open_parts: Vec<String> = open_judged
                .iter()
                .take(4)
                .map(|m| match m.runs_needed_per_side {
                    Some(n) => format!("{} (need ~{n}/side)", m.label),
                    None => m.label.clone(),
                })
                .collect();
            if open_judged.len() > 4 {
                open_parts.push(format!("+{} more", open_judged.len() - 4));
            }
            for mm in missing_metrics.iter().take(2) {
                open_parts.push(format!("{} missing on one side", mm.label));
            }
            if open_parts.is_empty() {
                "Unclear: no comparable numeric metrics found.".to_owned()
            } else {
                format!("Unclear (open: {}).", open_parts.join(", "))
            }
        }
    }
}

fn fmt_metric_headline(m: &MetricComparison) -> String {
    let b = fmt_val(m.before.median, m.metric);
    let a = fmt_val(m.after.median, m.metric);
    let has_ci = m.before.n >= 2 && m.after.n >= 2;
    let sane_pct = m
        .pct_change
        .zip(m.pct_ci)
        .filter(|&(pct, [lo, hi])| pct.abs() < 1000.0 && lo >= -100.0 && hi < 1000.0);
    match (sane_pct, has_ci) {
        (Some((pct, [lo, hi])), true) => {
            let (lb, rb) = interval_brackets(m.pct_ci_open.unwrap_or([false, false]));
            let (pct, lo, hi) = (clean_zero(pct), clean_zero(lo), clean_zero(hi));
            format!("{} {b} -> {a} {} ({pct:+.1} %, {lb}{lo:+.1} to {hi:+.1}{rb} %)", m.label, m.unit)
        }
        (Some((pct, _)), false) => {
            let pct = clean_zero(pct);
            format!("{} {b} -> {a} {} ({pct:+.1} %, no CI)", m.label, m.unit)
        }
        (None, true) => {
            let (lb, rb) = interval_brackets(m.hl_diff_ci_open);
            let (d, lo, hi) =
                (clean_zero(m.hl_diff), clean_zero(m.hl_diff_ci[0]), clean_zero(m.hl_diff_ci[1]));
            format!(
                "{} {b} -> {a} {} ({d:+.1} {}, {lb}{lo:+.1} to {hi:+.1}{rb} {})",
                m.label, m.unit, m.unit, m.unit
            )
        }
        (None, false) => {
            let d = clean_zero(m.hl_diff);
            format!("{} {b} -> {a} {} ({d:+.1} {}, no CI)", m.label, m.unit, m.unit)
        }
    }
}

fn fmt_val(v: f64, id: MetricId) -> String {
    match id {
        MetricId::PeakVramMb | MetricId::DurationMs => format!("{v:.0}"),
        _ => format!("{v:.1}"),
    }
}

/// Renders a concise human-readable report designed to be scanned in ten seconds.
pub fn format_compare_text(report: &CompareReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{}", report.summary);

    if !report.warnings.is_empty() {
        let _ = writeln!(out);
        for w in &report.warnings {
            let _ = writeln!(out, "Warning: {}", w.message);
        }
    }

    if !report.metrics.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "{:<24} {:>14} {:>14} {:>26}  Verdict",
            "Metric",
            format!("BEFORE (n={})", report.before_runs),
            format!("AFTER (n={})", report.after_runs),
            "Change (CI)"
        );
        let _ = writeln!(out, "{}", "-".repeat(98));
        for m in &report.metrics {
            let b_str =
                format!("{} +-{}", fmt_val(m.before.median, m.metric), fmt_val(m.before.iqr, m.metric));
            let a_str = format!("{} +-{}", fmt_val(m.after.median, m.metric), fmt_val(m.after.iqr, m.metric));
            let has_ci = m.before.n >= 2 && m.after.n >= 2;
            let sane_pct = m
                .pct_change
                .zip(m.pct_ci)
                .filter(|&(pct, [lo, hi])| pct.abs() < 1000.0 && lo >= -100.0 && hi < 1000.0);
            let change_str = match (sane_pct, has_ci) {
                (Some((pct, [lo, hi])), true) => {
                    let (lb, rb) = interval_brackets(m.pct_ci_open.unwrap_or([false, false]));
                    let (pct, lo, hi) = (clean_zero(pct), clean_zero(lo), clean_zero(hi));
                    format!("{pct:+.1}% {lb}{lo:+.1}..{hi:+.1}{rb}%")
                }
                (Some((pct, _)), false) => format!("{:+.1}% (no CI)", clean_zero(pct)),
                (None, true) => {
                    let (lb, rb) = interval_brackets(m.hl_diff_ci_open);
                    let (d, lo, hi) =
                        (clean_zero(m.hl_diff), clean_zero(m.hl_diff_ci[0]), clean_zero(m.hl_diff_ci[1]));
                    format!("{d:+.1} {} {lb}{lo:+.1}..{hi:+.1}{rb}", m.unit)
                }
                (None, false) => format!("{:+.1} {} (no CI)", clean_zero(m.hl_diff), m.unit),
            };
            let approx_tag = if m.approximate { " [approx]" } else { "" };
            let verdict_str = match (m.verdict, m.runs_needed_per_side, m.not_judged_reason.as_deref()) {
                (MetricVerdict::Unclear, Some(need), _) => format!("unclear (need ~{need}/side){approx_tag}"),
                (MetricVerdict::NotJudged, _, Some(reason)) => {
                    format!("not judged ({reason}){approx_tag}")
                }
                (v, _, _) => format!("{}{approx_tag}", v.as_str()),
            };
            let name = format!("{} ({})", m.label, m.unit);
            let _ = writeln!(out, "{name:<24} {b_str:>14} {a_str:>14} {change_str:>26}  {verdict_str}");
        }
    }

    if !report.missing_metrics.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "Metrics present on only one side:");
        for mm in &report.missing_metrics {
            let _ = writeln!(
                out,
                "  - {}: only on {} ({}/{} runs)",
                mm.label,
                mm.present_on.to_ascii_uppercase(),
                mm.present_runs,
                mm.total_runs
            );
        }
    }

    if report.facts.any_changed() {
        let _ = writeln!(out);
        let _ = writeln!(out, "Changed facts:");
        for reg in &report.facts.regressions {
            let chance =
                if reg.less_than_half_after { " (fewer than half; chance can do that too)" } else { "" };
            let _ = writeln!(
                out,
                "  - regressed: {} in {} of {} runs (was {} of {}){chance}",
                reg.summary, reg.after_affected, reg.after_runs, reg.before_affected, reg.before_runs
            );
        }
        for note in &report.facts.notes {
            let _ = writeln!(out, "  - {note}");
        }
        for hs in &report.facts.new_hotspots {
            let scope = if hs.per_slow_frame { "ms/slow frame" } else { "ms" };
            let tag = if hs.is_new { "new hotspot" } else { "hotspot grew" };
            let _ = writeln!(
                out,
                "  - {tag}: {} {:.1} -> {:.1} {scope} (+{:.1}, on {:.1}, off {:.1})",
                hs.frame, hs.before_ms, hs.after_ms, hs.growth_ms, hs.after_on_ms, hs.after_off_ms
            );
        }
    }

    out
}
