// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Distribution-free small-sample statistics for comparing two sets of runs.
//!
//! - Exact two-sided Mann-Whitney U permutation test with full midrank tie handling via dynamic
//!   programming (no Monte Carlo jitter, no normality assumption).
//! - Exact bootstrap-free Hodges-Lehmann shift/ratio estimator and exact confidence interval.
//! - Holm step-down family-wise error control across metrics (excluding strictly constant pooled
//!   metrics, whose minimum attainable permutation p-value is identically 1).
//! - Cold-start and monotonic time-drift checks on run sequences.

/// Family-wise significance level for declaring `slower` or `faster`.
pub const ALPHA: f64 = 0.05;
/// Minimum exact confidence level required to declare `same` (TOST equivalence at alpha = 0.05 uses 90%).
pub const MIN_EQUIVALENCE_CI_LEVEL: f64 = 0.90;
/// Largest pooled sample size `m + n` for which we run the exact `u128` DP (`C(60, 30) < 2^57 << 2^128`).
const MAX_EXACT_DP_N: usize = 60;

/// Robust summary of one side's samples.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpreadSummary {
    pub n: usize,
    pub median: f64,
    pub iqr: f64,
    pub mad: f64,
    pub min: f64,
    pub max: f64,
}

/// Exact Hodges-Lehmann point estimate and confidence interval.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HodgesLehmann {
    /// Additive shift `median(y_j - x_i)`.
    pub diff: f64,
    /// Additive CI `[low, high]`.
    pub diff_ci_low: f64,
    pub diff_ci_high: f64,
    /// Relative change in percent `(ratio - 1) * 100`, if baseline scale is strictly positive.
    pub pct: Option<f64>,
    /// Relative CI in percent, if baseline scale is strictly positive.
    pub pct_ci_low: Option<f64>,
    pub pct_ci_high: Option<f64>,
    /// Exact achieved confidence level of the interval (e.g. `0.968` for 5 vs 5, `0.90` for 3 vs 3).
    pub ci_level: f64,
}

/// Result of the exact Mann-Whitney U test.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MannWhitneyResult {
    /// Exact two-sided p-value (or tie/continuity-corrected normal approximation for `m + n > 60`).
    pub p_value: f64,
    /// `true` when all pooled observations are identical (`p_value == 1.0` under every permutation).
    pub pooled_constant: bool,
}

/// Detected time drift or cold start within one side's ordered runs.
#[derive(Debug, Clone, PartialEq)]
pub enum DriftFinding {
    ColdStart { first_value: f64, rest_median: f64, excess_pct: f64 },
    MonotonicDrift { spearman_rho: f64, getting_slower: bool, change_pct: f64 },
}

/// Median of a non-empty slice (sorts a local copy).
pub fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    median_sorted(&sorted)
}

pub fn median_sorted(sorted: &[f64]) -> f64 {
    let n = sorted.len();
    debug_assert!(n > 0);
    if n % 2 == 1 { sorted[n / 2] } else { 0.5 * (sorted[n / 2 - 1] + sorted[n / 2]) }
}

/// Linear-interpolation quantile (`p` in `[0.0, 1.0]`, R type 7) on a non-empty sorted slice.
pub fn quantile_sorted(sorted: &[f64], p: f64) -> f64 {
    let n = sorted.len();
    debug_assert!(n > 0);
    if n == 1 {
        return sorted[0];
    }
    let idx = p.clamp(0.0, 1.0) * (n - 1) as f64;
    let lo = idx.floor() as usize;
    let hi = idx.ceil() as usize;
    let frac = idx - lo as f64;
    sorted[lo] + frac * (sorted[hi] - sorted[lo])
}

/// Computes median, IQR, MAD, min, and max of a non-empty sample.
pub fn summarize_spread(values: &[f64]) -> SpreadSummary {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let med = median_sorted(&sorted);
    let q25 = quantile_sorted(&sorted, 0.25);
    let q75 = quantile_sorted(&sorted, 0.75);
    let mut devs: Vec<f64> = sorted.iter().map(|&v| (v - med).abs()).collect();
    devs.sort_by(f64::total_cmp);
    let mad = median_sorted(&devs);
    SpreadSummary { n, median: med, iqr: q75 - q25, mad, min: sorted[0], max: sorted[n - 1] }
}

