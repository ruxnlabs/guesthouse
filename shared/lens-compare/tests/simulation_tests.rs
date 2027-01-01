// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Monte Carlo calibration of `guesthouse-lens-compare` with correlated metrics and drift:
//! - 2,000 simulated pairs/cell across `n = 4, 5, 6, 8` (plus `n = 3` sanity check) using real-run
//!   noise spreads, shared per-run latent noise (`0.8 * shared + 0.6 * indep`), inverted FPS, and
//!   0.1 ms rounding on frame metrics.
//! - Verifies family-wise false `slower`/`faster` rates stay strictly under 5 % under exchangeable
//!   correlated null AND under 1 % per-run machine drift when run order is interleaved (`A B B A`),
//!   while confirming blocked order (`A...A B...B`) under drift triggers the blocked-order warning.
//! - Reports exact detection probabilities for `p50` and `p95` at +5 %, +10 %, and +20 % shifts.

use guesthouse_lens_compare::{
    CompareOptions, LensDepth, MetricId, MetricVerdict, RunRecord, WarningKind, compare_runs,
};
use std::collections::BTreeMap;

/// Deterministic SplitMix64 PRNG (pure, reproducible, no external crate).
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn next_f64(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64 + 0.5) * (1.0 / (1u64 << 53) as f64)
    }

    fn normal(&mut self) -> f64 {
        let u1 = self.next_f64();
        let u2 = self.next_f64();
        (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
    }
}

#[derive(Clone, Copy)]
enum OrderMode {
    None,
    Blocked,
    InterleavedAbba,
}

#[derive(Clone, Copy)]
enum ShiftTarget {
    None,
    All(f64),
    OnlyP50(f64),
    OnlyP95(f64),
}

/// Real noise spreads (CV) observed in Guesthouse Lens captures (`lens-w2a` and `lens-w3`),
/// with shared latent run-level correlation (`0.8 * shared + 0.6 * indep`), inverted FPS, and
/// 0.1 ms rounding on `p50`, `p95`, and `max_ms` matching guest digest formatting.
fn sample_correlated_run(
    rng: &mut Rng,
    seq_idx: usize,
    is_after: bool,
    drift_per_run: f64,
    target: ShiftTarget,
) -> RunRecord {
    const CV: [f64; 9] = [0.010, 0.025, 0.250, 0.020, 0.020, 0.013, 0.015, 0.020, 0.150];
    const BASE: [f64; 9] = [9.5, 11.0, 45.0, 105.0, 1800.0, 16_500.0, 7.5, 4.2, 20.0];

    let drift_mult = (1.0 + drift_per_run).powi(seq_idx as i32);
    let shared = rng.normal();
    let mut m = BASE;

    for j in 0..9 {
        let sign = if j == 3 { -1.0 } else { 1.0 }; // FPS moves inversely to frame time
        let effect = if !is_after {
            1.0
        } else {
            match target {
                ShiftTarget::None => 1.0,
                ShiftTarget::All(s) => 1.0 + s,
                ShiftTarget::OnlyP50(s) if j == 0 => 1.0 + s,
                ShiftTarget::OnlyP95(s) if j == 1 => 1.0 + s,
                _ => 1.0,
            }
        };
        let z = 0.8 * shared + 0.6 * rng.normal();
        m[j] *= (sign * (drift_mult * effect).ln() + sign * CV[j] * z).exp();
        if matches!(j, 0..=2) {
            m[j] = (m[j] * 10.0).round() / 10.0;
        }
    }

    RunRecord {
        label: format!("sim_{seq_idx}.json"),
        run_id: Some(format!("r-sim-{seq_idx}")),
        program: Some("bench.exe".into()),
        depth: LensDepth::Light,
        has_host_lens: true,
        vram_origin: None,
        has_frames: true,
        frame_count: Some(1_000),
        spikes: Some(0),
        slow_frame_ms: None,
        frame_times_fps: Some(m[3]),
        frame_times_span_s: Some(1_000.0 / m[3]),
        interval_slow_count: None,
        interval_slow_span_s: None,
        run_duration_s: Some(m[5] / 1000.0),
        frame_times_rejected_reason: None,
        frame_p50_ms: Some(m[0]),
        frame_p95_ms: Some(m[1]),
        frame_max_ms: Some(m[2]),
        fps: Some(m[3]),
        fps_from_frame_times: true,
        slow_frames_per_min: None,
        slow_frames_from_intervals: false,
        gpu_frame_ms: Some(m[6]),
        busiest_thread_ms: Some(m[7]),
        pipeline_wait_ms: None,
        pipeline_build_ms: Some(m[8]),
        peak_vram_mb: Some(m[4]),
        duration_ms: Some(m[5]),
        gpu_coverage_pct: Some(100.0),
        gpu_excluded_low_coverage: false,
        gpu_incomplete_reason: None,
        gpu_bound_frames: None,
        gpu_frames_total: None,
        gpu_starts_estimated: 0,
        signal: Some("quiet".into()),
        exit_code: Some(0),
        exec_error: None,
        faults_total: 0,
        fault_kinds: BTreeMap::new(),
        unclear_faults_total: 0,
        unclear_fault_kinds: BTreeMap::new(),
        benign_queue_stalls: BTreeMap::new(),
        refused_pipelines: None,
        bound: None,
        hotspots: Vec::new(),
        events_dropped: 0,
        status_incomplete: false,
        status_notes: Vec::new(),
        guest_start_ns: Some(1_000_000_000 + (seq_idx as u64) * 20_000_000_000),
    }
}

