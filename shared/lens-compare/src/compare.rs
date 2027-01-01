// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Comparing two sets of `guesthouse-vm exec --lens --json` runs.

use crate::facts::{FactChanges, compare_facts};
use crate::format::build_summary_line;
use crate::run::{LensDepth, RunRecord, VramOrigin};
use crate::stats::{
    ALPHA, DriftFinding, HodgesLehmann, MIN_EQUIVALENCE_CI_LEVEL, SpreadSummary, detect_drift,
    estimate_runs_needed, hodges_lehmann, holm_adjust, mann_whitney_exact, summarize_spread,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub use crate::facts::{HotspotGrowth, SideFacts};
pub use crate::format::format_compare_text;

/// Default minimum practical change threshold (3%).
pub const DEFAULT_MIN_CHANGE_PCT: f64 = 3.0;

/// Options controlling a run comparison.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompareOptions {
    /// Relative change threshold in percent (e.g. `3.0` for +/-3%).
    pub min_change_pct: f64,
}

impl Default for CompareOptions {
    fn default() -> Self {
        Self { min_change_pct: DEFAULT_MIN_CHANGE_PCT }
    }
}

/// Metrics compared across runs whenever present on both sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricId {
    FrameP50Ms,
    FrameP95Ms,
    FrameMaxMs,
    Fps,
    SlowFramesPerMin,
    GpuFrameMs,
    BusiestThreadMs,
    PipelineWaitMs,
    PipelineBuildMs,
    PeakVramMb,
    DurationMs,
}

impl MetricId {
    pub const ALL: [Self; 11] = [
        Self::FrameP50Ms,
        Self::FrameP95Ms,
        Self::FrameMaxMs,
        Self::Fps,
        Self::SlowFramesPerMin,
        Self::GpuFrameMs,
        Self::BusiestThreadMs,
        Self::PipelineWaitMs,
        Self::PipelineBuildMs,
        Self::PeakVramMb,
        Self::DurationMs,
    ];

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::FrameP50Ms => "frame p50",
            Self::FrameP95Ms => "frame p95",
            Self::FrameMaxMs => "frame slowest",
            Self::Fps => "frames/s",
            Self::SlowFramesPerMin => "slow frames/min",
            Self::GpuFrameMs => "GPU ms/frame",
            Self::BusiestThreadMs => "busiest thread",
            Self::PipelineWaitMs => "pipeline wait",
            Self::PipelineBuildMs => "pipeline build",
            Self::PeakVramMb => "peak VRAM",
            Self::DurationMs => "duration",
        }
    }

    pub const fn unit(self) -> &'static str {
        match self {
            Self::FrameP50Ms
            | Self::FrameP95Ms
            | Self::FrameMaxMs
            | Self::GpuFrameMs
            | Self::BusiestThreadMs
            | Self::PipelineWaitMs
            | Self::PipelineBuildMs
            | Self::DurationMs => "ms",
            Self::Fps => "fps",
            Self::SlowFramesPerMin => "/min",
            Self::PeakVramMb => "MB",
        }
    }

    pub const fn lower_is_better(self) -> bool {
        !matches!(self, Self::Fps)
    }

    /// Absolute noise floor used only when the BEFORE median is 0.0 (so percentage change is undefined).
    pub const fn zero_baseline_min_abs(self) -> f64 {
        match self {
            Self::PeakVramMb => 1.0,
            Self::Fps => 0.5,
            Self::SlowFramesPerMin => 0.5,
            _ => 0.5,
        }
    }

    fn extract(self, run: &RunRecord) -> Option<f64> {
        match self {
            Self::FrameP50Ms => run.frame_p50_ms,
            Self::FrameP95Ms => run.frame_p95_ms,
            Self::FrameMaxMs => run.frame_max_ms,
            Self::Fps => run.fps,
            Self::SlowFramesPerMin => run.slow_frames_per_min,
            Self::GpuFrameMs => run.gpu_frame_ms,
            Self::BusiestThreadMs => run.busiest_thread_ms,
            Self::PipelineWaitMs => run.pipeline_wait_ms,
            Self::PipelineBuildMs => run.pipeline_build_ms,
            Self::PeakVramMb => run.peak_vram_mb,
            Self::DurationMs => run.duration_ms,
        }
    }
}

