// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Distribution-free small-sample statistics for comparing two sets of runs.
//!
//! - Exact two-sided Mann-Whitney U permutation test with full midrank tie handling via dynamic
//!   programming up to 60 total runs (no Monte Carlo jitter, no normality assumption).
//! - Exact bootstrap-free Hodges-Lehmann shift/ratio estimator and tie-consistent confidence
//!   interval obtained by inverting the exact midrank Mann-Whitney test so interval and p-value
//!   never contradict each other.
//! - Holm step-down family-wise error control across eligible metrics (excluding strictly constant
//!   pooled metrics and metrics that cannot reject individually for their own sample size).
//! - Cold-start and monotonic time-drift checks on run sequences.

pub use crate::stats_drift::{DriftFinding, detect_drift, estimate_runs_needed};

/// Family-wise significance level for declaring `slower` or `faster`.
pub const ALPHA: f64 = 0.05;
/// Minimum runs per side required to judge the primary metric alone (`2 / C(8, 4) = 0.02857 <= 0.05`).
pub const MIN_PRIMARY_RUNS: usize = 4;
/// Minimum runs per side required to judge all metrics together with Holm (`2 / C(12, 6) = 0.00216`).
pub const MIN_HOLM_ALL_RUNS: usize = 6;
/// Minimum exact confidence level required to declare `same` (TOST equivalence at alpha = 0.05 uses 90%).
pub const MIN_EQUIVALENCE_CI_LEVEL: f64 = 0.90;
/// Largest pooled sample size `m + n` for which we run the exact `u128` DP (`C(60, 30) < 2^57 << 2^128`).
pub const MAX_EXACT_DP_N: usize = 60;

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
    /// Whether the low / high additive CI endpoint is open (excluded).
    pub diff_ci_open: [bool; 2],
    /// Relative change in percent `(ratio - 1) * 100`, if baseline scale is strictly positive.
    pub pct: Option<f64>,
    /// Relative CI in percent, if baseline scale is strictly positive.
    pub pct_ci_low: Option<f64>,
    pub pct_ci_high: Option<f64>,
    /// Whether the low / high relative CI endpoint is open (excluded).
    pub pct_ci_open: Option<[bool; 2]>,
    /// Achieved confidence level of the interval (e.g. `0.971` for 4 vs 4, `0.95`+ with ties).
    pub ci_level: f64,
    /// `true` when `m + n > 60` and normal approximation was used.
    pub approximate: bool,
}

impl HodgesLehmann {
    /// Returns `true` when `0.0` lies strictly outside the additive CI.
    pub fn excludes_zero(&self) -> bool {
        let above = self.diff_ci_low > 0.0 || (self.diff_ci_low == 0.0 && self.diff_ci_open[0]);
        let below = self.diff_ci_high < 0.0 || (self.diff_ci_high == 0.0 && self.diff_ci_open[1]);
        above || below
    }

    /// Returns `true` when the relative CI is strictly contained inside `(-bound_pct, +bound_pct)`.
    pub fn strictly_within_pct(&self, bound_pct: f64) -> bool {
        if !bound_pct.is_finite() || bound_pct <= 0.0 {
            return false;
        }
        let (Some(lo), Some(hi)) = (self.pct_ci_low, self.pct_ci_high) else {
            return false;
        };
        let [lo_open, hi_open] = self.pct_ci_open.unwrap_or([false, false]);
        let eps = 1e-9 * bound_pct.max(1.0);
        let lo_ok = if lo_open { lo >= -bound_pct - eps } else { lo > -bound_pct + eps };
        let hi_ok = if hi_open { hi <= bound_pct + eps } else { hi < bound_pct - eps };
        lo_ok && hi_ok
    }
}

/// Result of the exact Mann-Whitney U test.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MannWhitneyResult {
    /// Exact two-sided p-value (or tie/continuity-corrected normal approximation for `m + n > 60`).
    pub p_value: f64,
    /// `true` when all pooled observations are identical (`p_value == 1.0` under every permutation).
    pub pooled_constant: bool,
    /// `true` when `m + n > 60` and normal approximation was used.
    pub approximate: bool,
}

/// Median of a non-empty slice (sorts a local copy).
pub fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    median_sorted(&sorted)
}

