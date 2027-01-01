// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Concise ten-second human text rendering for [`CompareReport`].

use crate::compare::{CompareReport, CompareVerdict, MetricComparison, MetricId, MetricVerdict};
use crate::facts::FactChanges;
use std::fmt::Write as _;

pub(crate) fn build_summary_line(
    verdict: CompareVerdict,
    metrics: &[MetricComparison],
    facts: &FactChanges,
    before_n: usize,
    after_n: usize,
) -> String {
    let highlight = |target: MetricVerdict| -> Option<&MetricComparison> {
        metrics.iter().filter(|m| m.verdict == target).max_by(|a, b| {
            let prio = |id: MetricId| if id == MetricId::FrameP50Ms { 2 } else { 1 };
            prio(a.metric)
                .cmp(&prio(b.metric))
                .then_with(|| a.pct_change.unwrap_or(0.0).abs().total_cmp(&b.pct_change.unwrap_or(0.0).abs()))
        })
    };

    match verdict {
        CompareVerdict::Slower => {
            if let Some(m) = highlight(MetricVerdict::Slower) {
                let base = format!("AFTER is slower: {}", fmt_metric_headline(m));
                if let Some(f) = highlight(MetricVerdict::Faster) {
                    format!("{base} (mixed: {} faster)", f.label)
                } else {
                    base
                }
            } else if let Some(first_fact) = facts.notes.first() {
                format!("AFTER regressed: {first_fact}")
            } else {
                "AFTER regressed.".to_owned()
            }
        }
        CompareVerdict::Faster => {
            if let Some(m) = highlight(MetricVerdict::Faster) {
                format!("AFTER is faster: {}", fmt_metric_headline(m))
            } else {
                "AFTER is faster.".to_owned()
            }
        }
        CompareVerdict::Same => {
            if let Some(m) = metrics
                .iter()
                .find(|m| m.metric == MetricId::FrameP50Ms && m.verdict == MetricVerdict::Same)
                .or_else(|| metrics.iter().find(|m| m.verdict == MetricVerdict::Same))
            {
                format!("No meaningful change: {}", fmt_metric_headline(m))
            } else {
                "No meaningful change.".to_owned()
            }
        }
        CompareVerdict::Unclear => {
            if before_n < 2 || after_n < 2 {
                format!(
                    "Unclear ({before_n} BEFORE vs {after_n} AFTER run): one run on a side cannot prove a change; take at least 5-6 runs a side."
                )
            } else if let Some(m) =
                metrics.iter().find(|m| m.metric == MetricId::FrameP50Ms).or_else(|| metrics.first())
            {
                let need =
                    m.runs_needed_per_side.map(|n| format!("; need ~{n} runs a side")).unwrap_or_default();
                format!("Unclear: {}{need}", fmt_metric_headline(m))
            } else {
                "Unclear: no comparable numeric metrics found.".to_owned()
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
            format!("{} {b} -> {a} {} ({pct:+.1} %, {lo:+.1} to {hi:+.1} %)", m.label, m.unit)
        }
        (Some((pct, _)), false) => {
            format!("{} {b} -> {a} {} ({pct:+.1} %, no CI)", m.label, m.unit)
        }
        (None, true) => {
            format!(
                "{} {b} -> {a} {} ({:+.1} {}, {:+.1} to {:+.1} {})",
                m.label, m.unit, m.hl_diff, m.unit, m.hl_diff_ci[0], m.hl_diff_ci[1], m.unit
            )
        }
        (None, false) => {
            format!("{} {b} -> {a} {} ({:+.1} {}, no CI)", m.label, m.unit, m.hl_diff, m.unit)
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
        let _ = writeln!(out, "{}", "-".repeat(94));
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
                (Some((pct, [lo, hi])), true) => format!("{pct:+.1}% ({lo:+.1}..{hi:+.1}%)"),
                (Some((pct, _)), false) => format!("{pct:+.1}% (no CI)"),
                (None, true) => {
                    format!("{:+.1} {} ({:+.1}..{:+.1})", m.hl_diff, m.unit, m.hl_diff_ci[0], m.hl_diff_ci[1])
                }
                (None, false) => format!("{:+.1} {} (no CI)", m.hl_diff, m.unit),
            };
            let verdict_str = match (m.verdict, m.runs_needed_per_side) {
                (MetricVerdict::Unclear, Some(need)) => format!("unclear (need ~{need}/side)"),
                (v, _) => v.as_str().to_owned(),
            };
            let name = format!("{} ({})", m.label, m.unit);
            let _ = writeln!(out, "{name:<24} {b_str:>14} {a_str:>14} {change_str:>26}  {verdict_str}");
        }
    }

    if report.facts.any_changed() {
        let _ = writeln!(out);
        let _ = writeln!(out, "Changed facts:");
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