/// Verdict for a single numeric metric.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricVerdict {
    Slower,
    Faster,
    Same,
    Unclear,
}

impl MetricVerdict {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Slower => "slower",
            Self::Faster => "faster",
            Self::Same => "same",
            Self::Unclear => "unclear",
        }
    }
}

/// Overall comparison verdict determining the CLI exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompareVerdict {
    /// At least one metric became slower or a failure fact regressed (exit 1).
    Slower,
    /// Nothing regressed and at least one metric became faster (exit 0).
    Faster,
    /// Nothing regressed and primary metrics stayed within `+/-min_change` (exit 0).
    Same,
    /// Nothing provably regressed, but noise or too few runs prevent a decision (exit 2).
    Unclear,
}

impl CompareVerdict {
    pub const fn exit_code(self) -> u8 {
        match self {
            Self::Same | Self::Faster => 0,
            Self::Slower => 1,
            Self::Unclear => 2,
        }
    }
}

/// Summary statistics for one side of a metric comparison.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SideSummary {
    pub n: usize,
    pub median: f64,
    pub iqr: f64,
    pub mad: f64,
    pub min: f64,
    pub max: f64,
}

impl From<SpreadSummary> for SideSummary {
    fn from(s: SpreadSummary) -> Self {
        Self { n: s.n, median: s.median, iqr: s.iqr, mad: s.mad, min: s.min, max: s.max }
    }
}

/// Statistical comparison for one metric.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricComparison {
    pub metric: MetricId,
    pub label: String,
    pub unit: String,
    pub lower_is_better: bool,
    pub before: SideSummary,
    pub after: SideSummary,
    /// Exact Hodges-Lehmann shift `AFTER - BEFORE` in metric units.
    pub hl_diff: f64,
    pub hl_diff_ci: [f64; 2],
    /// Exact Hodges-Lehmann percentage change (`None` when baseline is 0 and shift is non-zero).
    pub pct_change: Option<f64>,
    pub pct_ci: Option<[f64; 2]>,
    /// Exact achieved confidence level of the Hodges-Lehmann interval (e.g. `0.968` for 5 vs 5).
    pub ci_level: f64,
    /// Exact two-sided Mann-Whitney U permutation p-value.
    pub p_value: f64,
    /// Holm step-down adjusted p-value across varying metrics.
    pub p_adjusted: f64,
    pub verdict: MetricVerdict,
    /// For `unclear` verdicts, estimated runs per side needed at the observed spread.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runs_needed_per_side: Option<usize>,
}

/// Kind of comparability warning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarningKind {
    DifferentProgram,
    DifferentLensDepth,
    DifferentHostLens,
    EventsLost,
    ColdStart,
    TimeDrift,
    PartialMetricCoverage,
}

/// Warning that the two sides may not be cleanly comparable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparabilityWarning {
    pub kind: WarningKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub side: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub files: Vec<String>,
    pub message: String,
}

/// Full structured report produced by [`compare_runs`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompareReport {
    pub schema_version: u32,
    pub verdict: CompareVerdict,
    pub exit_code: u8,
    pub summary: String,
    pub min_change_pct: f64,
    pub alpha: f64,
    pub before_runs: usize,
    pub after_runs: usize,
    pub before_files: Vec<String>,
    pub after_files: Vec<String>,
    pub active_metrics_tested: usize,
    pub metrics: Vec<MetricComparison>,
    pub facts: FactChanges,
    pub warnings: Vec<ComparabilityWarning>,
}