/// Overflow-safe median of a non-empty sorted slice.
pub fn median_sorted(sorted: &[f64]) -> f64 {
    let n = sorted.len();
    debug_assert!(n > 0);
    if n % 2 == 1 { sorted[n / 2] } else { midpoint(sorted[n / 2 - 1], sorted[n / 2]) }
}

#[inline]
fn midpoint(a: f64, b: f64) -> f64 {
    let diff = b - a;
    if diff.is_finite() { a + 0.5 * diff } else { 0.5 * a + 0.5 * b }
}

/// Overflow-safe linear-interpolation quantile (`p` in `[0.0, 1.0]`, R type 7) on a sorted slice.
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
    let diff = sorted[hi] - sorted[lo];
    if diff.is_finite() { sorted[lo] + frac * diff } else { sorted[lo] * (1.0 - frac) + sorted[hi] * frac }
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

/// Returns whether sample sizes `(m, n)` can combinatorially reach `p <= alpha` in a two-sided
/// Mann-Whitney test (`2 / C(m + n, m) <= alpha`).
pub fn can_reject_individually(m: usize, n: usize, alpha: f64) -> bool {
    if m == 0 || n == 0 {
        return false;
    }
    let total_n = m + n;
    if total_n <= MAX_EXACT_DP_N {
        let p_min = 2.0 / binomial_f64(total_n, m.min(n));
        p_min <= alpha + 1e-15
    } else {
        // For m + n > 60, C(m + n, 1) = m + n >= 61 so 2 / (m + n) <= 0.0328 <= 0.05 whenever m, n >= 1.
        let p_min = 2.0 / binomial_f64(total_n.min(62), m.min(n).min(3));
        p_min <= alpha + 1e-15
    }
}

/// Exact two-sided Mann-Whitney U permutation p-value (handles ties via exact midrank DP).
pub fn mann_whitney_exact(before: &[f64], after: &[f64]) -> MannWhitneyResult {
    mann_whitney_with_snap(before, after, 0.0)
}

