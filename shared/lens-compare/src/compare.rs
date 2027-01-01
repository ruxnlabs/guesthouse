// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Comparing two sets of `guesthouse-vm exec --lens --json` runs.

use crate::facts::{FactChanges, compare_facts};
use crate::format::build_summary_line;
use crate::run::{LensDepth, RunRecord, VramOrigin};
use crate::stats::{
    ALPHA, DriftFinding, HodgesLehmann, MIN_EQUIVALENCE_CI_LEVEL, MIN_HOLM_ALL_RUNS, MIN_PRIMARY_RUNS,
    SpreadSummary, can_reject_individually, detect_drift, estimate_runs_needed, hodges_lehmann, holm_adjust,
    mann_whitney_exact, summarize_spread,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub use crate::facts::{FactRegression, HotspotGrowth, SideFacts};
pub use crate::format::format_compare_text;

/// Default minimum practical change threshold (3%).
pub const DEFAULT_MIN_CHANGE_PCT: f64 = 3.0;
const NOT_JUDGED_NEEDS_SIX: &str = "needs 6 runs a side";

/// Errors returned when a run comparison cannot be performed validly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompareError {
    DuplicateRun { first_label: String, second_label: String, run_id: String, guest_start_ns: u64 },
}

impl fmt::Display for CompareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateRun { first_label, second_label, run_id, guest_start_ns } => write!(
                f,
                "duplicate run: `{first_label}` and `{second_label}` share run_id `{run_id}` and guest_start_ns {guest_start_ns}"
            ),
        }
    }
}

impl std::error::Error for CompareError {}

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

    fn extract(self, run: &RunRecord, use_frame_times_basis: bool) -> Option<f64> {
        match self {
            Self::FrameP50Ms => run.frame_p50_ms,
            Self::FrameP95Ms => run.frame_p95_ms,
            Self::FrameMaxMs => run.frame_max_ms,
            Self::Fps => {
                if use_frame_times_basis {
                    run.frame_times_fps.or(run.fps)
                } else if let (Some(count), Some(dur_s)) =
                    (run.frame_count.filter(|&c| c > 0), run.run_duration_s)
                {
                    Some(count as f64 / dur_s)
                } else if !run.fps_from_frame_times {
                    run.fps
                } else {
                    None
                }
            }
            Self::SlowFramesPerMin => {
                let span_s = if use_frame_times_basis { run.frame_times_span_s } else { run.run_duration_s };
                match (run.frame_count, run.spikes, span_s) {
                    (Some(c), Some(s), Some(sp)) if c > 0 && sp > 0.0 => Some(s as f64 / (sp / 60.0)),
                    _ => (!use_frame_times_basis && !run.fps_from_frame_times)
                        .then_some(run.slow_frames_per_min)
                        .flatten(),
                }
            }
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
    NotJudged,
}

impl MetricVerdict {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Slower => "slower",
            Self::Faster => "faster",
            Self::Same => "same",
            Self::Unclear => "unclear",
            Self::NotJudged => "not judged",
        }
    }
}

/// Statistical testing family determined beforehand by `min(before_runs, after_runs)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FamilyPolicy {
    /// Fewer than 4 runs on the smaller side: all metrics stay `unclear`.
    BelowMinimum,
    /// 4 or 5 runs on the smaller side: only the primary metric (`frame_p50_ms` or `duration_ms`)
    /// is tested alone at `alpha = 0.05`; other metrics are reported descriptively as `not_judged`.
    PrimaryOnly,
    /// 6 or more runs on the smaller side: Holm step-down across all eligible metrics.
    HolmAll,
}

/// Whether an exit-1 regression came from numeric performance metrics or hard failure facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorseBy {
    Metrics,
    Facts,
}

/// Overall comparison verdict determining the CLI exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompareVerdict {
    /// At least one judged metric became slower or a hard failure fact regressed (exit 1).
    Slower,
    /// Nothing regressed, all judged metrics resolved, nothing is missing, and at least one is faster (exit 0).
    Faster,
    /// Nothing regressed, every judged metric is `same`, and nothing is missing on one side (exit 0).
    Same,
    /// Nothing provably regressed, but open judged metrics, missing metrics, or too few runs remain (exit 2).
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

/// Metric present on only one side of the comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingMetric {
    pub metric: MetricId,
    pub label: String,
    pub present_on: String,
    pub present_runs: usize,
    pub total_runs: usize,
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
    /// Achieved confidence level of the Hodges-Lehmann interval.
    pub ci_level: f64,
    /// Exact two-sided Mann-Whitney U permutation p-value (or normal approx when `approximate`).
    pub p_value: f64,
    /// Holm step-down adjusted p-value (`None` when `verdict == not_judged`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p_adjusted: Option<f64>,
    pub verdict: MetricVerdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_judged_reason: Option<String>,
    /// For `unclear` verdicts, estimated runs per side needed at the observed spread.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runs_needed_per_side: Option<usize>,
    /// `true` when `m + n > 60` and large-sample normal approximation was used.
    pub approximate: bool,
}