/// Compares `before` runs against `after` runs and produces a complete report.
pub fn compare_runs(before: &[RunRecord], after: &[RunRecord], opts: CompareOptions) -> CompareReport {
    let min_change_pct = if opts.min_change_pct.is_finite() && opts.min_change_pct >= 0.0 {
        opts.min_change_pct
    } else {
        DEFAULT_MIN_CHANGE_PCT
    };
    let min_change_frac = min_change_pct / 100.0;

    let mut warnings = collect_warnings(before, after, min_change_frac);

    // Extract metrics present on at least one run on both sides.
    struct RawMetric {
        id: MetricId,
        xs: Vec<f64>,
        ys: Vec<f64>,
        p_raw: f64,
        active: bool,
        hl: HodgesLehmann,
    }

    let mut raw_metrics = Vec::new();
    for id in MetricId::ALL {
        let xs: Vec<f64> = before.iter().filter_map(|r| id.extract(r)).collect();
        let ys: Vec<f64> = after.iter().filter_map(|r| id.extract(r)).collect();
        if xs.is_empty() || ys.is_empty() {
            continue;
        }
        if xs.len() < before.len() || ys.len() < after.len() {
            warnings.push(ComparabilityWarning {
                kind: WarningKind::PartialMetricCoverage,
                side: None,
                files: Vec::new(),
                message: format!(
                    "{} is only present in {}/{} BEFORE runs and {}/{} AFTER runs.",
                    id.display_name(),
                    xs.len(),
                    before.len(),
                    ys.len(),
                    after.len()
                ),
            });
        }
        let mw = mann_whitney_exact(&xs, &ys);
        let hl = hodges_lehmann(&xs, &ys);
        raw_metrics.push(RawMetric { id, xs, ys, p_raw: mw.p_value, active: !mw.pooled_constant, hl });
    }

    let p_raws: Vec<f64> = raw_metrics.iter().map(|m| m.p_raw).collect();
    let actives: Vec<bool> = raw_metrics.iter().map(|m| m.active).collect();
    let p_adjusted = holm_adjust(&p_raws, &actives);
    let active_count = actives.iter().filter(|&&a| a).count();

    let mut metrics = Vec::with_capacity(raw_metrics.len());
    for (idx, rm) in raw_metrics.into_iter().enumerate() {
        let p_adj = p_adjusted[idx];
        let b_sum = summarize_spread(&rm.xs);
        let a_sum = summarize_spread(&rm.ys);
        let verdict = judge_metric(rm.id, &rm.xs, &rm.ys, &rm.hl, p_adj, min_change_pct);
        let runs_needed_per_side = (verdict == MetricVerdict::Unclear).then(|| {
            estimate_runs_needed(
                &rm.xs,
                &rm.ys,
                &rm.hl,
                min_change_frac,
                rm.id.zero_baseline_min_abs(),
                active_count.max(1),
            )
        });
        metrics.push(MetricComparison {
            metric: rm.id,
            label: rm.id.display_name().to_owned(),
            unit: rm.id.unit().to_owned(),
            lower_is_better: rm.id.lower_is_better(),
            before: b_sum.into(),
            after: a_sum.into(),
            hl_diff: rm.hl.diff,
            hl_diff_ci: [rm.hl.diff_ci_low, rm.hl.diff_ci_high],
            pct_change: rm.hl.pct,
            pct_ci: rm.hl.pct_ci_low.zip(rm.hl.pct_ci_high).map(|(l, h)| [l, h]),
            ci_level: rm.hl.ci_level,
            p_value: rm.p_raw,
            p_adjusted: p_adj,
            verdict,
            runs_needed_per_side,
        });
    }

    let facts = compare_facts(before, after);
    let verdict = overall_verdict(&metrics, &facts);
    let summary = build_summary_line(verdict, &metrics, &facts, before.len(), after.len());

    CompareReport {
        schema_version: 1,
        verdict,
        exit_code: verdict.exit_code(),
        summary,
        min_change_pct,
        alpha: ALPHA,
        before_runs: before.len(),
        after_runs: after.len(),
        before_files: before.iter().map(|r| r.label.clone()).collect(),
        after_files: after.iter().map(|r| r.label.clone()).collect(),
        active_metrics_tested: active_count,
        metrics,
        facts,
        warnings,
    }
}

