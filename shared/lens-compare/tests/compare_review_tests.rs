// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Targeted regression tests for every statistical, parsing, overflow, fact-attribution,
//! time-basis, and run-order review finding and policy decision.

use base64::Engine;
use guesthouse_lens_compare::stats::{
    ALPHA, hodges_lehmann, mann_whitney_exact, median_sorted, summarize_spread,
};
use guesthouse_lens_compare::{
    CompareError, CompareOptions, CompareVerdict, FamilyPolicy, MetricId, MetricVerdict, ParseRunError,
    WarningKind, WorseBy, compare_runs, format_compare_text, parse_run_json, try_compare_runs,
};
use serde_json::json;

fn encode_uleb128(vals: &[u64]) -> String {
    let mut bytes = Vec::new();
    for &v in vals {
        let mut cur = v;
        loop {
            let mut b = (cur & 0x7f) as u8;
            cur >>= 7;
            if cur != 0 {
                b |= 0x80;
            }
            bytes.push(b);
            if cur == 0 {
                break;
            }
        }
    }
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn minimal_frame_run(
    label: &str,
    p50: f64,
    p95: f64,
    dur_ms: u64,
    start_ns: Option<u64>,
) -> guesthouse_lens_compare::RunRecord {
    let mut obj = json!({
        "exit_code": 0,
        "error": null,
        "duration_ms": dur_ms,
        "lens_digest": {
            "signal": "quiet",
            "run_id": format!("r-{label}"),
            "own_frame": "bench.exe+0x1",
            "frames": {"count": 100, "p50_ms": p50, "p95_ms": p95, "max_ms": p95 * 1.2, "spikes": 0}
        },
        "lens_events": []
    });
    if let Some(ts) = start_ns {
        obj["clock_sync"] = json!({"guest_start_ns": ts, "guest_end_ns": ts + dur_ms * 1_000_000});
    }
    parse_run_json(label, &obj.to_string()).unwrap()
}

#[test]
fn must_fix_1_partial_frame_times_and_old_vs_new_guest_use_common_time_basis() {
    // Full 100 intervals (1s active drawing, 2s total duration, 2 spikes) vs only first 50 intervals.
    let mut full_deltas = vec![10_000u64; 50];
    full_deltas.extend([8_750u64; 48]);
    full_deltas.extend([40_000u64; 2]);
    let half_deltas = vec![10_000u64; 50];

    let make = |label: &str, deltas: Option<&[u64]>, count_field: Option<u64>| {
        let mut events = Vec::new();
        if let Some(d) = deltas {
            events.push(json!({
                "kind": "frame.times",
                "source": "guest",
                "data": {
                    "pid": 10,
                    "first": 0,
                    "from_qpc": 1000,
                    "count": count_field.unwrap_or(d.len() as u64),
                    "unit_ns": 1000,
                    "deltas": encode_uleb128(d)
                }
            }));
        }
        let obj = json!({
            "exit_code": 0,
            "duration_ms": 2000,
            "lens_digest": {
                "signal": "quiet",
                "frames": {"count": 100, "p50_ms": 10.0, "p95_ms": 10.0, "max_ms": 40.0, "spikes": 2}
            },
            "lens_events": events
        });
        parse_run_json(label, &obj.to_string()).unwrap()
    };

    // 1. Half-coverage AFTER must NOT double slow_frames_per_min or return Slower.
    let before: Vec<_> = (0..6).map(|i| make(&format!("b{i}"), Some(&full_deltas), None)).collect();
    let after_half: Vec<_> = (0..6).map(|i| make(&format!("a{i}"), Some(&half_deltas), None)).collect();
    let rep = compare_runs(&before, &after_half, CompareOptions::default());
    assert_ne!(rep.verdict, CompareVerdict::Slower);
    assert!(rep.warnings.iter().any(|w| w.kind == WarningKind::PartialFrameTimes));
    assert!(rep.warnings.iter().any(|w| w.kind == WarningKind::MixedTimeBasis));
    let slow_m = rep.metrics.iter().find(|m| m.metric == MetricId::SlowFramesPerMin).unwrap();
    assert!((slow_m.before.median - slow_m.after.median).abs() < 1e-6);

    // 2. Old guest (no frame.times) vs new guest (with frame.times) uses common duration_ms basis
    //    and warns instead of reporting fake 100 -> 50 fps regression.
    let after_old: Vec<_> = (0..6).map(|i| make(&format!("o{i}"), None, None)).collect();
    let rep_old = compare_runs(&before, &after_old, CompareOptions::default());
    assert_ne!(rep_old.verdict, CompareVerdict::Slower);
    assert!(rep_old.warnings.iter().any(|w| w.kind == WarningKind::MixedTimeBasis));
    let fps_m = rep_old.metrics.iter().find(|m| m.metric == MetricId::Fps).unwrap();
    assert!((fps_m.before.median - fps_m.after.median).abs() < 1e-6);

    // 3. Even if frames omit p50_ms at n=4 (PrimaryOnly), primary falls back cleanly to duration_ms.
    let mut b4_nop50 = before[..4].to_vec();
    let mut a4_nop50 = after_old[..4].to_vec();
    for r in b4_nop50.iter_mut().chain(a4_nop50.iter_mut()) {
        r.frame_p50_ms = None;
    }
    let rep_nop50 = compare_runs(&b4_nop50, &a4_nop50, CompareOptions::default());
    assert_eq!(rep_nop50.verdict, CompareVerdict::Same);
    let dur_m = rep_nop50.metrics.iter().find(|m| m.metric == MetricId::DurationMs).unwrap();
    assert_eq!(dur_m.verdict, MetricVerdict::Same);
}

#[test]
fn must_fix_2_missing_frames_regresses_and_open_metric_or_missing_metric_blocks_same() {
    // 1. Losing frames altogether while duration_ms matches must exit 1 (`worse_by: "facts"`), not 0!
    let before: Vec<_> =
        (0..4).map(|i| minimal_frame_run(&format!("b{i}"), 10.0, 11.0, 1000, None)).collect();
    let after_no_frames: Vec<_> = (0..4)
        .map(|i| {
            let obj = json!({
                "exit_code": 0,
                "duration_ms": 1000,
                "lens_digest": {"signal": "quiet", "run_id": format!("a{i}"), "frames": null},
                "lens_events": []
            });
            parse_run_json(format!("a{i}"), &obj.to_string()).unwrap()
        })
        .collect();
    let rep = compare_runs(&before, &after_no_frames, CompareOptions::default());
    assert_eq!(rep.verdict, CompareVerdict::Slower);
    assert_eq!(rep.worse_by, Some(WorseBy::Facts));
    assert_eq!(rep.exit_code, 1);
    assert!(rep.facts.frames_lost);
    assert!(!rep.missing_metrics.is_empty());
    assert!(rep.summary.contains("frames missing in 4 of 4 runs"), "summary: {}", rep.summary);

    // 2. Unresolved p95 (+900% at n=6 where p95 is only on 3 runs -> unclear) blocks overall Same!
    let mut b6: Vec<_> =
        (0..6).map(|i| minimal_frame_run(&format!("b{i}"), 10.0, 12.0, 1000, None)).collect();
    let mut a6: Vec<_> =
        (0..6).map(|i| minimal_frame_run(&format!("a{i}"), 10.0, 120.0, 1000, None)).collect();
    for i in 0..6 {
        b6[i].frame_max_ms = Some(150.0);
        a6[i].frame_max_ms = Some(150.0);
    }
    for i in 3..6 {
        b6[i].frame_p95_ms = None;
        a6[i].frame_p95_ms = None;
    }
    let rep_open = compare_runs(&b6, &a6, CompareOptions::default());
    assert_eq!(rep_open.verdict, CompareVerdict::Unclear);
    assert_eq!(rep_open.exit_code, 2);
    assert!(rep_open.summary.contains("frame p95"), "summary should name open metric: {}", rep_open.summary);

    // 3. One-sided missing optional metric (e.g. peak_vram_mb only on BEFORE) blocks overall Same.
    let mut b4: Vec<_> =
        (0..4).map(|i| minimal_frame_run(&format!("mb{i}"), 10.0, 11.0, 1000, None)).collect();
    let a4: Vec<_> = (0..4).map(|i| minimal_frame_run(&format!("ma{i}"), 10.0, 11.0, 1000, None)).collect();
    for r in &mut b4 {
        r.peak_vram_mb = Some(1500.0);
    }
    let rep_miss = compare_runs(&b4, &a4, CompareOptions::default());
    assert_eq!(rep_miss.verdict, CompareVerdict::Unclear);
    assert_eq!(rep_miss.exit_code, 2);
    assert!(rep_miss.missing_metrics.iter().any(|m| m.metric == MetricId::PeakVramMb));
    assert!(rep_miss.summary.contains("peak VRAM"));
}

#[test]
fn must_fix_3_and_small_3_saturating_counters_and_extreme_f64_medians_never_panic_or_overflow() {
    let max_u64 = u64::MAX;
    let d1 = encode_uleb128(&[max_u64]);
    let make_huge = |label: &str, count_a: u64, count_b: u64| {
        let obj = json!({
            "exit_code": 0,
            "duration_ms": 1000,
            "lens_events_dropped": count_a,
            "lens_digest": {"signal": "render_fault", "faults": count_a},
            "lens_events": [
                {"kind": "render.fault", "source": "guest", "data": {"what": "oom", "count": count_a}},
                {"kind": "render.fault", "source": "guest", "data": {"what": "oom", "count": count_b}},
                {"kind": "gpu.fault", "source": "host", "data": {"reason": "metal_err", "times": count_a}},
                {"kind": "gpu.queue_stall", "source": "host", "data": {"reason": "metal_hang", "times": count_a}},
                {"kind": "frame.times", "source": "guest", "data": {"pid": 1, "first": 0, "count": 1, "unit_ns": max_u64, "deltas": d1}},
                {"kind": "frame.times", "source": "guest", "data": {"pid": 1, "first": 1, "count": 1, "unit_ns": max_u64, "deltas": d1}},
            ]
        });
        parse_run_json(label, &obj.to_string()).unwrap()
    };

    let b = vec![make_huge("b1", max_u64, 1), make_huge("b2", 1, 1)];
    let a = vec![make_huge("a1", max_u64, 1), make_huge("a2", 1, 1)];
    assert_eq!(b[0].faults_total, u64::MAX);
    assert_eq!(b[0].fault_kinds["oom"], u64::MAX);
    let rep = compare_runs(&b, &a, CompareOptions::default());
    assert_eq!(rep.facts.before.faults_total, u64::MAX);
    assert_eq!(rep.facts.before.fault_kinds["oom"], u64::MAX);
    assert!(rep.warnings.iter().any(|w| w.kind == WarningKind::EventsLost));

    // Extreme finite f64 values (1e308) must produce finite medians and finite JSON (never inf/null).
    assert_eq!(median_sorted(&[1e308, 1e308]), 1e308);
    let sp = summarize_spread(&[1e308, 1e308, 1e308, 1e308]);
    assert!(sp.median.is_finite() && sp.iqr.is_finite() && sp.mad.is_finite());
    assert_eq!(sp.median, 1e308);
}

#[test]
fn decision_1_family_policy_by_sample_size_and_holm_eligibility() {
    // 1. Below 4 runs (e.g. 2 vs 5 identical or 3 vs 3): ALWAYS BelowMinimum -> Unclear (never Same!).
    let b2: Vec<_> = (0..2).map(|i| minimal_frame_run(&format!("b2_{i}"), 10.0, 11.0, 1000, None)).collect();
    let a5: Vec<_> = (0..5).map(|i| minimal_frame_run(&format!("a5_{i}"), 10.0, 11.0, 1000, None)).collect();
    let rep_2v5 = compare_runs(&b2, &a5, CompareOptions::default());
    assert_eq!(rep_2v5.family_policy, FamilyPolicy::BelowMinimum);
    assert_eq!(rep_2v5.verdict, CompareVerdict::Unclear);
    assert!(rep_2v5.metrics.iter().all(|m| m.verdict == MetricVerdict::Unclear));

    let b3: Vec<_> =
        (0..3).map(|i| minimal_frame_run(&format!("b3_{i}"), 100.0, 110.0, 1000, None)).collect();
    let a3: Vec<_> =
        (0..3).map(|i| minimal_frame_run(&format!("a3_{i}"), 103.0, 113.0, 1000, None)).collect();
    let rep_3v3 = compare_runs(&b3, &a3, CompareOptions::default());
    assert_eq!(rep_3v3.family_policy, FamilyPolicy::BelowMinimum);
    assert_eq!(rep_3v3.verdict, CompareVerdict::Unclear);

    // 2. 4 or 5 runs/side: PrimaryOnly (p50 tested alone at 0.05; others NotJudged "needs 6 runs a side").
    let b4: Vec<_> = (0..4).map(|i| minimal_frame_run(&format!("b4_{i}"), 10.0, 12.0, 1000, None)).collect();
    let a4: Vec<_> = (0..4).map(|i| minimal_frame_run(&format!("a4_{i}"), 12.0, 20.0, 1200, None)).collect();
    let rep_4v4 = compare_runs(&b4, &a4, CompareOptions::default());
    assert_eq!(rep_4v4.family_policy, FamilyPolicy::PrimaryOnly);
    assert_eq!(rep_4v4.verdict, CompareVerdict::Slower);
    assert_eq!(rep_4v4.active_metrics_tested, 1);
    let p50 = rep_4v4.metrics.iter().find(|m| m.metric == MetricId::FrameP50Ms).unwrap();
    assert_eq!(p50.verdict, MetricVerdict::Slower);
    assert!((p50.p_adjusted.unwrap() - 2.0 / 70.0).abs() < 1e-12);
    for m in rep_4v4.metrics.iter().filter(|m| m.metric != MetricId::FrameP50Ms) {
        assert_eq!(m.verdict, MetricVerdict::NotJudged);
        assert_eq!(m.not_judged_reason.as_deref(), Some("needs 6 runs a side"));
        assert!(m.p_adjusted.is_none());
    }

    // Without frames, 4 runs/side makes duration_ms the sole primary metric.
    let make_dur = |label: &str, dur: u64| {
        parse_run_json(label, &json!({"exit_code": 0, "duration_ms": dur}).to_string()).unwrap()
    };
    let db4: Vec<_> = (0..4).map(|i| make_dur(&format!("db{i}"), 1000)).collect();
    let da4: Vec<_> = (0..4).map(|i| make_dur(&format!("da{i}"), 1200)).collect();
    let rep_dur = compare_runs(&db4, &da4, CompareOptions::default());
    assert_eq!(rep_dur.family_policy, FamilyPolicy::PrimaryOnly);
    assert_eq!(rep_dur.verdict, CompareVerdict::Slower);
    assert_eq!(rep_dur.metrics[0].metric, MetricId::DurationMs);
    assert_eq!(rep_dur.metrics[0].verdict, MetricVerdict::Slower);

    // 3. Holm eligibility at n >= 6: sparse untestable metric (1 vs 1) MUST NOT inflate Holm's divisor.
    let mut hb: Vec<_> =
        (0..6).map(|i| minimal_frame_run(&format!("hb{i}"), 10.0, 12.0, 1000, None)).collect();
    let mut ha: Vec<_> =
        (0..6).map(|i| minimal_frame_run(&format!("ha{i}"), 20.0, 12.0, 1000, None)).collect();
    for i in 0..6 {
        hb[i].frame_max_ms = Some(20.0);
        ha[i].frame_max_ms = Some(20.0);
        hb[i].frame_p95_ms = (i == 0).then_some(12.0);
        ha[i].frame_p95_ms = (i == 0).then_some(24.0);
    }
    let rep_holm = compare_runs(&hb, &ha, CompareOptions::default());
    assert_eq!(rep_holm.family_policy, FamilyPolicy::HolmAll);
    // Only FrameP50Ms varies with >=4 runs (others constant, p95 has n=1 -> excluded from divisor).
    assert_eq!(rep_holm.active_metrics_tested, 1);
    let p50_h = rep_holm.metrics.iter().find(|m| m.metric == MetricId::FrameP50Ms).unwrap();
    assert!((p50_h.p_adjusted.unwrap() - p50_h.p_value).abs() < 1e-12);
    assert_eq!(p50_h.verdict, MetricVerdict::Slower);
}

#[test]
fn decision_2_strict_equivalence_zero_baseline_and_tie_consistent_ci() {
    // 1. Strict equivalence at boundary: [100]*4 vs [100,100,103,103] has pct_ci = [0, 3] closed -> Unclear!
    let b4: Vec<_> = (0..4).map(|i| minimal_frame_run(&format!("eb{i}"), 100.0, 110.0, 1000, None)).collect();
    let a4_edge: Vec<_> = [100.0, 100.0, 103.0, 103.0]
        .iter()
        .enumerate()
        .map(|(i, &v)| minimal_frame_run(&format!("ea{i}"), v, 110.0, 1000, None))
        .collect();
    let rep_edge = compare_runs(&b4, &a4_edge, CompareOptions { min_change_pct: 3.0 });
    assert_eq!(rep_edge.metrics[0].verdict, MetricVerdict::Unclear);
    assert_eq!(rep_edge.verdict, CompareVerdict::Unclear);

    // Strictly inside (-3%, +3%): [100]*4 vs [102.9]*4 -> Same!
    let a4_in: Vec<_> =
        (0..4).map(|i| minimal_frame_run(&format!("ei{i}"), 102.9, 110.0, 1000, None)).collect();
    let rep_in = compare_runs(&b4, &a4_in, CompareOptions { min_change_pct: 3.0 });
    assert_eq!(rep_in.metrics[0].verdict, MetricVerdict::Same);
    assert_eq!(rep_in.verdict, CompareVerdict::Same);

    // 2. Zero baseline at --min-change 0: 0 vs 0.4 ms must NOT return Same (no hidden 0.5 ms floor!).
    let make_wait = |label: &str, wait_ms: f64| {
        let obj = json!({
            "exit_code": 0,
            "duration_ms": 1000,
            "lens_digest": {"signal": "quiet"},
            "lens_events": [
                {"kind": "gpu.pipelines", "source": "host", "data": {"wait_ms": wait_ms, "refused": 0}}
            ]
        });
        parse_run_json(label, &obj.to_string()).unwrap()
    };
    let wb: Vec<_> = (0..6).map(|i| make_wait(&format!("wb{i}"), 0.0)).collect();
    let wa: Vec<_> = (0..6).map(|i| make_wait(&format!("wa{i}"), 0.4)).collect();
    let rep_zero = compare_runs(&wb, &wa, CompareOptions { min_change_pct: 0.0 });
    let wait_m = rep_zero.metrics.iter().find(|m| m.metric == MetricId::PipelineWaitMs).unwrap();
    assert_eq!(wait_m.verdict, MetricVerdict::Slower);
    assert_eq!(rep_zero.verdict, CompareVerdict::Slower);

    // 3. Reviewer's exact tie case: [100]*5 vs [100,110,110,110,110] -> p = 0.047619 AND CI excludes 0!
    let tb = [100.0, 100.0, 100.0, 100.0, 100.0];
    let ta = [100.0, 110.0, 110.0, 110.0, 110.0];
    let mw = mann_whitney_exact(&tb, &ta);
    let hl = hodges_lehmann(&tb, &ta);
    assert!(mw.p_value <= ALPHA);
    assert!(hl.excludes_zero(), "tie-inverted CI must agree with p={}: {hl:?}", mw.p_value);
    assert!((hl.diff_ci_low - 10.0).abs() < 1e-9 && (hl.diff_ci_high - 10.0).abs() < 1e-9);

    // 4. Exhaustive tie-concordance check across diverse tied samples for n = 4, 5, 6, 8.
    let mut seed = 0x5EED_CAFEu64;
    let mut next_val = || -> f64 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((seed >> 40) % 5) as f64 * 0.1 + 10.0
    };
    for &n in &[4usize, 5, 6, 8] {
        for _ in 0..300 {
            let xs: Vec<f64> = (0..n).map(|_| next_val()).collect();
            let ys: Vec<f64> = (0..n).map(|_| next_val()).collect();
            let mw = mann_whitney_exact(&xs, &ys);
            let hl = hodges_lehmann(&xs, &ys);
            let sig = mw.p_value <= ALPHA + 1e-15;
            assert_eq!(
                sig,
                hl.excludes_zero(),
                "CI/test contradiction on xs={xs:?} ys={ys:?}: p={} hl={hl:?}",
                mw.p_value
            );
        }
    }

    // 5. runs_needed_per_side must never recommend <= n_cur (near-margin n=5 case) and m+n>60 marks approximate.
    let nb5: Vec<_> = [100.0, 100.0, 100.0, 100.0, 101.0]
        .iter()
        .enumerate()
        .map(|(i, &v)| minimal_frame_run(&format!("n5b{i}"), v, 110.0, 1000, None))
        .collect();
    let na5: Vec<_> = [102.0, 102.0, 102.0, 103.0, 105.0]
        .iter()
        .enumerate()
        .map(|(i, &v)| minimal_frame_run(&format!("n5a{i}"), v, 110.0, 1000, None))
        .collect();
    let rep_near = compare_runs(&nb5, &na5, CompareOptions::default());
    let p50_n = rep_near.metrics.iter().find(|m| m.metric == MetricId::FrameP50Ms).unwrap();
    assert_eq!(p50_n.verdict, MetricVerdict::Unclear);
    assert!(p50_n.runs_needed_per_side.unwrap() > 5, "must advise > 5, got {:?}", p50_n.runs_needed_per_side);

    // 30 vs 31 -> m + n = 61 > 60 -> approximate = true and `[approx]` in text.
    let big_b: Vec<_> = (0..30)
        .map(|i| minimal_frame_run(&format!("bb{i}"), 10.0 + i as f64 * 0.01, 11.0, 1000, None))
        .collect();
    let big_a: Vec<_> = (0..31)
        .map(|i| minimal_frame_run(&format!("ba{i}"), 20.0 + i as f64 * 0.01, 21.0, 2000, None))
        .collect();
    let rep_big = compare_runs(&big_b, &big_a, CompareOptions::default());
    assert!(rep_big.metrics[0].approximate);
    assert!(format_compare_text(&rep_big).contains("[approx]"));
}

