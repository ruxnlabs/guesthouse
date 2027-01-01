// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unit and fixture tests for `guesthouse-lens-compare` run comparison and exact statistics.

use base64::Engine;
use guesthouse_lens_compare::stats::{
    binomial_u128, hodges_lehmann, holm_adjust, mann_whitney_exact, min_runs_for_holm,
};
use guesthouse_lens_compare::{
    CompareOptions, CompareVerdict, LensDepth, MetricId, MetricVerdict, WarningKind, compare_runs,
    format_compare_text, parse_run_json,
};
use serde_json::json;

fn fixture_run(name: &str, text: &str) -> guesthouse_lens_compare::RunRecord {
    parse_run_json(name, text).expect("fixture should parse cleanly")
}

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

#[allow(clippy::too_many_arguments)]
fn synthetic_run(
    label: &str,
    program: &str,
    p50: f64,
    p95: f64,
    max_ms: f64,
    count: u64,
    spikes: u64,
    duration_ms: u64,
    vram_peak: Option<u64>,
    gpu_ms: Option<f64>,
    bound: Option<&str>,
    busiest_ms: Option<f64>,
    signal: &str,
    exit_code: Option<i64>,
) -> guesthouse_lens_compare::RunRecord {
    let mut digest = json!({
        "signal": signal,
        "run_id": format!("r-{label}"),
        "own_frame": format!("{program}+0x1000"),
        "frames": {
            "count": count,
            "p50_ms": p50,
            "p95_ms": p95,
            "max_ms": max_ms,
            "spikes": spikes,
        }
    });
    if let Some(peak) = vram_peak {
        digest["vram"] = json!({"live_mb": peak, "peak_mb": peak, "source": "host_metal"});
    }
    if gpu_ms.is_some() || bound.is_some() {
        let mut g = json!({});
        if let Some(ms) = gpu_ms {
            g["frame_ms"] = json!(ms);
        }
        if let Some(b) = bound {
            g["bound"] = json!(b);
        }
        digest["gpu"] = g;
    }
    let mut fp_data = json!({
        "frames": {
            "count": count,
            "p50_ms": p50,
            "p95_ms": p95,
            "max_ms": max_ms,
            "spikes": spikes,
        },
        "slow_frames": spikes,
        "normal_frames": count.saturating_sub(spikes),
        "slow_frame_ms": 33.3,
        "hotspots": [
            {"frame": format!("{program}+0x1000"), "on_ms": 5.0 * spikes.max(1) as f64, "off_ms": 10.0 * spikes.max(1) as f64, "ready_ms": 0.0, "slow_share": 0.5, "normal_share": 0.1}
        ]
    });
    if let Some(bms) = busiest_ms {
        fp_data["busiest_thread_ms"] = json!(bms);
    }
    let obj = json!({
        "exit_code": exit_code,
        "error": if exit_code.is_none() { json!("timeout") } else { json!(null) },
        "message": null,
        "duration_ms": duration_ms,
        "stdout": "",
        "stderr": "",
        "truncated": false,
        "killed_children": false,
        "lens_digest": digest,
        "lens_events": [
            {"kind": "frame.profile", "source": "guest", "data": fp_data}
        ]
    });
    parse_run_json(label, &obj.to_string()).unwrap()
}