fn judge_metric(
    id: MetricId,
    xs: &[f64],
    ys: &[f64],
    hl: &HodgesLehmann,
    p_adj: f64,
    min_change_pct: f64,
) -> MetricVerdict {
    // One run on either side never declares slower, faster, or same.
    if xs.len() < 2 || ys.len() < 2 {
        return MetricVerdict::Unclear;
    }

    let min_abs = id.zero_baseline_min_abs();

    // Check practical + statistical difference (Holm-corrected exact Mann-Whitney + CI excludes 0).
    let ci_excludes_zero = hl.diff_ci_low > 0.0 || hl.diff_ci_high < 0.0;
    let meets_min_change = match hl.pct {
        Some(pct) => pct.abs() >= min_change_pct,
        None => hl.diff.abs() >= min_abs,
    };

    if p_adj <= ALPHA && ci_excludes_zero && meets_min_change {
        let increased = hl.diff > 0.0;
        let is_slower = if id.lower_is_better() { increased } else { !increased };
        return if is_slower { MetricVerdict::Slower } else { MetricVerdict::Faster };
    }

    // Check equivalence (`same`): exact CI with coverage >= 90% (TOST at alpha = 0.05) lies inside +/-min_change.
    if hl.ci_level + 1e-12 >= MIN_EQUIVALENCE_CI_LEVEL {
        let within_bounds = match (hl.pct_ci_low, hl.pct_ci_high) {
            (Some(lo), Some(hi)) => lo >= -min_change_pct - 1e-12 && hi <= min_change_pct + 1e-12,
            _ => hl.diff_ci_low >= -min_abs - 1e-12 && hl.diff_ci_high <= min_abs + 1e-12,
        };
        if within_bounds {
            return MetricVerdict::Same;
        }
    }

    MetricVerdict::Unclear
}

fn overall_verdict(metrics: &[MetricComparison], facts: &FactChanges) -> CompareVerdict {
    if metrics.iter().any(|m| m.verdict == MetricVerdict::Slower) || facts.any_worse() {
        return CompareVerdict::Slower;
    }
    if metrics.iter().any(|m| m.verdict == MetricVerdict::Faster) {
        return CompareVerdict::Faster;
    }
    if metrics.is_empty() {
        return CompareVerdict::Unclear;
    }
    // Check primary metric (`frame_p50_ms` when rendering, else `duration_ms`).
    let primary = metrics
        .iter()
        .find(|m| m.metric == MetricId::FrameP50Ms)
        .or_else(|| metrics.iter().find(|m| m.metric == MetricId::DurationMs))
        .or_else(|| metrics.first());
    match primary.map(|m| m.verdict) {
        Some(MetricVerdict::Same) => CompareVerdict::Same,
        _ => CompareVerdict::Unclear,
    }
}

fn collect_warnings(
    before: &[RunRecord],
    after: &[RunRecord],
    min_change_frac: f64,
) -> Vec<ComparabilityWarning> {
    let mut warnings = Vec::new();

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

    // 3. Host Lens (`lens-events on`) mismatch (changes VRAM source between host_metal and guest).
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

    // 4. Lost or dropped events.
    for (side_name, runs) in [("BEFORE", before), ("AFTER", after)] {
        let affected: Vec<(&str, u64)> = runs
            .iter()
            .filter(|r| r.events_dropped > 0)
            .map(|r| (r.label.as_str(), r.events_dropped))
            .collect();
        if !affected.is_empty() {
            let total_dropped: u64 = affected.iter().map(|(_, n)| *n).sum();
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

    // 5. Cold start and time drift within each side (never silently dropped).
    for (side_name, runs) in [("BEFORE", before), ("AFTER", after)] {
        check_side_drift(side_name, runs, min_change_frac, &mut warnings);
    }

    warnings
}

fn check_side_drift(
    side_name: &str,
    runs: &[RunRecord],
    min_change_frac: f64,
    warnings: &mut Vec<ComparabilityWarning>,
) {
    if runs.len() < 3 {
        return;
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
        let mut vals = Vec::with_capacity(runs.len());
        let mut labels = Vec::with_capacity(runs.len());
        for run in runs {
            if let Some(v) = metric.extract(run) {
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
