//! Interval union, per-frame sweep, percentile, and rounding primitives.

/// Merges a set of half-open `[start, end)` nanosecond intervals into sorted, disjoint intervals.
/// Invalid or empty intervals (`end <= start`) are discarded.
pub fn merge_intervals(mut raw: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    raw.retain(|&(s, e)| e > s);
    if raw.is_empty() {
        return raw;
    }
    raw.sort_unstable_by_key(|&(s, e)| (s, e));
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(raw.len());
    let mut cur = raw[0];
    for (s, e) in raw.into_iter().skip(1) {
        if s <= cur.1 {
            cur.1 = cur.1.max(e);
        } else {
            merged.push(cur);
            cur = (s, e);
        }
    }
    merged.push(cur);
    merged
}

/// Computes the union length in nanoseconds of pre-merged disjoint `merged` intervals clipped to
/// `[start, end)`.
pub fn union_in_window(merged: &[(u64, u64)], start: u64, end: u64) -> u64 {
    if end <= start || merged.is_empty() {
        return 0;
    }
    let first = merged.partition_point(|&(_, e)| e <= start);
    let mut total = 0u64;
    for &(s, e) in &merged[first..] {
        if s >= end {
            break;
        }
        let lo = s.max(start);
        let hi = e.min(end);
        total = total.saturating_add(hi.saturating_sub(lo));
    }
    total
}

/// Computes the union length in nanoseconds of pre-merged disjoint `merged` intervals clipped to
/// a list of disjoint half-open `[start, end)` `windows`.
pub fn union_in_windows(merged: &[(u64, u64)], windows: &[(u64, u64)]) -> u64 {
    let mut total = 0u64;
    for &(start, end) in windows {
        total = total.saturating_add(union_in_window(merged, start, end));
    }
    total
}

/// Subtracts sorted disjoint `remove` intervals from sorted disjoint `base` intervals, returning
/// the remaining sorted disjoint half-open `[start, end)` stretches.
pub fn subtract_intervals(base: &[(u64, u64)], remove: &[(u64, u64)]) -> Vec<(u64, u64)> {
    if remove.is_empty() {
        return base.to_vec();
    }
    let mut out = Vec::with_capacity(base.len());
    let mut j = 0usize;
    for &(b_start, b_end) in base {
        if b_end <= b_start {
            continue;
        }
        while j < remove.len() && remove[j].1 <= b_start {
            j += 1;
        }
        let mut cur = b_start;
        let mut k = j;
        while k < remove.len() && remove[k].0 < b_end {
            let (r_start, r_end) = remove[k];
            if r_start > cur {
                out.push((cur, r_start));
            }
            cur = cur.max(r_end);
            if cur >= b_end {
                break;
            }
            k += 1;
        }
        if cur < b_end {
            out.push((cur, b_end));
        }
    }
    out
}

/// Nearest-rank percentile on a pre-sorted non-empty slice (`pct` in `1..=100`).
pub fn percentile_sorted(sorted: &[u64], pct: usize) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let pct = pct.clamp(1, 100);
    let rank = (sorted.len().saturating_mul(pct)).div_ceil(100);
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    Some(sorted[idx])
}

/// Rounds nanoseconds to 0.1 ms precision as a finite non-negative `f64`.
pub fn round_tenths_ms(ns: u64) -> f64 {
    let tenths = ns.saturating_add(50_000) / 100_000;
    tenths as f64 / 10.0
}

/// Rounds signed nanoseconds to 0.01 ms precision for fine-grained station timings.
pub fn round_hundredths_ms_signed(ns: i128) -> f64 {
    let scaled = (ns as f64 / 10_000.0).round() / 100.0;
    if scaled == 0.0 { 0.0 } else { scaled }
}

/// Rounds unsigned nanoseconds to 0.01 ms precision.
pub fn round_hundredths_ms(ns: u64) -> f64 {
    let hundredths = ns.saturating_add(5_000) / 10_000;
    hundredths as f64 / 100.0
}

/// Computes integer percentage `0..=100` for `busy_ns / span_ns` with half-up rounding.
pub fn busy_pct(busy_ns: u64, span_ns: u64) -> u8 {
    if span_ns == 0 {
        return 0;
    }
    let pct = (u128::from(busy_ns).saturating_mul(100) + u128::from(span_ns) / 2) / u128::from(span_ns);
    pct.min(100) as u8
}

/// Computes percentage rounded to 0.1% (can exceed 100.0 for overlapping passes).
pub fn share_tenths_pct(part_ns: u64, whole_ns: u64) -> f64 {
    if whole_ns == 0 {
        return 0.0;
    }
    let tenths = (u128::from(part_ns).saturating_mul(1000) + u128::from(whole_ns) / 2) / u128::from(whole_ns);
    tenths as f64 / 10.0
}