#[test]
fn parses_real_sanitized_fixtures_and_detects_warnings() {
    let pq = vec![
        fixture_run("presentq_1.json", include_str!("fixtures/presentq_1.json")),
        fixture_run("presentq_2.json", include_str!("fixtures/presentq_2.json")),
        fixture_run("presentq_3.json", include_str!("fixtures/presentq_3.json")),
        fixture_run("presentq_4.json", include_str!("fixtures/presentq_4.json")),
    ];
    let bmi = vec![
        fixture_run("bmi11_1.json", include_str!("fixtures/bmi11_1.json")),
        fixture_run("bmi11_2.json", include_str!("fixtures/bmi11_2.json")),
        fixture_run("bmi11_3.json", include_str!("fixtures/bmi11_3.json")),
    ];
    let nolens = fixture_run("bmi11_nolens.json", include_str!("fixtures/bmi11_nolens.json"));

    assert_eq!(pq[0].program.as_deref(), Some("presentq.exe"));
    assert_eq!(pq[0].depth, LensDepth::Light);
    assert!(pq[0].has_host_lens);
    assert_eq!(pq[0].frame_p50_ms, Some(8.3));
    assert_eq!(pq[0].events_dropped, 8);

    assert_eq!(bmi[0].program.as_deref(), Some("BMIBenchMark-Win64-Shipping.exe"));
    assert_eq!(bmi[0].refused_pipelines, Some(2));
    assert_eq!(bmi[0].faults_total, 2);
    assert_eq!(nolens.depth, LensDepth::None);

    // Comparing presentq vs bmi11 must warn about different programs, lost events, and bmi11's cold shader cache.
    let rep = compare_runs(&pq, &bmi, CompareOptions::default());
    assert!(rep.warnings.iter().any(|w| w.kind == WarningKind::DifferentProgram));
    assert!(rep.warnings.iter().any(|w| w.kind == WarningKind::EventsLost));
    assert!(
        rep.warnings
            .iter()
            .any(|w| w.kind == WarningKind::ColdStart && w.files.contains(&"bmi11_1.json".to_owned())),
        "expected cold-start warning naming bmi11_1.json, got: {:?}",
        rep.warnings
    );

    // Comparing light vs no-Lens warns about different Lens depth.
    let rep_depth = compare_runs(&bmi, &[nolens], CompareOptions::default());
    assert!(rep_depth.warnings.iter().any(|w| w.kind == WarningKind::DifferentLensDepth));
    assert_eq!(rep_depth.verdict, CompareVerdict::Unclear);
}

