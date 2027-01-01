// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Sample-size planning (`estimate_runs_needed`) and within-side cold-start / monotonic drift checks.

use crate::stats::{
    ALPHA, HodgesLehmann, MIN_HOLM_ALL_RUNS, MIN_PRIMARY_RUNS, median, min_runs_for_holm, normal_quantile,
    summarize_spread,
};

/// Detected time drift or cold start within one side's ordered runs.
#[derive(Debug, Clone, PartialEq)]
pub enum DriftFinding {
    ColdStart { first_value: f64, rest_median: f64, excess_pct: f64 },
    MonotonicDrift { spearman_rho: f64, getting_slower: bool, change_pct: f64 },
}

/// Estimates how many runs per side would be needed to resolve an `unclear` metric at the observed
/// spread. Always returns strictly more than `min(before.len(), after.len())` and at least the
/// combinatorial floor so it never recommends fewer or equal runs than already provided.
pub fn estimate_runs_needed(
    before: &[f64],
    after: &[f64],
    hl: &HodgesLehmann,
    min_change_frac: f64,
    active_metrics: usize,
) -> usize {
    let n_cur = before.len().min(after.len());
    let comb_floor = min_runs_for_holm(active_metrics).max(MIN_PRIMARY_RUNS);
    let min_advice = comb_floor.max(n_cur.saturating_add(1));

    if before.len() < 2 || after.len() < 2 {
        return min_advice.max(MIN_HOLM_ALL_RUNS);
    }

    let all_positive = before.iter().all(|&v| v > 0.0) && after.iter().all(|&v| v > 0.0);
    let (sigma, target_effect) = if all_positive {
        let log_b: Vec<f64> = before.iter().map(|&v| v.ln()).collect();
        let log_a: Vec<f64> = after.iter().map(|&v| v.ln()).collect();
        let sb = robust_scale(&log_b);
        let sa = robust_scale(&log_a);
        let pooled = ((sb * sb + sa * sa) / 2.0).sqrt();
        let obs = hl.pct.map_or(0.0, |p| (1.0 + p / 100.0).max(1e-6).ln().abs());
        let min_log = (1.0 + min_change_frac.max(1e-4)).ln();
        let target = if obs < min_log { (min_log - obs).max(min_log * 0.25) } else { obs };
        (pooled, target)
    } else {
        let sb = robust_scale(before);
        let sa = robust_scale(after);
        let pooled = ((sb * sb + sa * sa) / 2.0).sqrt();
        let before_med = median(before);
        let min_eff = if before_med > 0.0 {
            before_med * min_change_frac.max(1e-4)
        } else {
            hl.diff.abs().max(pooled * 0.5)
        };
        let obs = hl.diff.abs();
        let target = if before_med > 0.0 && obs < min_eff {
            (min_eff - obs).max(min_eff * 0.25)
        } else {
            obs.max(min_eff)
        };
        (pooled, target)
    };

    if sigma <= 0.0 || target_effect <= 0.0 || !sigma.is_finite() || !target_effect.is_finite() {
        return min_advice;
    }

    let k = active_metrics.max(1) as f64;
    let alpha_adj = (ALPHA / k).clamp(1e-9, ALPHA);
    let z_alpha = normal_quantile(1.0 - alpha_adj / 2.0);
    let z_power = 0.841_621_23; // 80% power
    let are = 0.955; // Pitman ARE of Mann-Whitney vs t-test under Gaussian
    let ratio = sigma / target_effect;
    let n_est = (2.0 * (z_alpha + z_power).powi(2) * ratio * ratio / are).ceil();
    let n_usize = if n_est.is_finite() && n_est > 0.0 { n_est.min(10_000.0) as usize } else { min_advice };
    n_usize.max(min_advice)
}

/// Robust scale estimate from a slice of `n >= 2` samples without assuming normality.
fn robust_scale(values: &[f64]) -> f64 {
    let s = summarize_spread(values);
    let from_mad = 1.4826 * s.mad;
    let from_iqr = s.iqr / 1.34898;
    let primary = from_mad.max(from_iqr);
    if primary > 0.0 {
        return primary;
    }
    let range = s.max - s.min;
    if range <= 0.0 {
        return 0.0;
    }
    let d_n = match values.len() {
        2 => 1.128,
        3 => 1.693,
        4 => 2.059,
        5 => 2.326,
        6 => 2.534,
        7 => 2.704,
        8 => 2.847,
        n => 2.0 * (n as f64).ln().sqrt().max(1.5),
    };
    range / d_n
}