/// Kind of comparability warning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarningKind {
    BlockedRunOrder,
    DifferentProgram,
    DifferentLensDepth,
    DifferentHostLens,
    MixedTimeBasis,
    PartialFrameTimes,
    EventsLost,
    IncompleteCapture,
    ColdStart,
    TimeDrift,
    MissingMetric,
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

/// Full structured report produced by [`try_compare_runs`] / [`compare_runs`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompareReport {
    pub schema_version: u32,
    pub verdict: CompareVerdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worse_by: Option<WorseBy>,
    pub exit_code: u8,
    pub summary: String,
    pub family_policy: FamilyPolicy,
    pub min_change_pct: f64,
    pub alpha: f64,
    pub before_runs: usize,
    pub after_runs: usize,
    pub before_files: Vec<String>,
    pub after_files: Vec<String>,
    pub active_metrics_tested: usize,
    pub metrics: Vec<MetricComparison>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub missing_metrics: Vec<MissingMetric>,
    pub facts: FactChanges,
    pub warnings: Vec<ComparabilityWarning>,
}

/// Validates run uniqueness (`run_id` + `guest_start_ns`) and compares `before` against `after`.
pub fn try_compare_runs(
    before: &[RunRecord],
    after: &[RunRecord],
    opts: CompareOptions,
) -> Result<CompareReport, CompareError> {
    let mut seen: BTreeMap<(&str, u64), &str> = BTreeMap::new();
    for run in before.iter().chain(after.iter()) {
        if let (Some(run_id), Some(ts)) = (run.run_id.as_deref(), run.guest_start_ns)
            && let Some(prev) = seen.insert((run_id, ts), run.label.as_str())
        {
            return Err(CompareError::DuplicateRun {
                first_label: prev.to_owned(),
                second_label: run.label.clone(),
                run_id: run_id.to_owned(),
                guest_start_ns: ts,
            });
        }
    }
    Ok(compare_runs(before, after, opts))
}

