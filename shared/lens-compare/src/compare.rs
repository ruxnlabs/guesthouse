// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Comparing two sets of `guesthouse-vm exec --lens --json` runs.

use crate::compare_warnings::collect_warnings;
use crate::facts::{FactChanges, compare_facts};
use crate::format::build_summary_line;
use crate::run::RunRecord;
use crate::stats::{
    ALPHA, HodgesLehmann, MIN_EQUIVALENCE_CI_LEVEL, MIN_HOLM_ALL_RUNS, MIN_PRIMARY_RUNS, SpreadSummary,
    can_reject_individually, estimate_runs_needed, hodges_lehmann, holm_adjust, mann_whitney_exact,
    summarize_spread,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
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

/// Common numerator/denominator policy chosen across both sides of a comparison.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MetricBasis {
    pub use_frame_times_fps: bool,
    pub use_interval_slow_frames: bool,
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

    pub(crate) fn extract(self, run: &RunRecord, basis: MetricBasis) -> Option<f64> {
        match self {
            Self::FrameP50Ms => run.frame_p50_ms,
            Self::FrameP95Ms => run.frame_p95_ms,
            Self::FrameMaxMs => run.frame_max_ms,
            Self::Fps => {
                if basis.use_frame_times_fps {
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
                if basis.use_interval_slow_frames {
                    match (run.interval_slow_count, run.interval_slow_span_s) {
                        (Some(cnt), Some(sp)) if sp > 0.0 => Some(cnt as f64 / (sp / 60.0)),
                        _ => None,
                    }
                } else {
                    match (run.frame_count, run.spikes, run.run_duration_s) {
                        (Some(c), Some(s), Some(dur_s)) if c > 0 && dur_s > 0.0 => {
                            Some(s as f64 / (dur_s / 60.0))
                        }
                        _ => (!run.slow_frames_from_intervals).then_some(run.slow_frames_per_min).flatten(),
                    }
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
    /// 4 or 5 runs on the smaller side: only the primary metric (`frame_p50_ms` for rendering runs,
    /// `duration_ms` for frameless runs) is tested alone at `alpha = 0.05`; other metrics are
    /// reported descriptively as `not_judged`.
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
    /// Whether the low / high `hl_diff_ci` endpoints are open (excluded) due to ties.
    pub hl_diff_ci_open: [bool; 2],
    /// Exact Hodges-Lehmann percentage change (`None` when baseline is 0 and shift is non-zero).
    pub pct_change: Option<f64>,
    pub pct_ci: Option<[f64; 2]>,
    /// Whether the low / high `pct_ci` endpoints are open (excluded) due to ties.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pct_ci_open: Option<[bool; 2]>,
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
    LowGpuCoverage,
    EstimatedGpuStarts,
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

    // Choose common numerator/denominator bases across all rendering runs on both sides:
    // - FPS uses `frame.times`/`frame.way` only when every rendering run has valid full coverage.
    // - Slow frames/min uses interval-counted slow frames (via `slow_frame_ms`) over those exact
    //   intervals only when every rendering run has contiguous `frame.times` + `slow_frame_ms`;
    //   otherwise both sides use whole-run `spikes / run_duration_s`.
    let rendering_runs: Vec<&RunRecord> =
        before.iter().chain(after.iter()).filter(|r| r.has_rendering_frames()).collect();
    let with_ft_fps_count = rendering_runs.iter().filter(|r| r.frame_times_fps.is_some()).count();
    let use_frame_times_fps = !rendering_runs.is_empty() && with_ft_fps_count == rendering_runs.len();

    let with_interval_slow_count = rendering_runs
        .iter()
        .filter(|r| r.interval_slow_count.is_some() && r.interval_slow_span_s.is_some_and(|s| s > 0.0))
        .count();
    let use_interval_slow_frames =
        !rendering_runs.is_empty() && with_interval_slow_count == rendering_runs.len();

    let basis = MetricBasis { use_frame_times_fps, use_interval_slow_frames };
    let mut warnings = collect_warnings(before, after, min_change_frac, basis);

    if !rendering_runs.is_empty() && with_ft_fps_count > 0 && !use_frame_times_fps {
        warnings.push(ComparabilityWarning {
            kind: WarningKind::MixedTimeBasis,
            side: None,
            files: Vec::new(),
            message: format!(
                "Only {with_ft_fps_count}/{} rendering runs have full-coverage frame.times/frame.way; using total duration_ms as a common basis for FPS and slow frames/min on both sides.",
                rendering_runs.len()
            ),
        });
    } else if !rendering_runs.is_empty() && with_interval_slow_count > 0 && !use_interval_slow_frames {
        warnings.push(ComparabilityWarning {
            kind: WarningKind::MixedTimeBasis,
            side: None,
            files: Vec::new(),
            message: format!(
                "Only {with_interval_slow_count}/{} rendering runs have contiguous frame.times with slow_frame_ms; using whole-run spikes and duration_ms for slow frames/min on both sides.",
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

    // Rendering runs ALWAYS have `frame_p50_ms` as their primary metric; never fall back to
    // `duration_ms` when frames were drawn.
    let before_has_frames = before.iter().any(RunRecord::has_rendering_frames);
    let after_has_frames = after.iter().any(RunRecord::has_rendering_frames);
    let before_has_p50 = before.iter().any(|r| r.frame_p50_ms.is_some());
    let after_has_p50 = after.iter().any(|r| r.frame_p50_ms.is_some());
    let has_any_rendering = before_has_frames || after_has_frames;
    let missing_rendering_p50 =
        (before_has_frames && !before_has_p50) || (after_has_frames && !after_has_p50);

    if before_has_frames && after_has_frames && !before_has_p50 && !after_has_p50 {
        warnings.push(ComparabilityWarning {
            kind: WarningKind::MissingMetric,
            side: None,
            files: Vec::new(),
            message: "Runs drew frames on both sides, but frame p50 is missing on BEFORE and AFTER; rendering runs cannot be declared same from duration alone.".into(),
        });
    }

    let primary_metric = if has_any_rendering { MetricId::FrameP50Ms } else { MetricId::DurationMs };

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
        let xs: Vec<f64> = before.iter().filter_map(|r| id.extract(r, basis)).collect();
        let ys: Vec<f64> = after.iter().filter_map(|r| id.extract(r, basis)).collect();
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
            hl_diff_ci_open: rm.hl.diff_ci_open,
            pct_change: rm.hl.pct,
            pct_ci: rm.hl.pct_ci_low.zip(rm.hl.pct_ci_high).map(|(l, h)| [l, h]),
            pct_ci_open: rm.hl.pct_ci_open,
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
    let (verdict, worse_by) =
        overall_verdict(&metrics, &missing_metrics, &facts, family_policy, missing_rendering_p50);
    let summary = build_summary_line(
        verdict,
        worse_by,
        family_policy,
        &metrics,
        &missing_metrics,
        &facts,
        before.len(),
        after.len(),
        missing_rendering_p50,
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
    missing_rendering_p50: bool,
) -> (CompareVerdict, Option<WorseBy>) {
    if metrics.iter().any(|m| m.verdict == MetricVerdict::Slower) {
        return (CompareVerdict::Slower, Some(WorseBy::Metrics));
    }
    if facts.any_worse() {
        return (CompareVerdict::Slower, Some(WorseBy::Facts));
    }
    if family_policy == FamilyPolicy::BelowMinimum || missing_rendering_p50 {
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
