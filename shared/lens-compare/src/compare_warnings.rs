// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Comparability warnings collected for a pair of run sets.

use crate::compare::{ComparabilityWarning, MetricBasis, MetricId, WarningKind};
use crate::run::{LensDepth, MIN_GPU_COVERAGE_PCT, RunRecord, VramOrigin};
use crate::stats::{DriftFinding, detect_drift};
use std::collections::BTreeSet;

pub(crate) fn collect_warnings(
    before: &[RunRecord],
    after: &[RunRecord],
    min_change_frac: f64,
    basis: MetricBasis,
) -> Vec<ComparabilityWarning> {
    let mut warnings = Vec::new();

    // 0. Blocked run order warning FIRST so it appears in the first lines of output.
    if let Some(w) = check_blocked_run_order(before, after) {
        warnings.push(w);
    }

    // 1. Different programs (within a side or between sides).
    let progs_of = |runs: &[RunRecord]| -> BTreeSet<String> {
        runs.iter().filter_map(|r| r.program.as_ref().map(|p| p.to_ascii_lowercase())).collect()
    };
    let display_progs = |runs: &[RunRecord]| -> Vec<String> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for r in runs {
            if let Some(p) = &r.program
                && seen.insert(p.to_ascii_lowercase())
            {
                out.push(p.clone());
            }
        }
        out
    };
    let b_progs = progs_of(before);
    let a_progs = progs_of(after);
    if b_progs.len() > 1 {
        warnings.push(ComparabilityWarning {
            kind: WarningKind::DifferentProgram,
            side: Some("before".into()),
            files: Vec::new(),
            message: format!("BEFORE mixes multiple programs: {}.", display_progs(before).join(", ")),
        });
    }
    if a_progs.len() > 1 {
        warnings.push(ComparabilityWarning {
            kind: WarningKind::DifferentProgram,
            side: Some("after".into()),
            files: Vec::new(),
            message: format!("AFTER mixes multiple programs: {}.", display_progs(after).join(", ")),
        });
    }
    if !b_progs.is_empty() && !a_progs.is_empty() && b_progs != a_progs {
        warnings.push(ComparabilityWarning {
            kind: WarningKind::DifferentProgram,
            side: None,
            files: Vec::new(),
            message: format!(
                "Different programs compared: BEFORE ran {}, AFTER ran {}.",
                display_progs(before).join(", "),
                display_progs(after).join(", ")
            ),
        });
    }

    // 2. Different Lens depth (none / light / deep).
    let depths_of = |runs: &[RunRecord]| -> BTreeSet<LensDepth> { runs.iter().map(|r| r.depth).collect() };
    let fmt_depths = |set: &BTreeSet<LensDepth>| -> String {
        set.iter().map(|d| d.as_str()).collect::<Vec<_>>().join(", ")
    };
    let b_depths = depths_of(before);
    let a_depths = depths_of(after);
    if b_depths != a_depths || b_depths.len() > 1 || a_depths.len() > 1 {
        warnings.push(ComparabilityWarning {
            kind: WarningKind::DifferentLensDepth,
            side: None,
            files: Vec::new(),
            message: format!(
                "Different Lens depths: BEFORE has [{}], AFTER has [{}] (deep capture adds overhead).",
                fmt_depths(&b_depths),
                fmt_depths(&a_depths)
            ),
        });
    }

    // 3. Host Lens (`lens-events on`) mismatch.
    let b_host = before.iter().any(|r| r.has_host_lens);
    let a_host = after.iter().any(|r| r.has_host_lens);
    let b_vram_origins: BTreeSet<VramOrigin> = before.iter().filter_map(|r| r.vram_origin).collect();
    let a_vram_origins: BTreeSet<VramOrigin> = after.iter().filter_map(|r| r.vram_origin).collect();
    if b_host != a_host
        || (!b_vram_origins.is_empty() && !a_vram_origins.is_empty() && b_vram_origins != a_vram_origins)
    {
        warnings.push(ComparabilityWarning {
            kind: WarningKind::DifferentHostLens,
            side: None,
            files: Vec::new(),
            message: "Host Lens events (`lens-events on`) are present on only one side; host GPU and VRAM numbers are not comparable.".into(),
        });
    }

    // 4. Partial or invalid `frame.times` / `frame.way`.
    for (side_name, runs) in [("BEFORE", before), ("AFTER", after)] {
        let rejected: Vec<(&str, &str)> = runs
            .iter()
            .filter_map(|r| r.frame_times_rejected_reason.as_deref().map(|reason| (r.label.as_str(), reason)))
            .collect();
        if !rejected.is_empty() {
            let files: Vec<String> = rejected.iter().map(|(f, _)| (*f).to_owned()).collect();
            let detail: Vec<String> = rejected.iter().map(|(f, r)| format!("{f} ({r})")).collect();
            warnings.push(ComparabilityWarning {
                kind: WarningKind::PartialFrameTimes,
                side: Some(side_name.to_ascii_lowercase()),
                files,
                message: format!(
                    "{side_name} could not use frame.times/frame.way on: {}.",
                    detail.join(", ")
                ),
            });
        }
    }

    // 5. Excluded GPU values due to `gpu.frames` `covered_pct < 95%`.
    for (side_name, runs) in [("BEFORE", before), ("AFTER", after)] {
        let low: Vec<&RunRecord> = runs.iter().filter(|r| r.gpu_excluded_low_coverage).collect();
        if !low.is_empty() {
            let files: Vec<String> = low.iter().map(|r| r.label.clone()).collect();
            let detail: Vec<String> = low
                .iter()
                .map(|r| {
                    let pct = r.gpu_coverage_pct.unwrap_or(0.0);
                    match r.gpu_incomplete_reason.as_deref() {
                        Some(why) => format!("{} ({pct:.0}%, {why})", r.label),
                        None => format!("{} ({pct:.0}%)", r.label),
                    }
                })
                .collect();
            warnings.push(ComparabilityWarning {
                kind: WarningKind::LowGpuCoverage,
                side: Some(side_name.to_ascii_lowercase()),
                files,
                message: format!(
                    "{side_name} excluded GPU values on {}/{} runs with gpu.frames covered_pct < {MIN_GPU_COVERAGE_PCT:.0}% ({}).",
                    low.len(),
                    runs.len(),
                    detail.join(", ")
                ),
            });
        }
    }

    // 6. Estimated GPU start times (`starts_estimated > 0`) on compared runs.
    for (side_name, runs) in [("BEFORE", before), ("AFTER", after)] {
        let est: Vec<&RunRecord> = runs
            .iter()
            .filter(|r| {
                !r.gpu_excluded_low_coverage
                    && r.gpu_starts_estimated > 0
                    && (r.gpu_frame_ms.is_some() || r.bound.is_some())
            })
            .collect();
        if !est.is_empty() {
            let files: Vec<String> = est.iter().map(|r| r.label.clone()).collect();
            let detail: Vec<String> =
                est.iter().map(|r| format!("{} ({} commits)", r.label, r.gpu_starts_estimated)).collect();
            warnings.push(ComparabilityWarning {
                kind: WarningKind::EstimatedGpuStarts,
                side: Some(side_name.to_ascii_lowercase()),
                files,
                message: format!(
                    "{side_name} has estimated GPU start times on {}/{} runs ({}); GPU ms/frame and bound include reconstructed starts.",
                    est.len(),
                    runs.len(),
                    detail.join(", ")
                ),
            });
        }
    }

    // 7. Lost or dropped events (saturating accumulation).
    for (side_name, runs) in [("BEFORE", before), ("AFTER", after)] {
        let affected: Vec<(&str, u64)> = runs
            .iter()
            .filter(|r| r.events_dropped > 0)
            .map(|r| (r.label.as_str(), r.events_dropped))
            .collect();
        if !affected.is_empty() {
            let total_dropped = affected.iter().fold(0u64, |acc, &(_, n)| acc.saturating_add(n));
            let files: Vec<String> = affected.iter().map(|(f, _)| (*f).to_owned()).collect();
            let detail: Vec<String> = affected.iter().map(|(f, n)| format!("{f} ({n})")).collect();
            warnings.push(ComparabilityWarning {
                kind: WarningKind::EventsLost,
                side: Some(side_name.to_ascii_lowercase()),
                files,
                message: format!(
                    "{side_name} lost {total_dropped} Lens events ({}); timings and hotspots may cover only part of the run.",
                    detail.join(", ")
                ),
            });
        }
    }

    // 8. Incomplete capture (any `lens.status` reports `complete: false` with a real gap or clock mismatch).
    for (side_name, runs) in [("BEFORE", before), ("AFTER", after)] {
        let inc: Vec<&RunRecord> = runs.iter().filter(|r| r.status_incomplete).collect();
        if !inc.is_empty() {
            let files: Vec<String> = inc.iter().map(|r| r.label.clone()).collect();
            let mut notes = Vec::new();
            for r in &inc {
                for n in &r.status_notes {
                    if !notes.contains(&n.as_str()) {
                        notes.push(n.as_str());
                    }
                }
            }
            let suffix = if notes.is_empty() { String::new() } else { format!(" ({})", notes.join("; ")) };
            warnings.push(ComparabilityWarning {
                kind: WarningKind::IncompleteCapture,
                side: Some(side_name.to_ascii_lowercase()),
                files,
                message: format!(
                    "{side_name} has incomplete Lens capture on {}/{} runs{suffix}.",
                    inc.len(),
                    runs.len()
                ),
            });
        }
    }

    // 9. Differing `slow_frame_ms` thresholds across rendering runs.
    let thresholds: Vec<f64> = before
        .iter()
        .chain(after.iter())
        .filter(|r| r.has_rendering_frames())
        .filter_map(|r| r.slow_frame_ms)
        .collect();
    if let (Some(&lo), Some(&hi)) =
        (thresholds.iter().min_by(|a, b| a.total_cmp(b)), thresholds.iter().max_by(|a, b| a.total_cmp(b)))
        && (hi - lo) > 0.05
    {
        warnings.push(ComparabilityWarning {
            kind: WarningKind::MixedTimeBasis,
            side: None,
            files: Vec::new(),
            message: format!(
                "Runs used different slow_frame_ms thresholds ({lo:.1} ms vs {hi:.1} ms); slow frames/min counts are not on the same definition."
            ),
        });
    }

    // 10. Cold start and monotonic time drift within each side (never silently dropped).
    for (side_name, runs) in [("BEFORE", before), ("AFTER", after)] {
        check_side_drift(side_name, runs, min_change_frac, basis, &mut warnings);
    }

    warnings
}