/// Compares `before` runs against `after` runs and produces a complete report.
pub fn compare_runs(before: &[RunRecord], after: &[RunRecord], opts: CompareOptions) -> CompareReport {
    let min_change_pct = if opts.min_change_pct.is_finite() && opts.min_change_pct >= 0.0 {
        opts.min_change_pct
    } else {
        DEFAULT_MIN_CHANGE_PCT
    };
    let min_change_frac = min_change_pct / 100.0;

    // Choose one common time basis across all rendering runs on both sides so FPS and
    // slow-frames/min always share the same numerator and denominator on BEFORE and AFTER.
    let rendering_runs: Vec<&RunRecord> =
        before.iter().chain(after.iter()).filter(|r| r.has_rendering_frames()).collect();
    let with_ft_count = rendering_runs.iter().filter(|r| r.frame_times_span_s.is_some()).count();
    let use_frame_times_basis = !rendering_runs.is_empty() && with_ft_count == rendering_runs.len();

    let mut warnings = collect_warnings(before, after, min_change_frac, use_frame_times_basis);

    if !rendering_runs.is_empty() && with_ft_count > 0 && !use_frame_times_basis {
        warnings.push(ComparabilityWarning {
            kind: WarningKind::MixedTimeBasis,
            side: None,
            files: Vec::new(),
            message: format!(
                "Only {with_ft_count}/{} rendering runs have full-coverage frame.times/frame.way; using total duration_ms as a common basis for FPS and slow frames/min on both sides.",
                rendering_runs.len()
            ),
        });
    }

    let min_n = before.len().min(after.len());
    let family_policy = if min_n < MIN_PRIMARY_RUNS {
        FamilyPolicy::BelowMinimum
    } else if min_n < MIN_HOLM_ALL_RUNS {
        FamilyPolicy::PrimaryOnly
    } else {
        FamilyPolicy::HolmAll
    };
    let any_p50 =
        before.iter().any(|r| r.frame_p50_ms.is_some()) || after.iter().any(|r| r.frame_p50_ms.is_some());
    let primary_metric = if any_p50 {
        MetricId::FrameP50Ms
    } else if before.iter().any(|r| r.duration_ms.is_some()) || after.iter().any(|r| r.duration_ms.is_some())
    {
        MetricId::DurationMs
    } else {
        MetricId::Fps
    };

    struct RawMetric {
        id: MetricId,
        xs: Vec<f64>,
        ys: Vec<f64>,
        p_raw: f64,
        pooled_constant: bool,
        approximate: bool,
        hl: HodgesLehmann,
        judged: bool,
        holm_eligible: bool,
    }

    let mut raw_metrics = Vec::new();
    let mut missing_metrics = Vec::new();

    for id in MetricId::ALL {
        let xs: Vec<f64> = before.iter().filter_map(|r| id.extract(r, use_frame_times_basis)).collect();
        let ys: Vec<f64> = after.iter().filter_map(|r| id.extract(r, use_frame_times_basis)).collect();
        if xs.is_empty() && ys.is_empty() {
            continue;
        }
        if xs.is_empty() || ys.is_empty() {
            let (present_on, missing_on, present_runs, total_runs) = if !xs.is_empty() {
                ("before", "AFTER", xs.len(), before.len())
            } else {
                ("after", "BEFORE", ys.len(), after.len())
            };
            missing_metrics.push(MissingMetric {
                metric: id,
                label: id.display_name().to_owned(),
                present_on: present_on.to_owned(),
                present_runs,
                total_runs,
            });
            warnings.push(ComparabilityWarning {
                kind: WarningKind::MissingMetric,
                side: Some(missing_on.to_ascii_lowercase()),
                files: Vec::new(),
                message: format!(
                    "{} is present on {} ({present_runs}/{total_runs} runs) but missing on {missing_on}.",
                    id.display_name(),
                    present_on.to_ascii_uppercase()
                ),
            });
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
        let metric_min_n = xs.len().min(ys.len());
        let rejectable =
            metric_min_n >= MIN_PRIMARY_RUNS && can_reject_individually(xs.len(), ys.len(), ALPHA);
        let (judged, holm_eligible) = match family_policy {
            FamilyPolicy::BelowMinimum => (true, false),
            FamilyPolicy::PrimaryOnly => {
                let is_primary = id == primary_metric;
                (is_primary, is_primary && !mw.pooled_constant && rejectable)
            }
            FamilyPolicy::HolmAll => (true, !mw.pooled_constant && rejectable),
        };
        raw_metrics.push(RawMetric {
            id,
            xs,
            ys,
            p_raw: mw.p_value,
            pooled_constant: mw.pooled_constant,
            approximate: mw.approximate || hl.approximate,
            hl,
            judged,
            holm_eligible,
        });
    }

    let p_raws: Vec<f64> = raw_metrics.iter().map(|m| m.p_raw).collect();
    let actives: Vec<bool> = raw_metrics.iter().map(|m| m.holm_eligible).collect();
    let p_adjusted_vec = holm_adjust(&p_raws, &actives);
    let active_count = actives.iter().filter(|&&a| a).count();

    let mut metrics = Vec::with_capacity(raw_metrics.len());
    for (idx, rm) in raw_metrics.into_iter().enumerate() {
        let b_sum = summarize_spread(&rm.xs);
        let a_sum = summarize_spread(&rm.ys);

        let (verdict, p_adjusted, not_judged_reason, runs_needed_per_side) = if !rm.judged {
            (MetricVerdict::NotJudged, None, Some(NOT_JUDGED_NEEDS_SIX.to_owned()), None)
        } else {
            let p_adj = if rm.holm_eligible {
                p_adjusted_vec[idx]
            } else if rm.pooled_constant {
                1.0
            } else {
                rm.p_raw
            };
            let v = judge_metric(rm.id, &rm.xs, &rm.ys, &rm.hl, p_adj, min_change_pct, family_policy);
            let need = (v == MetricVerdict::Unclear).then(|| {
                let denom = match family_policy {
                    FamilyPolicy::BelowMinimum | FamilyPolicy::PrimaryOnly => 1,
                    FamilyPolicy::HolmAll => active_count.max(1),
                };
                estimate_runs_needed(&rm.xs, &rm.ys, &rm.hl, min_change_frac, denom)
            });
            (v, Some(p_adj), None, need)
        };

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
            p_adjusted,
            verdict,
            not_judged_reason,
            runs_needed_per_side,
            approximate: rm.approximate,
        });
    }

    let facts = compare_facts(before, after);
    let (verdict, worse_by) = overall_verdict(&metrics, &missing_metrics, &facts, family_policy);
    let summary = build_summary_line(
        verdict,
        worse_by,
        family_policy,
        &metrics,
        &missing_metrics,
        &facts,
        before.len(),
        after.len(),
    );

    CompareReport {
        schema_version: 1,
        verdict,
        worse_by,
        exit_code: verdict.exit_code(),
        summary,
        family_policy,
        min_change_pct,
        alpha: ALPHA,
        before_runs: before.len(),
        after_runs: after.len(),
        before_files: before.iter().map(|r| r.label.clone()).collect(),
        after_files: after.iter().map(|r| r.label.clone()).collect(),
        active_metrics_tested: active_count,
        metrics,
        missing_metrics,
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
    family_policy: FamilyPolicy,
) -> MetricVerdict {
    if family_policy == FamilyPolicy::BelowMinimum
        || xs.len() < MIN_PRIMARY_RUNS
        || ys.len() < MIN_PRIMARY_RUNS
    {
        return MetricVerdict::Unclear;
    }

    let eps = 1e-9 * min_change_pct.max(1.0);
    let ci_excludes_zero = hl.excludes_zero();
    let meets_min_change = match hl.pct {
        Some(pct) => pct.abs() >= min_change_pct - eps,
        // Zero baseline with non-zero shift is infinite relative change, exceeding any finite %.
        None => hl.diff.abs() > 0.0,
    };

    if p_adj <= ALPHA + 1e-15 && ci_excludes_zero && meets_min_change {
        let increased = hl.diff > 0.0;
        let is_slower = if id.lower_is_better() { increased } else { !increased };
        return if is_slower { MetricVerdict::Slower } else { MetricVerdict::Faster };
    }

    // Strict equivalence containment inside `(-min_change_pct, +min_change_pct)` with minimum runs
    // on both sides and exact CI coverage >= 90%.
    if min_change_pct > 0.0
        && hl.ci_level + 1e-12 >= MIN_EQUIVALENCE_CI_LEVEL
        && hl.strictly_within_pct(min_change_pct)
    {
        return MetricVerdict::Same;
    }

    MetricVerdict::Unclear
}