fn mann_whitney_with_snap(before: &[f64], after: &[f64], snap_tol: f64) -> MannWhitneyResult {
    let m = before.len();
    let n = after.len();
    if m == 0 || n == 0 {
        return MannWhitneyResult { p_value: 1.0, pooled_constant: true, approximate: false };
    }
    let total_n = m + n;
    let approximate = total_n > MAX_EXACT_DP_N;

    let mut pooled: Vec<(f64, bool)> = Vec::with_capacity(total_n);
    pooled.extend(before.iter().map(|&v| (v, false)));
    pooled.extend(after.iter().map(|&v| (v, true)));
    pooled.sort_by(|a, b| a.0.total_cmp(&b.0));

    let same_tie =
        |a: f64, b: f64| -> bool { if snap_tol > 0.0 { (b - a).abs() <= snap_tol } else { a == b } };

    if same_tie(pooled[0].0, pooled[total_n - 1].0) {
        return MannWhitneyResult { p_value: 1.0, pooled_constant: true, approximate };
    }

    // Assign doubled 1-based midranks `2 * r_i` in `[2, 2*N]` (always exact integers).
    let mut shifted_ranks: Vec<usize> = vec![0; total_n];
    let mut obs_after_2r: usize = 0;
    let mut tie_cube_sum: f64 = 0.0;
    let mut i = 0;
    while i < total_n {
        let mut j = i + 1;
        while j < total_n && same_tie(pooled[i].0, pooled[j].0) {
            j += 1;
        }
        let t = (j - i) as f64;
        if t > 1.0 {
            tie_cube_sum += t * t * t - t;
        }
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

    if !approximate {
        if tie_cube_sum == 0.0 {
            let sum_after_ranks = (obs_after_2r + 2 * n) / 2;
            let u_obs = sum_after_ranks - n * (n + 1) / 2;
            let mn = m * n;
            let u_tail = u_obs.min(mn - u_obs);
            let total = binomial_u128(total_n, m.min(n));
            let tail_ways: u128 =
                if u_tail == 0 { 1 } else { exact_u_counts(m, n, u_tail).into_iter().sum() };
            let p_value = ((2.0 * tail_ways as f64) / total as f64).min(1.0);
            return MannWhitneyResult { p_value, pooled_constant: false, approximate: false };
        }
        let (k, obs_sum) = if n <= m {
            (n, obs_after_2r)
        } else {
            let all_sum: usize = shifted_ranks.iter().sum();
            (m, all_sum - obs_after_2r)
        };
        let p_value = exact_rank_sum_p_two_sided(&shifted_ranks, k, obs_sum);
        MannWhitneyResult { p_value, pooled_constant: false, approximate: false }
    } else {
        let obs_w = (obs_after_2r + 2 * n) as f64 / 2.0;
        let mean_w = (n * (total_n + 1)) as f64 / 2.0;
        let nf = total_n as f64;
        let var_w = (m as f64 * n as f64 / 12.0) * ((nf + 1.0) - tie_cube_sum / (nf * (nf - 1.0)));
        if var_w <= 0.0 {
            return MannWhitneyResult { p_value: 1.0, pooled_constant: true, approximate: true };
        }
        let diff = (obs_w - mean_w).abs();
        let z = ((diff - 0.5).max(0.0)) / var_w.sqrt();
        let p_value = (2.0 * normal_upper_tail(z)).clamp(0.0, 1.0);
        MannWhitneyResult { p_value, pooled_constant: false, approximate: true }
    }
}

/// Exact DP counting how many `k`-subsets of `vals` (sorted non-decreasing) achieve each sum.
///
/// For `total_n <= 60`, `C(60, 30) = 1.18e17 < u64::MAX`, so `u64` arithmetic is exact and fast.
fn exact_rank_sum_p_two_sided(vals: &[usize], k: usize, obs_sum: usize) -> f64 {
    let total_n = vals.len();
    // When every tie group has odd size, all shifted doubled midranks are even; halving cuts DP
    // state space in half with exact equivalence.
    let all_even = vals.iter().all(|&v| (v & 1) == 0);
    let (scaled_vals, obs) = if all_even {
        (vals.iter().map(|&v| v >> 1).collect::<Vec<_>>(), obs_sum >> 1)
    } else {
        (vals.to_vec(), obs_sum)
    };

    let max_sum: usize = scaled_vals[total_n - k..].iter().sum();
    let stride = max_sum + 1;
    let mut dp = vec![0u64; (k + 1) * stride];
    let mut cur_min = vec![usize::MAX; k + 1];
    let mut cur_max = vec![0usize; k + 1];
    dp[0] = 1;
    cur_min[0] = 0;
    cur_max[0] = 0;

    for (idx, &v) in scaled_vals.iter().enumerate() {
        let remaining_after = total_n - 1 - idx;
        let c_hi = (idx + 1).min(k);
        let c_lo = k.saturating_sub(remaining_after).max(1);
        for c in (c_lo..=c_hi).rev() {
            let prev_min = cur_min[c - 1];
            if prev_min == usize::MAX {
                continue;
            }
            let prev_max = cur_max[c - 1];
            let prev_off = (c - 1) * stride;
            let cur_off = c * stride;
            for s in (prev_min..=prev_max).rev() {
                let cnt = dp[prev_off + s];
                if cnt != 0 {
                    dp[cur_off + s + v] += cnt;
                }
            }
            if prev_min + v < cur_min[c] {
                cur_min[c] = prev_min + v;
            }
            if prev_max + v > cur_max[c] {
                cur_max[c] = prev_max + v;
            }
        }
    }

    let final_row = &dp[k * stride..(k + 1) * stride];
    let total: u64 = final_row[cur_min[k]..=cur_max[k]].iter().sum();
    if total == 0 {
        return 1.0;
    }
    let clamped = obs.min(max_sum);
    let le: u64 = final_row[cur_min[k]..=clamped.max(cur_min[k])].iter().sum();
    let ge: u64 = final_row[clamped.min(cur_max[k])..=cur_max[k]].iter().sum();
    let tail = le.min(ge);
    ((2.0 * tail as f64) / total as f64).min(1.0)
}

/// Exact no-tie Mann-Whitney U CDF counts `P(U <= u)` for sample sizes `(m, n)`,
/// returning `(order_index_1based, achieved_ci_level)` for a symmetric interval at nominal `1 - alpha`.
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
        let mean_u = mn as f64 / 2.0;
        let sd_u = (mn as f64 * (m + n + 1) as f64 / 12.0).sqrt();
        let z = normal_quantile(1.0 - alpha / 2.0);
        let c = (mean_u - z * sd_u - 0.5).floor().max(0.0) as usize;
        let k = (c + 1).clamp(1, mn.div_ceil(2));
        (k, 1.0 - alpha)
    }
}