/// Exact two-sided Mann-Whitney U permutation p-value (handles ties via exact midrank DP).
pub fn mann_whitney_exact(before: &[f64], after: &[f64]) -> MannWhitneyResult {
    let m = before.len();
    let n = after.len();
    if m == 0 || n == 0 {
        return MannWhitneyResult { p_value: 1.0, pooled_constant: true };
    }
    let total_n = m + n;
    let mut pooled: Vec<(f64, bool)> = Vec::with_capacity(total_n);
    pooled.extend(before.iter().map(|&v| (v, false)));
    pooled.extend(after.iter().map(|&v| (v, true)));
    pooled.sort_by(|a, b| a.0.total_cmp(&b.0));

    if pooled[0].0 == pooled[total_n - 1].0 {
        return MannWhitneyResult { p_value: 1.0, pooled_constant: true };
    }

    // Assign doubled 1-based midranks `2 * r_i` in `[2, 2*N]` (always exact integers).
    let mut shifted_ranks: Vec<usize> = vec![0; total_n];
    let mut obs_after_2r: usize = 0;
    let mut tie_cube_sum: f64 = 0.0;
    let mut i = 0;
    while i < total_n {
        let mut j = i + 1;
        while j < total_n && pooled[j].0 == pooled[i].0 {
            j += 1;
        }
        let t = (j - i) as f64;
        if t > 1.0 {
            tie_cube_sum += t * t * t - t;
        }
        // Ranks are (i + 1)..=j, so 2 * midrank = (i + 1) + j. Subtract 2 so values start at 0.
        let r2 = i + 1 + j;
        let shifted = r2 - 2;
        for idx in i..j {
            shifted_ranks[idx] = shifted;
            if pooled[idx].1 {
                obs_after_2r += shifted;
            }
        }
        i = j;
    }

    if total_n <= MAX_EXACT_DP_N {
        if tie_cube_sum == 0.0 {
            // Fast exact no-tie path: compute Mann-Whitney U in [0, m * n] and DP only up to min(U, mn - U).
            let sum_after_ranks = (obs_after_2r + 2 * n) / 2;
            let u_obs = sum_after_ranks - n * (n + 1) / 2;
            let mn = m * n;
            let u_tail = u_obs.min(mn - u_obs);
            let total = binomial_u128(total_n, m.min(n));
            let tail_ways: u128 =
                if u_tail == 0 { 1 } else { exact_u_counts(m, n, u_tail).into_iter().sum() };
            let p_value = ((2.0 * tail_ways as f64) / total as f64).min(1.0);
            return MannWhitneyResult { p_value, pooled_constant: false };
        }
        // Choose the smaller group for tie-exact midrank DP; the distribution of the complement sum is exact.
        let (k, obs_sum) = if n <= m {
            (n, obs_after_2r)
        } else {
            let all_sum: usize = shifted_ranks.iter().sum();
            (m, all_sum - obs_after_2r)
        };
        let p_value = exact_rank_sum_p_two_sided(&shifted_ranks, k, obs_sum);
        MannWhitneyResult { p_value, pooled_constant: false }
    } else {
        // Tie- and continuity-corrected normal approximation for large samples (`m + n > 60`).
        let obs_w = (obs_after_2r + 2 * n) as f64 / 2.0;
        let mean_w = (n * (total_n + 1)) as f64 / 2.0;
        let nf = total_n as f64;
        let var_w = (m as f64 * n as f64 / 12.0) * ((nf + 1.0) - tie_cube_sum / (nf * (nf - 1.0)));
        if var_w <= 0.0 {
            return MannWhitneyResult { p_value: 1.0, pooled_constant: true };
        }
        let diff = (obs_w - mean_w).abs();
        let z = ((diff - 0.5).max(0.0)) / var_w.sqrt();
        let p_value = (2.0 * normal_upper_tail(z)).clamp(0.0, 1.0);
        MannWhitneyResult { p_value, pooled_constant: false }
    }
}

/// Exact DP counting how many `k`-subsets of `vals` (sorted non-decreasing) achieve each sum.
fn exact_rank_sum_p_two_sided(vals: &[usize], k: usize, obs_sum: usize) -> f64 {
    let total_n = vals.len();
    let max_sum: usize = vals[total_n - k..].iter().sum();
    let stride = max_sum + 1;
    let mut dp = vec![0u128; (k + 1) * stride];
    let mut cur_max = vec![0usize; k + 1];
    dp[0] = 1;

    for &v in vals {
        for c in (1..=k).rev() {
            let prev_max = cur_max[c - 1];
            let prev_off = (c - 1) * stride;
            let cur_off = c * stride;
            for s in (0..=prev_max).rev() {
                let cnt = dp[prev_off + s];
                if cnt != 0 {
                    dp[cur_off + s + v] += cnt;
                }
            }
            if prev_max + v > cur_max[c] {
                cur_max[c] = prev_max + v;
            }
        }
    }

    let final_row = &dp[k * stride..(k + 1) * stride];
    let total: u128 = final_row.iter().sum();
    if total == 0 {
        return 1.0;
    }
    let le: u128 = final_row[..=obs_sum.min(max_sum)].iter().sum();
    let ge: u128 = final_row[obs_sum.min(max_sum)..].iter().sum();
    let tail = le.min(ge);
    ((2.0 * tail as f64) / total as f64).min(1.0)
}