fn overall_verdict(
    metrics: &[MetricComparison],
    missing_metrics: &[MissingMetric],
    facts: &FactChanges,
    family_policy: FamilyPolicy,
) -> (CompareVerdict, Option<WorseBy>) {
    if metrics.iter().any(|m| m.verdict == MetricVerdict::Slower) {
        return (CompareVerdict::Slower, Some(WorseBy::Metrics));
    }
    if facts.any_worse() {
        return (CompareVerdict::Slower, Some(WorseBy::Facts));
    }
    if family_policy == FamilyPolicy::BelowMinimum {
        return (CompareVerdict::Unclear, None);
    }

    let judged: Vec<&MetricComparison> =
        metrics.iter().filter(|m| m.verdict != MetricVerdict::NotJudged).collect();
    if judged.is_empty() || !missing_metrics.is_empty() {
        return (CompareVerdict::Unclear, None);
    }
    if judged.iter().any(|m| m.verdict == MetricVerdict::Unclear) {
        return (CompareVerdict::Unclear, None);
    }
    if judged.iter().any(|m| m.verdict == MetricVerdict::Faster) {
        return (CompareVerdict::Faster, None);
    }
    if judged.iter().all(|m| m.verdict == MetricVerdict::Same) {
        return (CompareVerdict::Same, None);
    }
    (CompareVerdict::Unclear, None)
}

fn collect_warnings(
    before: &[RunRecord],
    after: &[RunRecord],
    min_change_frac: f64,
    use_frame_times_basis: bool,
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

    // 5. Lost or dropped events (saturating accumulation).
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

    // 6. Incomplete capture (`lens.status` has `complete: false`).
    for (side_name, runs) in [("BEFORE", before), ("AFTER", after)] {
        let inc: Vec<&RunRecord> = runs.iter().filter(|r| r.status_incomplete).collect();
        if !inc.is_empty() {
            let files: Vec<String> = inc.iter().map(|r| r.label.clone()).collect();
            let mut notes = BTreeSet::new();
            for r in &inc {
                for n in &r.status_notes {
                    notes.insert(n.as_str());
                }
            }
            let suffix = if notes.is_empty() {
                String::new()
            } else {
                format!(" ({})", notes.into_iter().collect::<Vec<_>>().join("; "))
            };
            warnings.push(ComparabilityWarning {
                kind: WarningKind::IncompleteCapture,
                side: Some(side_name.to_ascii_lowercase()),
                files,
                message: format!(
                    "{side_name} has lens.status complete=false on {}/{} runs{suffix}.",
                    inc.len(),
                    runs.len()
                ),
            });
        }
    }

    // 7. Cold start and monotonic time drift within each side (never silently dropped).
    for (side_name, runs) in [("BEFORE", before), ("AFTER", after)] {
        check_side_drift(side_name, runs, min_change_frac, use_frame_times_basis, &mut warnings);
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
    use_frame_times_basis: bool,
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
            if let Some(v) = metric.extract(run, use_frame_times_basis) {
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