/// Checks an ordered sequence of runs on one side for a cold start or sustained monotonic drift.
pub fn detect_drift(
    values: &[f64],
    lower_is_better: bool,
    min_change_frac: f64,
    is_pipeline_cache: bool,
) -> Option<DriftFinding> {
    let n = values.len();
    if n < 3 {
        return None;
    }

    let first = values[0];
    let rest = &values[1..];
    let rest_summary = summarize_spread(rest);
    if lower_is_better {
        if is_pipeline_cache {
            if first > rest_summary.max && first >= 50.0 && first >= 3.0 * rest_summary.median.max(1.0) {
                let excess_pct = if rest_summary.median > 0.0 {
                    ((first - rest_summary.median) / rest_summary.median) * 100.0
                } else {
                    100.0
                };
                return Some(DriftFinding::ColdStart {
                    first_value: first,
                    rest_median: rest_summary.median,
                    excess_pct,
                });
            }
            return None;
        }
        if rest_summary.median > 0.0 && first > rest_summary.max {
            let excess = (first - rest_summary.median) / rest_summary.median;
            let rest_scale = robust_scale(rest).max((rest_summary.max - rest_summary.min) / 2.0);
            let min_rel = (1.5 * min_change_frac).max(0.05);
            if excess >= min_rel && (first - rest_summary.median) > 3.0 * rest_scale {
                return Some(DriftFinding::ColdStart {
                    first_value: first,
                    rest_median: rest_summary.median,
                    excess_pct: excess * 100.0,
                });
            }
        }
    } else if rest_summary.median > 0.0 && first < rest_summary.min {
        let deficit = (rest_summary.median - first) / rest_summary.median;
        let rest_scale = robust_scale(rest).max((rest_summary.max - rest_summary.min) / 2.0);
        let min_rel = (1.5 * min_change_frac).max(0.05);
        if deficit >= min_rel && (rest_summary.median - first) > 3.0 * rest_scale {
            return Some(DriftFinding::ColdStart {
                first_value: first,
                rest_median: rest_summary.median,
                excess_pct: deficit * 100.0,
            });
        }
    }

    if n >= 4 && !is_pipeline_cache {
        let rho = spearman_rank_correlation(values)?;
        let threshold = match n {
            4 => 0.999,
            5 => 0.899,
            _ => 0.82,
        };
        let med = median(values);
        let change_frac = if med > 0.0 { (values[n - 1] - values[0]).abs() / med } else { 0.0 };
        if rho.abs() >= threshold && change_frac >= 0.05 {
            let getting_slower = if lower_is_better { rho > 0.0 } else { rho < 0.0 };
            return Some(DriftFinding::MonotonicDrift {
                spearman_rho: rho,
                getting_slower,
                change_pct: change_frac * 100.0,
            });
        }
    }
    None
}

fn spearman_rank_correlation(values: &[f64]) -> Option<f64> {
    let n = values.len();
    if n < 3 {
        return None;
    }
    let mut indexed: Vec<(usize, f64)> = values.iter().copied().enumerate().collect();
    indexed.sort_by(|a, b| a.1.total_cmp(&b.1));
    if indexed[0].1 == indexed[n - 1].1 {
        return None;
    }
    let mut ranks = vec![0.0f64; n];
    let mut i = 0;
    while i < n {
        let mut j = i + 1;
        while j < n && indexed[j].1 == indexed[i].1 {
            j += 1;
        }
        let avg_rank = (i + 1 + j) as f64 / 2.0;
        for item in &indexed[i..j] {
            ranks[item.0] = avg_rank;
        }
        i = j;
    }
    let mean = (n + 1) as f64 / 2.0;
    let mut cov = 0.0;
    let mut var_x = 0.0;
    let mut var_y = 0.0;
    for (idx, &ry) in ranks.iter().enumerate() {
        let dx = (idx + 1) as f64 - mean;
        let dy = ry - mean;
        cov += dx * dy;
        var_x += dx * dx;
        var_y += dy * dy;
    }
    if var_x <= 0.0 || var_y <= 0.0 { None } else { Some(cov / (var_x * var_y).sqrt()) }
}