#[test]
fn decision_3_hard_facts_chance_caveat_kosm_close_timeout_and_envelope_validation() {
    // 1. kosm_close_timeout & reader_fence_timeout are NOT hard faults -> must not trigger exit 1.
    let make_stall = |label: &str, reason: Option<&str>| {
        let mut events = Vec::new();
        if let Some(r) = reason {
            events.push(
                json!({"kind": "gpu.queue_stall", "source": "host", "data": {"reason": r, "times": 1}}),
            );
        }
        let obj = json!({
            "exit_code": 0,
            "duration_ms": 1000,
            "lens_digest": {"signal": "quiet", "frames": {"count": 100, "p50_ms": 10.0, "p95_ms": 10.5, "max_ms": 12.0, "spikes": 0}},
            "lens_events": events
        });
        parse_run_json(label, &obj.to_string()).unwrap()
    };
    let b4: Vec<_> = (0..4).map(|i| make_stall(&format!("kb{i}"), None)).collect();
    let mut a4: Vec<_> = (0..4).map(|i| make_stall(&format!("ka{i}"), None)).collect();
    a4[0] = make_stall("ka0", Some("kosm_close_timeout"));
    a4[1] = make_stall("ka1", Some("reader_fence_timeout"));
    let rep_benign = compare_runs(&b4, &a4, CompareOptions::default());
    assert_eq!(rep_benign.verdict, CompareVerdict::Same);
    assert_eq!(rep_benign.exit_code, 0);
    assert!(!rep_benign.facts.faults_worse);

    // 2. Single refused pipeline in 1 of 4 AFTER runs while frame_stall cleared to quiet:
    //    must report refused pipeline (NOT frame_stall -> quiet!), worse_by = "facts", and chance caveat!
    let make_ref = |label: &str, sig: &str, refused: u64| {
        let obj = json!({
            "exit_code": 0,
            "duration_ms": 1000,
            "lens_digest": {"signal": sig, "frames": {"count": 100, "p50_ms": 10.0, "p95_ms": 10.5, "max_ms": 12.0, "spikes": 0}},
            "lens_events": [{"kind": "gpu.pipelines", "source": "host", "data": {"refused": refused}}]
        });
        parse_run_json(label, &obj.to_string()).unwrap()
    };
    let rb: Vec<_> = (0..4).map(|i| make_ref(&format!("rb{i}"), "frame_stall", 0)).collect();
    let ra = vec![
        make_ref("ra0", "quiet", 1),
        make_ref("ra1", "quiet", 0),
        make_ref("ra2", "quiet", 0),
        make_ref("ra3", "quiet", 0),
    ];
    let rep_ref = compare_runs(&rb, &ra, CompareOptions::default());
    assert_eq!(rep_ref.verdict, CompareVerdict::Slower);
    assert_eq!(rep_ref.worse_by, Some(WorseBy::Facts));
    assert_eq!(rep_ref.exit_code, 1);
    assert!(rep_ref.summary.contains("refused pipeline in 1 of 4 runs"), "got: {}", rep_ref.summary);
    assert!(rep_ref.summary.contains("chance can do that too"), "got: {}", rep_ref.summary);
    assert!(!rep_ref.summary.contains("frame_stall"));

    // 3. Exit failure rate 1/4 -> 2/4: notes must be non-empty, summary names 2 of 4 runs (no <half caveat).
    let make_exit = |label: &str, code: i64| {
        parse_run_json(label, &json!({"exit_code": code, "duration_ms": 1000}).to_string()).unwrap()
    };
    let eb = vec![make_exit("eb0", 1), make_exit("eb1", 0), make_exit("eb2", 0), make_exit("eb3", 0)];
    let ea = vec![make_exit("ea0", 1), make_exit("ea1", 1), make_exit("ea2", 0), make_exit("ea3", 0)];
    let rep_ex = compare_runs(&eb, &ea, CompareOptions::default());
    assert_eq!(rep_ex.verdict, CompareVerdict::Slower);
    assert_eq!(rep_ex.worse_by, Some(WorseBy::Facts));
    assert!(!rep_ex.facts.notes.is_empty());
    assert!(rep_ex.summary.contains("in 2 of 4 runs"), "got: {}", rep_ex.summary);
    assert!(!rep_ex.summary.contains("chance can do that too"));

    // 4. Unrelated JSON objects ({} and image-diff output) are rejected by parse_run_json.
    assert!(matches!(parse_run_json("empty", "{}"), Err(ParseRunError::NotExecResult { .. })));
    assert!(matches!(
        parse_run_json("imgdiff", r#"{"verdict":"different","exit_code":"bad"}"#),
        Err(ParseRunError::NotExecResult { .. })
    ));
}

#[test]
fn decision_4_blocked_order_warning_interleaved_omission_and_duplicate_run_error() {
    // 1. Blocked order (all BEFORE strictly earlier than all AFTER) -> warning[0] is BlockedRunOrder.
    let b: Vec<_> =
        (0..4).map(|i| minimal_frame_run(&format!("b{i}"), 10.0, 11.0, 1000, Some(1000 + i * 100))).collect();
    let a: Vec<_> =
        (0..4).map(|i| minimal_frame_run(&format!("a{i}"), 10.0, 11.0, 1000, Some(2000 + i * 100))).collect();
    let rep_blk = compare_runs(&b, &a, CompareOptions::default());
    assert_eq!(rep_blk.warnings.first().map(|w| w.kind), Some(WarningKind::BlockedRunOrder));
    let txt = format_compare_text(&rep_blk);
    let first_warn = txt.lines().find(|l| l.starts_with("Warning:")).unwrap();
    assert!(first_warn.contains("A B B A"), "first warning should explain A B B A: {first_warn}");

    // 2. Interleaved order (A B B A A B B A) -> NO BlockedRunOrder warning.
    let b_int = vec![
        minimal_frame_run("bi0", 10.0, 11.0, 1000, Some(100)),
        minimal_frame_run("bi1", 10.0, 11.0, 1000, Some(400)),
        minimal_frame_run("bi2", 10.0, 11.0, 1000, Some(500)),
        minimal_frame_run("bi3", 10.0, 11.0, 1000, Some(800)),
    ];
    let a_int = vec![
        minimal_frame_run("ai0", 10.0, 11.0, 1000, Some(200)),
        minimal_frame_run("ai1", 10.0, 11.0, 1000, Some(300)),
        minimal_frame_run("ai2", 10.0, 11.0, 1000, Some(600)),
        minimal_frame_run("ai3", 10.0, 11.0, 1000, Some(700)),
    ];
    let rep_int = compare_runs(&b_int, &a_int, CompareOptions::default());
    assert!(!rep_int.warnings.iter().any(|w| w.kind == WarningKind::BlockedRunOrder));

    // 3. Duplicate (run_id, guest_start_ns) rejected by try_compare_runs.
    let dup_a = minimal_frame_run("copy_of_b0", 10.0, 11.0, 1000, Some(1000));
    let mut dup_a = dup_a;
    dup_a.run_id = b[0].run_id.clone();
    assert!(matches!(
        try_compare_runs(&b, &[dup_a], CompareOptions::default()),
        Err(CompareError::DuplicateRun { .. })
    ));
}

#[test]
fn should_fix_6_timing_validation_frame_way_pid_isolation_and_hotspot_scope() {
    // 1. frame.times count mismatch (count: 2 with 100 deltas) is rejected.
    let d100 = encode_uleb128(&[10_000u64; 100]);
    let bad_count = parse_run_json(
        "badcount",
        &json!({
            "exit_code": 0,
            "duration_ms": 2000,
            "lens_digest": {"signal": "quiet", "frames": {"count": 100, "p50_ms": 10.0}},
            "lens_events": [{"kind": "frame.times", "source": "guest", "data": {"pid": 1, "first": 0, "count": 2, "unit_ns": 1000, "deltas": d100}}]
        })
        .to_string(),
    )
    .unwrap();
    assert!(!bad_count.fps_from_frame_times);
    assert!(bad_count.frame_times_rejected_reason.is_some());

    // 2. Real P3 present-count convention (`count == deltas.len() + 1`, e.g. 101 presents = 100 deltas) succeeds.
    let p3_count = parse_run_json(
        "p3count",
        &json!({
            "exit_code": 0,
            "duration_ms": 2000,
            "lens_digest": {"signal": "quiet", "frames": {"count": 100, "p50_ms": 10.0}},
            "lens_events": [{"kind": "frame.times", "source": "guest", "data": {"pid": 1, "first": 1, "count": 101, "unit_ns": 1000, "deltas": d100}}]
        })
        .to_string(),
    )
    .unwrap();
    assert!(p3_count.fps_from_frame_times);
    assert!((p3_count.fps.unwrap() - 100.0).abs() < 0.1);

    // 3. 1 interval in a 9-frame run (total < 10) must NOT bypass coverage check.
    let d1 = encode_uleb128(&[10_000u64]);
    let small_partial = parse_run_json(
        "small9",
        &json!({
            "exit_code": 0,
            "duration_ms": 2000,
            "lens_digest": {"signal": "quiet", "frames": {"count": 9, "p50_ms": 10.0}},
            "lens_events": [{"kind": "frame.times", "source": "guest", "data": {"pid": 1, "first": 0, "count": 1, "unit_ns": 1000, "deltas": d1}}]
        })
        .to_string(),
    )
    .unwrap();
    assert!(!small_partial.fps_from_frame_times);

    // 4. frame.way tuple rows with two distinct PIDs must NEVER merge PIDs into 50 fps.
    let multi_pid = parse_run_json(
        "multipid",
        &json!({
            "exit_code": 0,
            "duration_ms": 2000,
            "clock_sync": {"qpc_freq": 1_000_000},
            "lens_digest": {"signal": "quiet", "frames": {"count": 100, "p50_ms": 10.0}},
            "lens_events": [{
                "kind": "frame.way",
                "source": "guest",
                "data": {
                    "rows": [
                        [101, 0, 1_000_000, 1_001_000, 0, 0, 0, 0],
                        [101, 100, 2_000_000, 2_001_000, 0, 0, 0, 100],
                        [202, 0, 2_000_000, 2_001_000, 0, 0, 0, 0],
                        [202, 100, 3_000_000, 3_001_000, 0, 0, 0, 100]
                    ]
                }
            }]
        })
        .to_string(),
    )
    .unwrap();
    assert!(multi_pid.fps_from_frame_times);
    assert!((multi_pid.fps.unwrap() - 100.0).abs() < 0.1, "got {:?}", multi_pid.fps);

    // 5. Cross-mode hotspots (per-slow-frame vs whole-run) must NOT be subtracted.
    let hs_psf = parse_run_json(
        "psf",
        &json!({
            "exit_code": 0, "duration_ms": 1000,
            "lens_digest": {"signal": "quiet", "frames": {"count": 100, "p50_ms": 10.0, "spikes": 2}},
            "lens_events": [{"kind": "frame.profile", "source": "guest", "data": {
                "frames": {"count": 100, "p50_ms": 10.0, "spikes": 2}, "slow_frames": 2,
                "hotspots": [{"frame": "app.exe!Work", "on_ms": 60.0, "off_ms": 0.0}]
            }}]
        })
        .to_string(),
    )
    .unwrap();
    let hs_whole = parse_run_json(
        "whole",
        &json!({
            "exit_code": 0, "duration_ms": 1000,
            "lens_digest": {"signal": "quiet", "frames": null},
            "lens_events": [{"kind": "frame.profile", "source": "guest", "data": {
                "frames": null, "slow_frames": 0,
                "hotspots": [{"frame": "app.exe!Work", "on_ms": 80.0, "off_ms": 0.0}]
            }}]
        })
        .to_string(),
    )
    .unwrap();
    let rep_hs = compare_runs(&[hs_psf], &[hs_whole], CompareOptions::default());
    assert!(
        rep_hs.facts.new_hotspots.is_empty(),
        "must not subtract cross-mode hotspots: {:?}",
        rep_hs.facts.new_hotspots
    );
}

#[test]
fn a_guest_that_can_never_sample_is_no_gap_in_the_data() {
    let run = |notes: &[&str]| {
        let result = serde_json::json!({
            "exit_code": 0, "duration_ms": 10,
            "lens_digest": { "signal": "quiet", "run_id": "r1" },
            "lens_events": [{ "kind": "lens.status", "data": { "complete": false, "notes": notes } }],
        });
        guesthouse_lens_compare::parse_run_json("a.json", &result.to_string()).unwrap()
    };
    const ALWAYS: &str = "this guest's processor can't sample, so on_ms is measured from thread switches";
    assert!(!run(&[ALWAYS]).status_incomplete);
    assert!(run(&[ALWAYS, "the capture took long to start"]).status_incomplete);
}
