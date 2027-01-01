// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Monte Carlo calibration and verification of `guesthouse-lens-compare`:
//! - 2,000 simulated pairs of sides under H0 (no true change) with real-run noise spreads:
//!   verifies that false `slower`/`faster` across ALL metrics together stay strictly under 5 %.
//! - 2,000 simulated pairs of sides with real changes of 5 %, 10 %, and 20 % for 3, 5, 6, and 8
//!   runs a side: verifies detection power and prints exact numbers for documentation.

use guesthouse_lens_compare::{
    CompareOptions, CompareVerdict, LensDepth, MetricId, MetricVerdict, RunRecord, compare_runs,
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
        // Uniform in (0, 1) excluding 0 so ln() is always finite.
        ((self.next_u64() >> 11) as f64 + 0.5) * (1.0 / (1u64 << 53) as f64)
    }

    fn normal(&mut self) -> f64 {
        let u1 = self.next_f64();
        let u2 = self.next_f64();
        (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
    }

    /// Log-normal sample with median `med` and multiplicative spread `cv` (approximate CV).
    fn log_normal(&mut self, med: f64, cv: f64) -> f64 {
        med * (cv * self.normal()).exp()
    }
}

/// Real noise spreads (CV) observed in Guesthouse Lens captures (`lens-w2a` and `lens-w3`):
/// - `frame_p50_ms`: 1.0 % (observed 0.7..1.1 % in bmi11 / ab.jsonl)
/// - `frame_p95_ms`: 2.5 % (observed 1.1..4.2 % in bmi11 / presentq / ab.jsonl)
/// - `frame_max_ms`: 25.0 % (observed 21..35 % in bmi11 / presentq)
/// - `fps`:          2.0 % (observed 1.7..2.3 % in ab.jsonl)
/// - `peak_vram_mb`: 2.0 % (observed 0.1..4.6 % in bmi11 / presentq)
/// - `duration_ms`:  1.3 % (observed 0.3..1.3 % warm in pq.jsonl / presentq)
/// - `gpu_frame_ms`: 1.5 % (typical GPU pass time noise)
/// - `busiest_ms`:   2.0 % (CPU thread time noise)
/// - `pipe_build`:  15.0 % (warm shader pipeline cache noise)
fn sample_run(rng: &mut Rng, idx: usize, shift_frac: f64, full_nine_metrics: bool) -> RunRecord {
    let mult = 1.0 + shift_frac;
    let p50 = rng.log_normal(9.5 * mult, 0.010);
    let p95 = rng.log_normal(11.0 * mult, 0.025);
    let max_ms = rng.log_normal(45.0 * mult, 0.25);
    // Higher FPS is better, so a slowdown by `mult` divides FPS by `mult`.
    let fps = rng.log_normal(105.0 / mult, 0.020);
    let vram = rng.log_normal(1800.0 * mult, 0.020);
    let dur = rng.log_normal(16_500.0 * mult, 0.013);

    RunRecord {
        label: format!("sim_{idx}.json"),
        program: Some("bench.exe".into()),
        depth: LensDepth::Light,
        has_host_lens: full_nine_metrics,
        vram_origin: None,
        frame_p50_ms: Some(p50),
        frame_p95_ms: Some(p95),
        frame_max_ms: Some(max_ms),
        fps: Some(fps),
        fps_from_frame_times: true,
        slow_frames_per_min: None,
        gpu_frame_ms: full_nine_metrics.then(|| rng.log_normal(7.5 * mult, 0.015)),
        busiest_thread_ms: full_nine_metrics.then(|| rng.log_normal(4.2 * mult, 0.020)),
        pipeline_wait_ms: None,
        pipeline_build_ms: full_nine_metrics.then(|| rng.log_normal(20.0 * mult, 0.15)),
        peak_vram_mb: Some(vram),
        duration_ms: Some(dur),
        signal: Some("quiet".into()),
        exit_code: Some(0),
        exec_error: None,
        faults_total: 0,
        fault_kinds: BTreeMap::new(),
        refused_pipelines: None,
        bound: None,
        hotspots: Vec::new(),
        events_dropped: 0,
        status_incomplete: false,
        guest_start_ns: None,
    }
}

struct SimResult {
    any_detected: usize,
    p50_detected: usize,
    p95_detected: usize,
    fps_detected: usize,
    dur_detected: usize,
}

fn simulate(seed: u64, trials: usize, n_side: usize, shift_frac: f64, full_nine: bool) -> SimResult {
    let mut rng = Rng(seed);
    let opts = CompareOptions::default();
    let mut res =
        SimResult { any_detected: 0, p50_detected: 0, p95_detected: 0, fps_detected: 0, dur_detected: 0 };

    for _ in 0..trials {
        let before: Vec<RunRecord> = (0..n_side).map(|i| sample_run(&mut rng, i, 0.0, full_nine)).collect();
        let after: Vec<RunRecord> =
            (0..n_side).map(|i| sample_run(&mut rng, i, shift_frac, full_nine)).collect();
        let report = compare_runs(&before, &after, opts);
        let any =
            report.metrics.iter().any(|m| matches!(m.verdict, MetricVerdict::Slower | MetricVerdict::Faster));
        if any {
            res.any_detected += 1;
        }
        for m in &report.metrics {
            let hit = if shift_frac == 0.0 {
                matches!(m.verdict, MetricVerdict::Slower | MetricVerdict::Faster)
            } else {
                m.verdict == MetricVerdict::Slower
            };
            if hit {
                match m.metric {
                    MetricId::FrameP50Ms => res.p50_detected += 1,
                    MetricId::FrameP95Ms => res.p95_detected += 1,
                    MetricId::Fps => res.fps_detected += 1,
                    MetricId::DurationMs => res.dur_detected += 1,
                    _ => {}
                }
            }
        }
    }
    res
}