/// Exact no-tie Mann-Whitney U CDF counts `P(U <= u)` for sample sizes `(m, n)`,
/// returning `(order_index_1based, achieved_ci_level)` for a symmetric interval at nominal `1 - alpha`.
///
/// When `2 / C(m + n, m) > alpha`, falls back to `k = 1` (full `[min, max]` pairwise interval) and
/// returns its exact coverage `1 - 2 / C(m + n, m)`.
fn exact_hl_order_index(m: usize, n: usize, alpha: f64) -> (usize, f64) {
    let mn = m * n;
    if m == 0 || n == 0 || mn == 0 {
        return (1, 0.0);
    }
    if m == 1 || n == 1 {
        let comb = binomial_f64(m + n, m.min(n));
        let cov = (1.0 - 2.0 / comb).max(0.0);
        return (1, cov);
    }
    let half = mn / 2;
    if m + n <= MAX_EXACT_DP_N {
        let counts = exact_u_counts(m, n, half);
        let total = binomial_u128(m + n, m.min(n)) as f64;
        let mut cdf = 0u128;
        let mut best_k = 0usize;
        let mut best_two_tail = 1.0f64;
        for (u, &cnt) in counts.iter().enumerate() {
            cdf += cnt;
            let two_tail = (2.0 * cdf as f64) / total;
            if two_tail <= alpha + 1e-15 {
                best_k = u + 1;
                best_two_tail = two_tail;
            } else {
                break;
            }
        }
        if best_k == 0 {
            let two_tail = (2.0 * counts[0] as f64) / total;
            (1, (1.0 - two_tail).max(0.0))
        } else {
            let k = best_k.min(mn.div_ceil(2));
            (k, (1.0 - best_two_tail).clamp(0.0, 1.0))
        }
    } else {
        // Normal approximation for large m + n > 60.
        let mean_u = mn as f64 / 2.0;
        let sd_u = (mn as f64 * (m + n + 1) as f64 / 12.0).sqrt();
        let z = normal_quantile(1.0 - alpha / 2.0);
        let c = (mean_u - z * sd_u - 0.5).floor().max(0.0) as usize;
        let k = (c + 1).clamp(1, mn.div_ceil(2));
        (k, 1.0 - alpha)
    }
}

/// Exact number of ways to achieve Mann-Whitney `U = u` (for `0 <= u <= max_u`) with no ties.
///
/// Uses the standard recurrence `f(a, b, u) = f(a - 1, b, u) + f(a, b - 1, u - a)` with
/// `f(a, 0, 0) = f(0, b, 0) = 1`.
fn exact_u_counts(m: usize, n: usize, max_u: usize) -> Vec<u128> {
    let stride = max_u + 1;
    let mut prev_b = vec![0u128; (m + 1) * stride];
    for a in 0..=m {
        prev_b[a * stride] = 1;
    }
    let mut cur_b = vec![0u128; (m + 1) * stride];
    for _b in 1..=n {
        cur_b.fill(0);
        cur_b[0] = 1; // f(0, b, 0) = 1
        for a in 1..=m {
            let row = a * stride;
            let above = (a - 1) * stride;
            for u in 0..=max_u {
                let mut ways = cur_b[above + u]; // f(a - 1, b, u)
                if u >= a {
                    ways += prev_b[row + (u - a)]; // f(a, b - 1, u - a)
                }
                cur_b[row + u] = ways;
            }
        }
        std::mem::swap(&mut prev_b, &mut cur_b);
    }
    prev_b[m * stride..(m + 1) * stride].to_vec()
}