fn schedule(n_side: usize, mode: OrderMode) -> Vec<bool> {
    match mode {
        OrderMode::None | OrderMode::Blocked => (0..2 * n_side).map(|i| i >= n_side).collect(),
        OrderMode::InterleavedAbba => {
            // Balanced A B B A repeating blocks (when n_side is odd, last pair is A B).
            let mut order = Vec::with_capacity(2 * n_side);
            let mut a_left = n_side;
            let mut b_left = n_side;
            let mut block = 0usize;
            while a_left > 0 || b_left > 0 {
                if block.is_multiple_of(2) {
                    if a_left > 0 {
                        order.push(false);
                        a_left -= 1;
                    }
                    if b_left > 0 {
                        order.push(true);
                        b_left -= 1;
                    }
                } else {
                    if b_left > 0 {
                        order.push(true);
                        b_left -= 1;
                    }
                    if a_left > 0 {
                        order.push(false);
                        a_left -= 1;
                    }
                }
                block += 1;
            }
            order
        }
    }
}

struct SimCounts {
    any_flagged: usize,
    p50_flagged: usize,
    p95_flagged: usize,
    blocked_warned: usize,
}

fn run_cell(
    seed: u64,
    trials: usize,
    n_side: usize,
    drift_per_run: f64,
    mode: OrderMode,
    target: ShiftTarget,
) -> SimCounts {
    let mut rng = Rng(seed);
    let opts = CompareOptions::default();
    let order = schedule(n_side, mode);
    let mut c = SimCounts { any_flagged: 0, p50_flagged: 0, p95_flagged: 0, blocked_warned: 0 };

    for _ in 0..trials {
        let mut before = Vec::with_capacity(n_side);
        let mut after = Vec::with_capacity(n_side);
        for (seq, &is_after) in order.iter().enumerate() {
            let mut rec = sample_correlated_run(&mut rng, seq, is_after, drift_per_run, target);
            if matches!(mode, OrderMode::None) {
                rec.guest_start_ns = None;
            }
            if is_after {
                after.push(rec);
            } else {
                before.push(rec);
            }
        }
        let report = compare_runs(&before, &after, opts);
        let is_null = matches!(target, ShiftTarget::None);
        let hit = |v: MetricVerdict| {
            if is_null {
                matches!(v, MetricVerdict::Slower | MetricVerdict::Faster)
            } else {
                v == MetricVerdict::Slower
            }
        };
        if report.metrics.iter().any(|m| hit(m.verdict)) {
            c.any_flagged += 1;
        }
        if report.metrics.iter().any(|m| m.metric == MetricId::FrameP50Ms && hit(m.verdict)) {
            c.p50_flagged += 1;
        }
        if report.metrics.iter().any(|m| m.metric == MetricId::FrameP95Ms && hit(m.verdict)) {
            c.p95_flagged += 1;
        }
        if report.warnings.iter().any(|w| w.kind == WarningKind::BlockedRunOrder) {
            c.blocked_warned += 1;
        }
    }
    c
}