/// Exact number of ways to achieve Mann-Whitney `U = u` (for `0 <= u <= max_u`) with no ties.
fn exact_u_counts(m: usize, n: usize, max_u: usize) -> Vec<u128> {
    let stride = max_u + 1;
    let mut prev_b = vec![0u128; (m + 1) * stride];
    for a in 0..=m {
        prev_b[a * stride] = 1;
    }
    let mut cur_b = vec![0u128; (m + 1) * stride];
    for _b in 1..=n {
        cur_b.fill(0);
        cur_b[0] = 1;
        for a in 1..=m {
            let row = a * stride;
            let above = (a - 1) * stride;
            for u in 0..=max_u {
                let mut ways = cur_b[above + u];
                if u >= a {
                    ways += prev_b[row + (u - a)];
                }
                cur_b[row + u] = ways;
            }
        }
        std::mem::swap(&mut prev_b, &mut cur_b);
    }
    prev_b[m * stride..(m + 1) * stride].to_vec()
}

fn has_pooled_ties(before: &[f64], after: &[f64]) -> bool {
    let mut pooled = Vec::with_capacity(before.len() + after.len());
    pooled.extend_from_slice(before);
    pooled.extend_from_slice(after);
    pooled.sort_by(f64::total_cmp);
    pooled.windows(2).any(|w| w[0] == w[1])
}