fn check_blocked_run_order(before: &[RunRecord], after: &[RunRecord]) -> Option<ComparabilityWarning> {
    if before.len() + after.len() < 3 || before.is_empty() || after.is_empty() {
        return None;
    }
    let b_ts: Vec<u64> = before.iter().filter_map(|r| r.guest_start_ns).collect();
    let a_ts: Vec<u64> = after.iter().filter_map(|r| r.guest_start_ns).collect();
    if b_ts.len() != before.len() || a_ts.len() != after.len() {
        return None;
    }
    let b_min = *b_ts.iter().min()?;
    let b_max = *b_ts.iter().max()?;
    let a_min = *a_ts.iter().min()?;
    let a_max = *a_ts.iter().max()?;
    if b_max < a_min {
        Some(ComparabilityWarning {
            kind: WarningKind::BlockedRunOrder,
            side: None,
            files: Vec::new(),
            message: "All BEFORE runs ran before all AFTER runs; machine drift (heat, caches, other load) looks the same as a change. Run them in turn instead (A B B A ...) after warm-up runs.".into(),
        })
    } else if a_max < b_min {
        Some(ComparabilityWarning {
            kind: WarningKind::BlockedRunOrder,
            side: None,
            files: Vec::new(),
            message: "All AFTER runs ran before all BEFORE runs; machine drift (heat, caches, other load) looks the same as a change. Run them in turn instead (A B B A ...) after warm-up runs.".into(),
        })
    } else {
        None
    }
}