const TRIALS: usize = 2_000;

fn pct(x: usize) -> f64 {
    x as f64 * 100.0 / TRIALS as f64
}

fn check_null_and_drift(n: usize) {
    let null_c = run_cell(0xA100 + n as u64, TRIALS, n, 0.0, OrderMode::None, ShiftTarget::None);
    let fwer = pct(null_c.any_flagged);
    assert!(fwer < 5.0, "n={n}: correlated null FWER {fwer:.2}% exceeded 5%");

    let blk_c = run_cell(0xD100 + n as u64, TRIALS, n, 0.01, OrderMode::Blocked, ShiftTarget::None);
    assert_eq!(blk_c.blocked_warned, TRIALS, "n={n}: blocked order must warn on 100% of runs");

    let int_c = run_cell(0xD200 + n as u64, TRIALS, n, 0.01, OrderMode::InterleavedAbba, ShiftTarget::None);
    assert_eq!(int_c.blocked_warned, 0, "n={n}: interleaved order must never emit blocked warning");
    let int_fwer = pct(int_c.any_flagged);
    assert!(int_fwer < 5.0, "n={n}: interleaved drift FWER {int_fwer:.2}% exceeded 5%");

    eprintln!(
        "  n={n} null/drift: null={fwer:.2}% | drift-blocked={:.2}% (warn 100%) | drift-ABBA={int_fwer:.2}%",
        pct(blk_c.any_flagged)
    );
}

fn check_power(n: usize) {
    let mut parts = Vec::new();
    for &shift in &[5u32, 10, 20] {
        let s = f64::from(shift) / 100.0;
        let all_c = run_cell(
            0xE000 + n as u64 * 100 + u64::from(shift),
            TRIALS,
            n,
            0.0,
            OrderMode::None,
            ShiftTarget::All(s),
        );
        let p50_only = run_cell(
            0xF000 + n as u64 * 100 + u64::from(shift),
            TRIALS,
            n,
            0.0,
            OrderMode::None,
            ShiftTarget::OnlyP50(s),
        );
        let p95_only = if n >= 6 {
            run_cell(
                0xF500 + n as u64 * 100 + u64::from(shift),
                TRIALS,
                n,
                0.0,
                OrderMode::None,
                ShiftTarget::OnlyP95(s),
            )
        } else {
            SimCounts { any_flagged: 0, p50_flagged: 0, p95_flagged: 0, blocked_warned: 0 }
        };

        if n < 6 {
            assert_eq!(all_c.p95_flagged, 0);
            assert!(pct(all_c.p50_flagged) > 90.0, "n={n} +{shift}% p50 power too low");
        } else if shift >= 10 {
            assert!(pct(all_c.p50_flagged) > 98.0, "n={n} +{shift}% p50 power too low");
            assert!(pct(all_c.p95_flagged) > 95.0, "n={n} +{shift}% p95 power too low");
        }

        parts.push(format!(
            "+{shift}%: p50={:.1}% (solo {:.1}%), p95={:.1}% (solo {:.1}%)",
            pct(all_c.p50_flagged),
            pct(p50_only.p50_flagged),
            pct(all_c.p95_flagged),
            pct(p95_only.p95_flagged),
        ));
    }
    eprintln!("  n={n} power:      {}", parts.join(" | "));
}

#[test]
fn correlated_sim_n3_and_n4() {
    let c3 = run_cell(0x3001, TRIALS, 3, 0.0, OrderMode::None, ShiftTarget::All(0.20));
    assert_eq!(c3.any_flagged, 0, "n=3 must never flag metrics");
    check_null_and_drift(4);
    check_power(4);
}

#[test]
fn correlated_sim_n5() {
    check_null_and_drift(5);
    check_power(5);
}

#[test]
fn correlated_sim_n6() {
    check_null_and_drift(6);
    check_power(6);
}

#[test]
fn correlated_sim_n8_null_and_drift() {
    check_null_and_drift(8);
}

#[test]
fn correlated_sim_n8_power() {
    check_power(8);
}