/// Exact tie-consistent CI obtained by inverting `mann_whitney_exact` over the distinct sorted
/// candidate shifts (or ratios) and their open midpoints.
///
/// Guarantees that for `m + n <= 60` and `2 / C(m + n, m) <= alpha`, the null value (`0` for
/// additive shifts, `1` for multiplicative ratios) lies outside the CI iff `p_value <= alpha`.
fn invert_exact_mw_ci(
    before: &[f64],
    after: &[f64],
    sorted_vals: &[f64],
    multiplicative: bool,
    alpha: f64,
) -> (f64, f64, [bool; 2], f64) {
    let m = before.len();
    let n = after.len();
    let scale = before.iter().chain(after.iter()).map(|v| v.abs()).fold(1.0_f64, f64::max);
    let dedup_tol = if multiplicative { 1e-12 } else { 1e-12 * scale };

    let mut knots: Vec<f64> = Vec::with_capacity(sorted_vals.len());
    for &v in sorted_vals {
        let same_as_last = knots.last().is_some_and(|&prev| {
            if multiplicative {
                (v - prev).abs() <= dedup_tol * prev.abs().max(1.0)
            } else {
                (v - prev).abs() <= dedup_tol
            }
        });
        if !same_as_last {
            knots.push(v);
        }
    }

    let p_extreme = 2.0 / binomial_f64(m + n, m.min(n));
    if knots.len() == 1 {
        let v = knots[0];
        return (v, v, [false, false], (1.0 - p_extreme).clamp(0.0, 1.0));
    }

    let l = knots.len();
    let total_pts = 2 * l - 1;
    let mut scratch = vec![0.0_f64; n];

    let mut eval_pt = |k: usize| -> f64 {
        let (param, snap_tol) = if k.is_multiple_of(2) {
            let idx = k / 2;
            let v = knots[idx];
            let gap_left = if idx > 0 { v - knots[idx - 1] } else { f64::INFINITY };
            let gap_right = if idx + 1 < l { knots[idx + 1] - v } else { f64::INFINITY };
            let min_gap = gap_left.min(gap_right);
            let snap = if multiplicative {
                // Transforming `after / r` changes values by up to `max(after) / r * ULP`.
                let after_scale = after.iter().map(|a| a.abs()).fold(1.0_f64, f64::max);
                let safe_gap = (min_gap / v.abs().max(1e-300)) * scale * 0.25;
                (1e-11 * (scale.max(after_scale / v.abs().max(1e-300)))).min(safe_gap)
            } else {
                (1e-11 * scale).min(0.25 * min_gap)
            };
            (v, snap)
        } else {
            let idx = k / 2;
            let mid = if multiplicative {
                geometric_midpoint(knots[idx], knots[idx + 1])
            } else {
                midpoint(knots[idx], knots[idx + 1])
            };
            (mid, 0.0)
        };
        if multiplicative {
            for (dst, &y) in scratch.iter_mut().zip(after.iter()) {
                *dst = y / param;
            }
        } else {
            for (dst, &y) in scratch.iter_mut().zip(after.iter()) {
                *dst = y - param;
            }
        }
        mann_whitney_with_snap(before, &scratch, snap_tol).p_value
    };

    // For very small knot counts (`L <= 12`), scan directly from both ends. For larger tied sets,
    // binary-search the open intervals first and refine boundary knots/neighbors around both ends.
    let (k_lo, k_hi, max_rej_p) = if l <= 12 {
        let mut lo = total_pts;
        let mut rej_left = p_extreme;
        for k in 0..total_pts {
            let p = eval_pt(k);
            if p > alpha + 1e-15 {
                lo = k;
                break;
            }
            rej_left = rej_left.max(p);
        }
        let mut hi = 0usize;
        let mut rej_right = p_extreme;
        for k in (0..total_pts).rev() {
            let p = eval_pt(k);
            if p > alpha + 1e-15 {
                hi = k;
                break;
            }
            rej_right = rej_right.max(p);
        }
        if lo > hi {
            let mid_k = total_pts / 2;
            (mid_k, mid_k, p_extreme)
        } else {
            (lo, hi, rej_left.max(rej_right))
        }
    } else {
        // Binary search on open intervals `r in 0..l-1` (point index `2*r + 1`).
        let med = median_sorted(sorted_vals);
        let peak_r = knots.partition_point(|&v| v < med).min(l - 2);
        if eval_pt(2 * peak_r + 1) <= alpha + 1e-15 {
            let mut lo = total_pts;
            let mut hi = 0usize;
            for k in 0..total_pts {
                if eval_pt(k) > alpha + 1e-15 {
                    lo = lo.min(k);
                    hi = hi.max(k);
                }
            }
            if lo > hi {
                let mid_k = total_pts / 2;
                (mid_k, mid_k, p_extreme)
            } else {
                (lo, hi, alpha)
            }
        } else {
            let mut a = 0usize;
            let mut b = peak_r;
            while a < b {
                let mid = a + (b - a) / 2;
                if eval_pt(2 * mid + 1) > alpha + 1e-15 {
                    b = mid;
                } else {
                    a = mid + 1;
                }
            }
            let r_lo = a;
            let mut lo = 2 * r_lo + 1;
            let mut rej_left = p_extreme;
            let p_knot = eval_pt(2 * r_lo);
            if p_knot > alpha + 1e-15 {
                lo = 2 * r_lo;
                if r_lo > 0 {
                    rej_left = rej_left.max(eval_pt(2 * r_lo - 1));
                }
            } else {
                rej_left = rej_left.max(p_knot);
            }

            let mut a = peak_r;
            let mut b = l - 2;
            while a < b {
                let mid = a + (b - a).div_ceil(2);
                if eval_pt(2 * mid + 1) > alpha + 1e-15 {
                    a = mid;
                } else {
                    b = mid - 1;
                }
            }
            let r_hi = a;
            let mut hi = 2 * r_hi + 1;
            let mut rej_right = p_extreme;
            let p_knot_hi = eval_pt(2 * r_hi + 2);
            if p_knot_hi > alpha + 1e-15 {
                hi = 2 * r_hi + 2;
                if r_hi + 1 < l - 1 {
                    rej_right = rej_right.max(eval_pt(2 * r_hi + 3));
                }
            } else {
                rej_right = rej_right.max(p_knot_hi);
            }
            (lo, hi, rej_left.max(rej_right))
        }
    };

    let (ci_lo, lo_open) =
        if k_lo.is_multiple_of(2) { (knots[k_lo / 2], false) } else { (knots[k_lo / 2], true) };
    let (ci_hi, hi_open) =
        if k_hi.is_multiple_of(2) { (knots[k_hi / 2], false) } else { (knots[k_hi / 2 + 1], true) };
    let ci_level = (1.0 - max_rej_p.min(alpha)).clamp(1.0 - alpha, 1.0);
    (ci_lo, ci_hi, [lo_open, hi_open], ci_level)
}

#[inline]
fn geometric_midpoint(a: f64, b: f64) -> f64 {
    let prod = a * b;
    if prod.is_finite() && prod > 0.0 { prod.sqrt() } else { (0.5 * (a.ln() + b.ln())).exp() }
}