#[test]
fn exact_statistics_match_combinatorial_tables_and_symmetry() {
    // 3 vs 3 completely separated: exact two-sided p = 2 / C(6, 3) = 2/20 = 0.10.
    let mw3 = mann_whitney_exact(&[1.0, 2.0, 3.0], &[10.0, 11.0, 12.0]);
    assert!((mw3.p_value - 0.10).abs() < 1e-12);
    assert!(!mw3.pooled_constant);

    // 4 vs 4 completely separated: 2 / C(8, 4) = 2/70.
    let mw4 = mann_whitney_exact(&[1.0, 2.0, 3.0, 4.0], &[10.0, 11.0, 12.0, 13.0]);
    assert!((mw4.p_value - 2.0 / 70.0).abs() < 1e-12);

    // 5 vs 5 completely separated: 2 / C(10, 5) = 2/252.
    let mw5 = mann_whitney_exact(&[1.0, 2.0, 3.0, 4.0, 5.0], &[10.0, 11.0, 12.0, 13.0, 14.0]);
    assert!((mw5.p_value - 2.0 / 252.0).abs() < 1e-12);

    // Exact tie handling: [1, 1, 2, 2] vs [2, 2, 3, 3] is exact and symmetric.
    let mwt1 = mann_whitney_exact(&[1.0, 1.0, 2.0, 2.0], &[2.0, 2.0, 3.0, 3.0]);
    let mwt2 = mann_whitney_exact(&[2.0, 2.0, 3.0, 3.0], &[1.0, 1.0, 2.0, 2.0]);
    assert!((mwt1.p_value - mwt2.p_value).abs() < 1e-12);
    assert!(mwt1.p_value > 0.0 && mwt1.p_value < 0.25);

    // Constant pooled sample is marked constant and gets p = 1.0.
    let mwc = mann_whitney_exact(&[5.0, 5.0, 5.0], &[5.0, 5.0, 5.0]);
    assert!(mwc.pooled_constant);
    assert_eq!(mwc.p_value, 1.0);

    // Exact Hodges-Lehmann coverage levels match Lehmann's tables.
    let hl3 = hodges_lehmann(&[10.0, 10.1, 10.2], &[10.0, 10.1, 10.2]);
    assert!((hl3.ci_level - 0.90).abs() < 1e-12);
    let hl4 = hodges_lehmann(&[10.0, 10.1, 10.2, 10.3], &[10.0, 10.1, 10.2, 10.3]);
    assert!((hl4.ci_level - (1.0 - 2.0 / 70.0)).abs() < 1e-12);
    let hl5 = hodges_lehmann(&[10.0, 10.1, 10.2, 10.3, 10.4], &[10.0, 10.1, 10.2, 10.3, 10.4]);
    assert!((hl5.ci_level - (1.0 - 8.0 / 252.0)).abs() < 1e-12);
    let hl6 = hodges_lehmann(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0], &[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
    assert!((hl6.ci_level - (1.0 - 38.0 / 924.0)).abs() < 1e-12);

    // Holm step-down skips constant metrics (active = false).
    let adj = holm_adjust(&[0.01, 0.04, 1.0], &[true, true, false]);
    assert!((adj[0] - 0.02).abs() < 1e-12);
    assert!((adj[1] - 0.04).abs() < 1e-12);
    assert_eq!(adj[2], 1.0);

    // Combinatorial minimum runs for Holm(0.05).
    assert_eq!(min_runs_for_holm(1), 4);
    assert_eq!(min_runs_for_holm(6), 5);
    assert_eq!(min_runs_for_holm(7), 6);
    assert_eq!(min_runs_for_holm(11), 6);
    assert_eq!(binomial_u128(10, 5), 252);
}

#[test]
fn one_run_per_side_is_always_unclear_even_with_huge_difference() {
    let b = vec![synthetic_run(
        "b1",
        "game.exe",
        10.0,
        12.0,
        20.0,
        1000,
        0,
        10_000,
        None,
        None,
        None,
        None,
        "quiet",
        Some(0),
    )];
    let a = vec![synthetic_run(
        "a1",
        "game.exe",
        30.0,
        35.0,
        60.0,
        333,
        0,
        10_000,
        None,
        None,
        None,
        None,
        "quiet",
        Some(0),
    )];
    let rep = compare_runs(&b, &a, CompareOptions::default());
    assert_eq!(rep.verdict, CompareVerdict::Unclear);
    assert_eq!(rep.exit_code, 2);
    for m in &rep.metrics {
        assert_eq!(m.verdict, MetricVerdict::Unclear, "metric {:?} must be unclear for n=1", m.metric);
        assert!(m.runs_needed_per_side.is_some());
    }
    let text = format_compare_text(&rep);
    assert!(text.contains("Unclear"));
    assert!(text.contains("10.0"));
    assert!(text.contains("30.0"));
}

#[test]
fn verdicts_slower_faster_same_and_unclear_work_end_to_end() {
    // 1. SLOWER: 5 runs a side (5 varying metrics: p50, p95, max, fps, dur; slow_frames_per_min constant 0).
    let before_slow: Vec<_> = [16.5, 16.6, 16.7, 16.6, 16.5]
        .iter()
        .enumerate()
        .map(|(i, &p50)| {
            synthetic_run(
                &format!("b{i}"),
                "game.exe",
                p50,
                p50 * 1.05,
                p50 * 1.4,
                1000,
                0,
                (1000.0 * p50) as u64,
                None,
                None,
                None,
                None,
                "quiet",
                Some(0),
            )
        })
        .collect();
    let after_slow: Vec<_> = [19.0, 19.1, 19.2, 19.1, 19.0]
        .iter()
        .enumerate()
        .map(|(i, &p50)| {
            synthetic_run(
                &format!("a{i}"),
                "game.exe",
                p50,
                p50 * 1.05,
                p50 * 1.4,
                1000,
                0,
                (1000.0 * p50) as u64,
                None,
                None,
                None,
                None,
                "quiet",
                Some(0),
            )
        })
        .collect();
    let rep_slow = compare_runs(&before_slow, &after_slow, CompareOptions::default());
    assert_eq!(rep_slow.verdict, CompareVerdict::Slower);
    assert_eq!(rep_slow.exit_code, 1);
    let p50_m = rep_slow.metrics.iter().find(|m| m.metric == MetricId::FrameP50Ms).unwrap();
    assert_eq!(p50_m.verdict, MetricVerdict::Slower);
    assert!((p50_m.pct_change.unwrap() - 15.06).abs() < 0.5);
    let fps_m = rep_slow.metrics.iter().find(|m| m.metric == MetricId::Fps).unwrap();
    assert_eq!(fps_m.verdict, MetricVerdict::Slower); // lower FPS is slower
    let text = format_compare_text(&rep_slow);
    assert!(text.starts_with("AFTER is slower: frame p50"), "headline was: {text}");

    // 2. FASTER: swap before and after.
    let rep_fast = compare_runs(&after_slow, &before_slow, CompareOptions::default());
    assert_eq!(rep_fast.verdict, CompareVerdict::Faster);
    assert_eq!(rep_fast.exit_code, 0);
    assert!(rep_fast.summary.starts_with("AFTER is faster:"));

    // 3. SAME: 5 runs a side within +/-1%, well inside default +/-3%.
    let after_same: Vec<_> = [16.55, 16.65, 16.60, 16.58, 16.62]
        .iter()
        .enumerate()
        .map(|(i, &p50)| {
            synthetic_run(
                &format!("s{i}"),
                "game.exe",
                p50,
                p50 * 1.05,
                p50 * 1.4,
                1000,
                0,
                (1000.0 * p50) as u64,
                None,
                None,
                None,
                None,
                "quiet",
                Some(0),
            )
        })
        .collect();
    let rep_same = compare_runs(&before_slow, &after_same, CompareOptions::default());
    assert_eq!(rep_same.verdict, CompareVerdict::Same);
    assert_eq!(rep_same.exit_code, 0);
    let p50_same = rep_same.metrics.iter().find(|m| m.metric == MetricId::FrameP50Ms).unwrap();
    assert_eq!(p50_same.verdict, MetricVerdict::Same);

    // 4. UNCLEAR: noisy runs overlapping around +4% with wide spread.
    let noisy_b: Vec<_> = [15.0, 18.0, 16.0, 19.5, 15.5]
        .iter()
        .enumerate()
        .map(|(i, &p50)| {
            synthetic_run(
                &format!("nb{i}"),
                "game.exe",
                p50,
                p50 * 1.2,
                p50 * 2.0,
                600,
                0,
                10_000,
                None,
                None,
                None,
                None,
                "quiet",
                Some(0),
            )
        })
        .collect();
    let noisy_a: Vec<_> = [16.0, 19.0, 15.5, 20.5, 17.5]
        .iter()
        .enumerate()
        .map(|(i, &p50)| {
            synthetic_run(
                &format!("na{i}"),
                "game.exe",
                p50,
                p50 * 1.2,
                p50 * 2.0,
                600,
                0,
                10_000,
                None,
                None,
                None,
                None,
                "quiet",
                Some(0),
            )
        })
        .collect();
    let rep_unclear = compare_runs(&noisy_b, &noisy_a, CompareOptions::default());
    assert_eq!(rep_unclear.verdict, CompareVerdict::Unclear);
    assert_eq!(rep_unclear.exit_code, 2);
    let p50_u = rep_unclear.metrics.iter().find(|m| m.metric == MetricId::FrameP50Ms).unwrap();
    assert_eq!(p50_u.verdict, MetricVerdict::Unclear);
    assert!(p50_u.runs_needed_per_side.unwrap() > 5);
}

#[test]
fn frame_times_leb128_and_new_p2_p3_fields_work() {
    // 2 windows covering frames 0..600 (unit_ns = 100_000 = 0.1 ms, each delta = 100 -> 10.0 ms = 100 fps),
    // while duration_ms is 11_000 ms (5 seconds of loading + 6 seconds of rendering).
    let d_win0 = encode_uleb128(&[100u64; 50]); // 50 intervals = 0.5 s
    let d_win1 = encode_uleb128(&[100u64; 50]); // frames 550..600 = 0.5 s
    let qpc_freq = 24_000_000u64;
    let qpc0 = 1_000_000_000u64;
    // Frame 550 starts 5.5 seconds after frame 0.
    let qpc1 = qpc0 + (55 * qpc_freq / 10);

    let make_full = |label: &str, gpu_ms: f64, cpu_ms: f64, bound: &str, deep: bool, fault: bool| {
        let mut events = vec![
            json!({
                "kind": "frame.profile",
                "source": "guest",
                "data": {
                    "frames": {"count": 600, "p50_ms": 10.0, "p95_ms": 10.5, "max_ms": 20.0, "spikes": 2},
                    "slow_frames": 2,
                    "busiest_thread_ms": cpu_ms,
                    "hotspots": [
                        {"frame": "app.exe!Render", "on_ms": if fault { 80.0 } else { 10.0 }, "off_ms": 4.0}
                    ]
                }
            }),
            json!({
                "kind": "frame.times",
                "source": "guest",
                "data": {"pid": 42, "from_qpc": qpc0, "first": 0, "count": 50, "unit_ns": 100_000, "deltas": d_win0}
            }),
            json!({
                "kind": "frame.times",
                "source": "guest",
                "data": {"pid": 42, "from_qpc": qpc1, "first": 550, "count": 50, "unit_ns": 100_000, "deltas": d_win1}
            }),
        ];
        if deep {
            events.push(json!({
                "kind": "frame.way",
                "source": "guest",
                "data": {"pid": 42, "frame": [0, 599], "present_start_qpc": [qpc0, qpc1 + qpc_freq / 2]}
            }));
        }
        if fault {
            events.push(json!({
                "kind": "render.fault",
                "source": "guest",
                "data": {"what": "standin_kernel", "count": 3, "first_ts_ns": 1000, "detail": "ddgi"}
            }));
        }
        let obj = json!({
            "exit_code": 0,
            "error": null,
            "duration_ms": 11_000,
            "clock_sync": {"guest_start_ns": 1, "guest_end_ns": 11_000_000_001u64, "qpc_freq": qpc_freq, "qpc_start": qpc0, "qpc_end": qpc0 + 11 * qpc_freq},
            "lens_digest": {
                "signal": if fault { "render_fault" } else { "frame_stall" },
                "run_id": label,
                "own_frame": "app.exe!Render",
                "frames": {"count": 600, "p50_ms": 10.0, "p95_ms": 10.5, "max_ms": 20.0, "spikes": 2},
                "gpu": {"frame_ms": gpu_ms, "busy_pct": 90, "bound": bound},
                "faults": if fault { json!(3) } else { json!(null) }
            },
            "lens_events": events
        });
        parse_run_json(label, &obj.to_string()).unwrap()
    };

    let b = vec![
        make_full("b1", 8.8, 3.0, "gpu", false, false),
        make_full("b2", 8.9, 3.1, "gpu", false, false),
        make_full("b3", 9.0, 3.0, "gpu", false, false),
    ];
    // FPS must come from frame.times (~100 fps), NOT 600 / 11 s (~54.5 fps)!
    assert!(b[0].fps_from_frame_times);
    assert!((b[0].fps.unwrap() - 100.0).abs() < 0.2, "got fps {:?}", b[0].fps);
    assert_eq!(b[0].gpu_frame_ms, Some(8.8));
    assert_eq!(b[0].busiest_thread_ms, Some(3.0));
    assert_eq!(b[0].depth, LensDepth::Light);

    let a = vec![
        make_full("a1", 8.9, 9.2, "cpu", true, true),
        make_full("a2", 9.0, 9.3, "cpu", true, true),
        make_full("a3", 8.8, 9.1, "cpu", true, true),
    ];
    assert_eq!(a[0].depth, LensDepth::Deep);

    let rep = compare_runs(&b, &a, CompareOptions::default());
    // Facts regressed (render_fault + standin_kernel) -> exit 1!
    assert_eq!(rep.verdict, CompareVerdict::Slower);
    assert_eq!(rep.exit_code, 1);
    assert!(rep.facts.signal_worse);
    assert!(rep.facts.faults_worse);
    assert!(rep.facts.bound_changed);
    assert!(rep.facts.new_hotspots.iter().any(|h| h.frame == "app.exe!Render" && h.growth_ms > 30.0));
    assert!(rep.warnings.iter().any(|w| w.kind == WarningKind::DifferentLensDepth));
}

#[test]
fn detects_cold_start_and_monotonic_drift_without_dropping_runs() {
    // Cold start on first run (like pq3.jsonl).
    let cold_before: Vec<_> = [20_600u64, 16_392, 16_396, 16_483, 16_431]
        .iter()
        .enumerate()
        .map(|(i, &dur)| {
            synthetic_run(
                &format!("run{i}.json"),
                "pq.exe",
                8.3,
                9.0,
                35.0,
                1900,
                1,
                dur,
                None,
                None,
                None,
                None,
                "frame_stall",
                Some(0),
            )
        })
        .collect();
    // Thermal drift slowing down monotonically on AFTER.
    let drift_after: Vec<_> = [10.0, 10.6, 11.2, 11.9, 12.6]
        .iter()
        .enumerate()
        .map(|(i, &p50)| {
            synthetic_run(
                &format!("after{i}.json"),
                "pq.exe",
                p50,
                p50 * 1.1,
                35.0,
                1900,
                1,
                16_450,
                None,
                None,
                None,
                None,
                "frame_stall",
                Some(0),
            )
        })
        .collect();

    let rep = compare_runs(&cold_before, &drift_after, CompareOptions::default());
    assert_eq!(rep.before_runs, 5);
    assert_eq!(rep.after_runs, 5);
    assert!(
        rep.warnings
            .iter()
            .any(|w| w.kind == WarningKind::ColdStart && w.files == vec!["run0.json".to_owned()]),
        "missing cold-start warning: {:?}",
        rep.warnings
    );
    assert!(
        rep.warnings.iter().any(|w| w.kind == WarningKind::TimeDrift && w.side.as_deref() == Some("after")),
        "missing drift warning: {:?}",
        rep.warnings
    );
}