fn check_side_drift(
    side_name: &str,
    runs: &[RunRecord],
    min_change_frac: f64,
    basis: MetricBasis,
    warnings: &mut Vec<ComparabilityWarning>,
) {
    if runs.len() < 3 {
        return;
    }
    // Order by `guest_start_ns` when every run on this side has a timestamp.
    let mut ordered: Vec<&RunRecord> = runs.iter().collect();
    if ordered.iter().all(|r| r.guest_start_ns.is_some()) {
        ordered.sort_by_key(|r| r.guest_start_ns.unwrap_or(0));
    }

    let checks: &[(MetricId, bool)] = &[
        (MetricId::FrameP50Ms, false),
        (MetricId::DurationMs, false),
        (MetricId::FrameP95Ms, false),
        (MetricId::GpuFrameMs, false),
        (MetricId::PipelineWaitMs, true),
        (MetricId::PipelineBuildMs, true),
    ];

    let mut reported_cold = false;
    let mut reported_drift = false;

    for &(metric, is_pipeline_cache) in checks {
        let mut vals = Vec::with_capacity(ordered.len());
        let mut labels = Vec::with_capacity(ordered.len());
        for run in &ordered {
            if let Some(v) = metric.extract(run, basis) {
                vals.push(v);
                labels.push(run.label.clone());
            }
        }
        if vals.len() < 3 {
            continue;
        }
        if let Some(finding) =
            detect_drift(&vals, metric.lower_is_better(), min_change_frac, is_pipeline_cache)
        {
            match finding {
                DriftFinding::ColdStart { first_value, rest_median, excess_pct } if !reported_cold => {
                    reported_cold = true;
                    let first_file = labels[0].clone();
                    warnings.push(ComparabilityWarning {
                        kind: WarningKind::ColdStart,
                        side: Some(side_name.to_ascii_lowercase()),
                        files: vec![first_file.clone()],
                        message: format!(
                            "{side_name} looks like a cold start on `{first_file}` ({}: {:.1} {} vs rest median {:.1} {}, +{:.0} %); kept in statistics.",
                            metric.display_name(),
                            first_value,
                            metric.unit(),
                            rest_median,
                            metric.unit(),
                            excess_pct
                        ),
                    });
                }
                DriftFinding::MonotonicDrift { spearman_rho, getting_slower, change_pct }
                    if !reported_drift =>
                {
                    reported_drift = true;
                    let dir = if getting_slower { "slows down" } else { "speeds up" };
                    warnings.push(ComparabilityWarning {
                        kind: WarningKind::TimeDrift,
                        side: Some(side_name.to_ascii_lowercase()),
                        files: labels,
                        message: format!(
                            "{side_name} drifts in time ({} {dir} across runs by {:.1} %, rho = {:.2}); kept in statistics.",
                            metric.display_name(),
                            change_pct,
                            spearman_rho
                        ),
                    });
                }
                _ => {}
            }
        }
    }
}