#[test]
fn monte_carlo_false_positives_under_5_pct_and_power_calibration() {
    const TRIALS: usize = 2_000;

    for (profile_name, full_nine) in [("6-metric profile", false), ("9-metric profile", true)] {
        eprintln!("\n=== {profile_name} ({TRIALS} pairs/cell, real-run spreads) ===");
        for &n in &[3usize, 5, 6, 8] {
            let null_res =
                simulate(0xA11CE + (n as u64) * 100 + u64::from(full_nine), TRIALS, n, 0.0, full_nine);
            let fwer = null_res.any_detected as f64 / TRIALS as f64;
            assert!(
                fwer < 0.05,
                "{profile_name} n={n}: family-wise false positive rate {:.2}% exceeded 5%",
                fwer * 100.0
            );

            let mut parts = vec![format!("null FWER={:.2}%", fwer * 100.0)];
            for &pct in &[5u32, 10, 20] {
                let r = simulate(
                    0xB0B0 + (n as u64) * 1000 + u64::from(pct) * 10 + u64::from(full_nine),
                    TRIALS,
                    n,
                    f64::from(pct) / 100.0,
                    full_nine,
                );
                let any_p = r.any_detected as f64 / TRIALS as f64 * 100.0;
                let p50_p = r.p50_detected as f64 / TRIALS as f64 * 100.0;
                let p95_p = r.p95_detected as f64 / TRIALS as f64 * 100.0;
                let fps_p = r.fps_detected as f64 / TRIALS as f64 * 100.0;
                let dur_p = r.dur_detected as f64 / TRIALS as f64 * 100.0;
                parts.push(format!(
                    "+{pct}%: any={any_p:.1}% (p50={p50_p:.1}%, p95={p95_p:.1}%, fps={fps_p:.1}%, dur={dur_p:.1}%)"
                ));

                // Sanity assertions on expected statistical behavior:
                if n == 3 {
                    assert_eq!(
                        r.any_detected, 0,
                        "n=3 must never falsely or prematurely reject at alpha=0.05"
                    );
                }
                if !full_nine && n == 5 && pct >= 10 {
                    assert!(p50_p > 95.0, "6-metric n=5 +{pct}% p50 power too low: {p50_p:.1}%");
                }
                if n >= 6 && pct >= 10 {
                    assert!(p50_p > 98.0, "{profile_name} n={n} +{pct}% p50 power too low: {p50_p:.1}%");
                }
                if n == 8 && pct == 5 {
                    assert!(p50_p > 98.0, "{profile_name} n=8 +5% p50 power too low: {p50_p:.1}%");
                }
            }
            eprintln!("  n={n}: {}", parts.join(" | "));
        }
    }

    // Also verify a single-metric 2,000-trial null check (exit_code == 1 or Faster < 5%).
    let mut rng = Rng(0xC0FFEE);
    let mut single_fp = 0usize;
    for _ in 0..TRIALS {
        let make = |rng: &mut Rng| {
            (0..5)
                .map(|i| RunRecord {
                    label: format!("s{i}"),
                    program: Some("app.exe".into()),
                    depth: LensDepth::None,
                    has_host_lens: false,
                    vram_origin: None,
                    frame_p50_ms: None,
                    frame_p95_ms: None,
                    frame_max_ms: None,
                    fps: None,
                    fps_from_frame_times: false,
                    slow_frames_per_min: None,
                    gpu_frame_ms: None,
                    busiest_thread_ms: None,
                    pipeline_wait_ms: None,
                    pipeline_build_ms: None,
                    peak_vram_mb: None,
                    duration_ms: Some(rng.log_normal(16_500.0, 0.03)),
                    signal: None,
                    exit_code: Some(0),
                    exec_error: None,
                    faults_total: 0,
                    fault_kinds: BTreeMap::new(),
                    refused_pipelines: None,
                    bound: None,
                    hotspots: Vec::new(),
                    events_dropped: 0,
                    status_incomplete: false,
                    guest_start_ns: None,
                })
                .collect::<Vec<_>>()
        };
        let b = make(&mut rng);
        let a = make(&mut rng);
        let rep = compare_runs(&b, &a, CompareOptions::default());
        if matches!(rep.verdict, CompareVerdict::Slower | CompareVerdict::Faster) {
            single_fp += 1;
        }
    }
    let single_fpr = single_fp as f64 / TRIALS as f64;
    eprintln!("  single-metric n=5 (CV=3%) null FPR = {:.2}%", single_fpr * 100.0);
    assert!(single_fpr < 0.05, "single-metric null FPR {:.2}% >= 5%", single_fpr * 100.0);
}