/// Computes the exact bootstrap-free Hodges-Lehmann shift and (when strictly positive) ratio interval.
pub fn hodges_lehmann(before: &[f64], after: &[f64]) -> HodgesLehmann {
    let m = before.len();
    let n = after.len();
    let mn = m * n;
    let mut diffs = Vec::with_capacity(mn);
    for &x in before {
        for &y in after {
            diffs.push(y - x);
        }
    }
    diffs.sort_by(f64::total_cmp);
    let diff = median_sorted(&diffs);

    let (k, ci_level) = exact_hl_order_index(m, n, ALPHA);
    let lo_idx = k - 1;
    let hi_idx = mn - k;
    let diff_ci_low = diffs[lo_idx];
    let diff_ci_high = diffs[hi_idx];

    let all_positive = before.iter().all(|&v| v > 0.0) && after.iter().all(|&v| v > 0.0);
    if all_positive {
        let mut ratios = Vec::with_capacity(mn);
        for &x in before {
            for &y in after {
                ratios.push(y / x);
            }
        }
        ratios.sort_by(f64::total_cmp);
        let ratio = if mn % 2 == 1 { ratios[mn / 2] } else { (ratios[mn / 2 - 1] * ratios[mn / 2]).sqrt() };
        HodgesLehmann {
            diff,
            diff_ci_low,
            diff_ci_high,
            pct: Some((ratio - 1.0) * 100.0),
            pct_ci_low: Some((ratios[lo_idx] - 1.0) * 100.0),
            pct_ci_high: Some((ratios[hi_idx] - 1.0) * 100.0),
            ci_level,
        }
    } else {
        let before_med = median(before);
        if before_med > 0.0 {
            HodgesLehmann {
                diff,
                diff_ci_low,
                diff_ci_high,
                pct: Some((diff / before_med) * 100.0),
                pct_ci_low: Some((diff_ci_low / before_med) * 100.0),
                pct_ci_high: Some((diff_ci_high / before_med) * 100.0),
                ci_level,
            }
        } else if diff_ci_low == 0.0 && diff_ci_high == 0.0 {
            HodgesLehmann {
                diff: 0.0,
                diff_ci_low: 0.0,
                diff_ci_high: 0.0,
                pct: Some(0.0),
                pct_ci_low: Some(0.0),
                pct_ci_high: Some(0.0),
                ci_level,
            }
        } else {
            HodgesLehmann {
                diff,
                diff_ci_low,
                diff_ci_high,
                pct: None,
                pct_ci_low: None,
                pct_ci_high: None,
                ci_level,
            }
        }
    }
}

/// Holm step-down adjusted p-values across metrics.
///
/// Metrics with `active[i] == false` (strictly constant across the pooled sample, so their minimum
/// attainable permutation p-value is identically `1.0`) receive adjusted p-value `1.0` and do not
/// inflate the correction factor for varying metrics (Tarone's exact discrete theorem).
pub fn holm_adjust(p_values: &[f64], active: &[bool]) -> Vec<f64> {
    let k_total = p_values.len();
    let mut adj = vec![1.0; k_total];
    let mut active_idx: Vec<usize> = (0..k_total).filter(|&i| active[i]).collect();
    active_idx.sort_by(|&a, &b| p_values[a].total_cmp(&p_values[b]));

    let m_act = active_idx.len();
    let mut running_max = 0.0f64;
    for (rank, &idx) in active_idx.iter().enumerate() {
        let scaled = (p_values[idx] * (m_act - rank) as f64).min(1.0);
        running_max = running_max.max(scaled);
        adj[idx] = running_max;
    }
    adj
}

/// Minimum runs per side combinatorially required for two-sided exact Mann-Whitney + Holm at
/// `ALPHA = 0.05` across `active_metrics` varying metrics (`2 / C(2n, n) <= ALPHA / K`).
pub fn min_runs_for_holm(active_metrics: usize) -> usize {
    let k = active_metrics.max(1) as f64;
    let threshold = ALPHA / k;
    for n in 1..=30 {
        let p_min = 2.0 / binomial_f64(2 * n, n);
        if p_min <= threshold + 1e-15 {
            return n;
        }
    }
    30
}