/// Computes the exact bootstrap-free Hodges-Lehmann shift and (when strictly positive) ratio interval.
pub fn hodges_lehmann(before: &[f64], after: &[f64]) -> HodgesLehmann {
    let m = before.len();
    let n = after.len();
    let mn = m * n;
    let approximate = m + n > MAX_EXACT_DP_N;

    let mut diffs = Vec::with_capacity(mn);
    for &x in before {
        for &y in after {
            diffs.push(y - x);
        }
    }
    diffs.sort_by(f64::total_cmp);
    let diff = median_sorted(&diffs);

    let pooled_ties = has_pooled_ties(before, after);
    let use_tie_inversion = !approximate && can_reject_individually(m, n, ALPHA) && pooled_ties;

    let (diff_ci_low, diff_ci_high, diff_ci_open, ci_level) = if use_tie_inversion {
        invert_exact_mw_ci(before, after, &diffs, false, ALPHA)
    } else {
        let (k, level) = exact_hl_order_index(m, n, ALPHA);
        (diffs[k - 1], diffs[mn - k], [false, false], level)
    };

    let all_positive = before.iter().all(|&v| v > 0.0) && after.iter().all(|&v| v > 0.0);
    if all_positive {
        let mut ratios = Vec::with_capacity(mn);
        for &x in before {
            for &y in after {
                ratios.push(y / x);
            }
        }
        ratios.sort_by(f64::total_cmp);
        let ratio =
            if mn % 2 == 1 { ratios[mn / 2] } else { geometric_midpoint(ratios[mn / 2 - 1], ratios[mn / 2]) };
        let (r_lo, r_hi, r_open, r_level) = if use_tie_inversion {
            invert_exact_mw_ci(before, after, &ratios, true, ALPHA)
        } else {
            let (k, level) = exact_hl_order_index(m, n, ALPHA);
            (ratios[k - 1], ratios[mn - k], [false, false], level)
        };
        HodgesLehmann {
            diff,
            diff_ci_low,
            diff_ci_high,
            diff_ci_open,
            pct: Some((ratio - 1.0) * 100.0),
            pct_ci_low: Some((r_lo - 1.0) * 100.0),
            pct_ci_high: Some((r_hi - 1.0) * 100.0),
            pct_ci_open: Some(r_open),
            ci_level: ci_level.min(r_level),
            approximate,
        }
    } else {
        let before_med = median(before);
        if before_med > 0.0 {
            HodgesLehmann {
                diff,
                diff_ci_low,
                diff_ci_high,
                diff_ci_open,
                pct: Some((diff / before_med) * 100.0),
                pct_ci_low: Some((diff_ci_low / before_med) * 100.0),
                pct_ci_high: Some((diff_ci_high / before_med) * 100.0),
                pct_ci_open: Some(diff_ci_open),
                ci_level,
                approximate,
            }
        } else if diff_ci_low == 0.0 && diff_ci_high == 0.0 && !diff_ci_open[0] && !diff_ci_open[1] {
            HodgesLehmann {
                diff: 0.0,
                diff_ci_low: 0.0,
                diff_ci_high: 0.0,
                diff_ci_open: [false, false],
                pct: Some(0.0),
                pct_ci_low: Some(0.0),
                pct_ci_high: Some(0.0),
                pct_ci_open: Some([false, false]),
                ci_level,
                approximate,
            }
        } else {
            HodgesLehmann {
                diff,
                diff_ci_low,
                diff_ci_high,
                diff_ci_open,
                pct: None,
                pct_ci_low: None,
                pct_ci_high: None,
                pct_ci_open: None,
                ci_level,
                approximate,
            }
        }
    }
}

/// Holm step-down adjusted p-values across eligible metrics.
///
/// Metrics with `active[i] == false` (strictly constant across the pooled sample or unable to
/// reject individually for their own sample size) receive adjusted p-value `1.0` and do not
/// inflate the correction divisor for eligible metrics.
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

fn normal_upper_tail(z: f64) -> f64 {
    let x = z.abs() / std::f64::consts::SQRT_2;
    let t = 1.0 / (1.0 + 0.327_591_1 * x);
    let poly = t
        * (0.254_829_592
            + t * (-0.284_496_736 + t * (1.421_413_741 + t * (-1.453_152_027 + t * 1.061_405_429))));
    let erfc_x = poly * (-x * x).exp();
    0.5 * erfc_x
}

pub(crate) fn normal_quantile(p: f64) -> f64 {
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