/// Estimates how many runs per side would be needed to resolve this metric at the observed spread.
pub fn estimate_runs_needed(
    before: &[f64],
    after: &[f64],
    hl: &HodgesLehmann,
    min_change_frac: f64,
    min_abs: f64,
    active_metrics: usize,
) -> usize {
    let comb_floor = min_runs_for_holm(active_metrics);
    if before.len() < 2 || after.len() < 2 {
        return comb_floor.max(5);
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
        (pooled, obs.max(min_log))
    } else {
        let sb = robust_scale(before);
        let sa = robust_scale(after);
        let pooled = ((sb * sb + sa * sa) / 2.0).sqrt();
        let before_med = median(before);
        let min_eff = if before_med > 0.0 { (before_med * min_change_frac).max(min_abs) } else { min_abs };
        (pooled, hl.diff.abs().max(min_eff))
    };

    if sigma <= 0.0 || target_effect <= 0.0 {
        return comb_floor;
    }

    let k = active_metrics.max(1) as f64;
    let alpha_adj = (ALPHA / k).clamp(1e-9, ALPHA);
    let z_alpha = normal_quantile(1.0 - alpha_adj / 2.0);
    let z_power = 0.841_621_23; // 80% power
    let are = 0.955; // Pitman ARE of Mann-Whitney vs t-test under Gaussian
    let ratio = sigma / target_effect;
    let n_est = (2.0 * (z_alpha + z_power).powi(2) * ratio * ratio / are).ceil();
    let n_usize = if n_est.is_finite() && n_est > 0.0 { n_est.min(10_000.0) as usize } else { comb_floor };
    n_usize.max(comb_floor)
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
    // Tippett's range divisor d_n for small samples.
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

/// Checks an ordered sequence of runs on one side for a cold start (first run much slower than the
/// rest) or sustained monotonic drift in time.
///
/// `lower_is_better` indicates whether larger values mean slower performance (true for frame times,
/// duration, pipeline wait/build; false for FPS).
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

    // 1. Cold-start check: first run markedly worse than every subsequent run.
    let first = values[0];
    let rest = &values[1..];
    let rest_summary = summarize_spread(rest);
    if lower_is_better {
        if is_pipeline_cache {
            // Cold shader/pipeline cache: first run has large wait/build ms while later runs hit cache.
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
        // Higher-is-better (e.g. FPS): cold start means first run has markedly lower FPS.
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

    // 2. Monotonic drift across `n >= 4` runs via Spearman rank correlation.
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

pub fn binomial_u128(n: usize, k: usize) -> u128 {
    let k = k.min(n.saturating_sub(k));
    let mut res = 1u128;
    for i in 1..=k {
        res = res * (n - k + i) as u128 / i as u128;
    }
    res
}

fn binomial_f64(n: usize, k: usize) -> f64 {
    let k = k.min(n.saturating_sub(k));
    let mut res = 1.0f64;
    for i in 1..=k {
        res = res * (n - k + i) as f64 / i as f64;
    }
    res
}

/// Complementary standard normal CDF `P(Z >= z)` for `z >= 0` (Abramowitz & Stegun 7.1.26, error < 1.5e-7).
fn normal_upper_tail(z: f64) -> f64 {
    let x = z.abs() / std::f64::consts::SQRT_2;
    let t = 1.0 / (1.0 + 0.327_591_1 * x);
    let poly = t
        * (0.254_829_592
            + t * (-0.284_496_736 + t * (1.421_413_741 + t * (-1.453_152_027 + t * 1.061_405_429))));
    let erfc_x = poly * (-x * x).exp();
    0.5 * erfc_x
}

/// Inverse standard normal CDF (Acklam's rational approximation, relative error < 1.15e-9).
fn normal_quantile(p: f64) -> f64 {
    let p = p.clamp(1e-15, 1.0 - 1e-15);
    const A: [f64; 6] = [
        -3.969_683_028_665_376e1,
        2.209_460_984_245_205e2,
        -2.759_285_104_469_687e2,
        1.383_577_518_672_69e2,
        -3.066_479_806_614_716e1,
        2.506_628_277_459_239,
    ];
    const B: [f64; 5] = [
        -5.447_609_879_822_406e1,
        1.615_858_368_580_409e2,
        -1.556_989_798_598_866e2,
        6.680_131_188_771_972e1,
        -1.328_068_155_288_572e1,
    ];
    const C: [f64; 6] = [
        -7.784_894_002_430_293e-3,
        -3.223_964_580_411_365e-1,
        -2.400_758_277_161_838,
        -2.549_732_539_343_734,
        4.374_664_141_464_968,
        2.938_163_982_698_783,
    ];
    const D: [f64; 4] =
        [7.784_695_709_041_462e-3, 3.224_671_290_700_398e-1, 2.445_134_137_142_996, 3.754_408_661_907_416];
    const P_LOW: f64 = 0.02425;
    const P_HIGH: f64 = 1.0 - P_LOW;

    if p < P_LOW {
        let q = (-2.0 * p.ln()).sqrt();
        (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    } else if p <= P_HIGH {
        let q = p - 0.5;
        let r = q * q;
        (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5]) * q
            / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0)
    } else {
        let q = (-2.0 * (1.0 - p).ln()).sqrt();
        -(((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    }
}
