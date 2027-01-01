// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Targeted regression tests for second-review findings (4, 9, 10, 11, 12, 13) and new Mac
//! `gpu.frames` fields (`covered_pct`, `gpu_bound_frames`, `starts_estimated`).

use guesthouse_lens_capture::frame_times::pack_deltas;
use guesthouse_lens_compare::{
    CompareOptions, CompareVerdict, FamilyPolicy, MetricId, MetricVerdict, WarningKind, compare_runs,
    format_compare_text, parse_run_json,
};
use serde_json::json;

#[test]
fn finding_4_slow_frames_per_min_uses_same_stretch_and_never_mixes_whole_run_spikes_with_partial_span() {
    // 1. Reviewer's `real95e`: 100x10ms BEFORE vs 95x10ms AFTER, spikes=2, NO `slow_frame_ms`.
    //    Must NOT divide whole-run spikes=2 by 0.95s vs 1.00s (which caused fake +5.3% exit 1).
    let d100 = pack_deltas(&[10_000u64; 100]);
    let d95 = pack_deltas(&[10_000u64; 95]);
    let make_no_thresh = |label: &str, count: u64, deltas: &str| {
        parse_run_json(
            label,
            &json!({
                "exit_code": 0,
                "duration_ms": 2000,
                "lens_digest": {
                    "signal": "frame_stall",
                    "frames": {"count": 100, "spikes": 2, "p50_ms": 10.0, "p95_ms": 10.0, "max_ms": 40.0}
                },
                "lens_events": [{
                    "kind": "frame.times",
                    "source": "guest",
                    "data": {"pid": 42, "first": 1, "from_qpc": 1000, "count": count, "unit_ns": 1000, "deltas": deltas}
                }]
            })
            .to_string(),
        )
        .unwrap()
    };
    let b_e: Vec<_> = (0..6).map(|i| make_no_thresh(&format!("eb{i}"), 101, &d100)).collect();
    let a_e: Vec<_> = (0..6).map(|i| make_no_thresh(&format!("ea{i}"), 96, &d95)).collect();
    let rep_e = compare_runs(&b_e, &a_e, CompareOptions::default());
    assert_eq!(rep_e.verdict, CompareVerdict::Same);
    assert_eq!(rep_e.exit_code, 0);
    let slow_e = rep_e.metrics.iter().find(|m| m.metric == MetricId::SlowFramesPerMin).unwrap();
    assert_eq!(slow_e.verdict, MetricVerdict::Same);
    assert!((slow_e.before.median - 60.0).abs() < 1e-6);
    assert!((slow_e.after.median - 60.0).abs() < 1e-6);

    // 2. Reviewer's `real95`: 98x10ms + 2x40ms BEFORE vs 95x10ms AFTER, spikes=2, NO `slow_frame_ms`.
    //    Slow frames/min must stay identical (60.0 -> 60.0), never exit 1!
    let mut b_deltas = vec![10_000u64; 98];
    b_deltas.extend([40_000u64; 2]);
    let d_b95 = pack_deltas(&b_deltas);
    let b_95: Vec<_> = (0..6).map(|i| make_no_thresh(&format!("rb{i}"), 101, &d_b95)).collect();
    let rep_95 = compare_runs(&b_95, &a_e, CompareOptions::default());
    assert_ne!(rep_95.verdict, CompareVerdict::Slower);
    assert_eq!(rep_95.exit_code, 0);
    let slow_95 = rep_95.metrics.iter().find(|m| m.metric == MetricId::SlowFramesPerMin).unwrap();
    assert_eq!(slow_95.verdict, MetricVerdict::Same);
    assert!((slow_95.before.median - 60.0).abs() < 1e-6);
    assert!((slow_95.after.median - 60.0).abs() < 1e-6);

    // 3. When `frame.profile.slow_frame_ms` IS present on contiguous `frame.times`, count slow
    //    frames directly from the intervals over the exact same intervals' time!
    let make_with_thresh = |label: &str, count: u64, deltas: &str, slow_ms: f64| {
        parse_run_json(
            label,
            &json!({
                "exit_code": 0,
                "duration_ms": 2000,
                "lens_digest": {
                    "signal": "frame_stall",
                    "frames": {"count": 100, "spikes": 2, "p50_ms": 10.0, "p95_ms": 10.0, "max_ms": 40.0}
                },
                "lens_events": [
                    {"kind": "frame.profile", "source": "guest", "data": {"slow_frame_ms": slow_ms, "slow_frames": 2}},
                    {"kind": "frame.times", "source": "guest", "data": {"pid": 42, "first": 1, "from_qpc": 1000, "count": count, "unit_ns": 1000, "deltas": deltas}}
                ]
            })
            .to_string(),
        )
        .unwrap()
    };
    let b_t: Vec<_> = (0..6).map(|i| make_with_thresh(&format!("tb{i}"), 101, &d_b95, 33.3)).collect();
    let a_t: Vec<_> = (0..6).map(|i| make_with_thresh(&format!("ta{i}"), 96, &d95, 33.3)).collect();
    assert_eq!(b_t[0].interval_slow_count, Some(2));
    // AFTER is short of its last five frames, the slow ones among them. It did the same work, so neither its
    // frames a second nor its slow frames may look better for that: both sides go by the whole run.
    assert_eq!(a_t[0].interval_slow_count, None);
    let rep_t = compare_runs(&b_t, &a_t, CompareOptions::default());
    assert_eq!((rep_t.verdict, rep_t.exit_code), (CompareVerdict::Same, 0), "{}", rep_t.summary);
    let slow_t = rep_t.metrics.iter().find(|m| m.metric == MetricId::SlowFramesPerMin).unwrap();
    assert!((slow_t.before.median - 60.0).abs() < 1e-6);
    assert!((slow_t.after.median - 60.0).abs() < 1e-6);
    // With all frames on both sides they count over the frames' own time: 2 in 1.06 s.
    let rep_all = compare_runs(&b_t, &b_t, CompareOptions::default());
    let slow_all = rep_all.metrics.iter().find(|m| m.metric == MetricId::SlowFramesPerMin).unwrap();
    assert!((slow_all.before.median - (2.0 / (1.06 / 60.0))).abs() < 0.05);

    // 4. Mixed sides (BEFORE has `slow_frame_ms` + `frame.times`, AFTER lacks `slow_frame_ms`):
    //    both sides MUST fall back to whole-run `spikes / run_duration_s` and warn `MixedTimeBasis`.
    let rep_mix = compare_runs(&b_t, &a_e, CompareOptions::default());
    let slow_mix = rep_mix.metrics.iter().find(|m| m.metric == MetricId::SlowFramesPerMin).unwrap();
    assert!((slow_mix.before.median - 60.0).abs() < 1e-6);
    assert!((slow_mix.after.median - 60.0).abs() < 1e-6);
    assert!(rep_mix.warnings.iter().any(|w| w.kind == WarningKind::MixedTimeBasis));

    // 5. Contiguous multi-window `frame.times` (shared boundary present) counts slow frames across
    //    both windows, while gapped multi-window `frame.times` refuses interval counting and falls
    //    back to whole-run `spikes / run_duration_s`.
    let d50_fast = pack_deltas(&[10_000u64; 50]);
    let mut w2_deltas = vec![10_000u64; 48];
    w2_deltas.extend([40_000u64; 2]);
    let d50_slow = pack_deltas(&w2_deltas);
    let contig = parse_run_json(
        "contig",
        &json!({
            "exit_code": 0, "duration_ms": 2000,
            "clock_sync": {"qpc_freq": 1_000_000, "qpc_start": 0, "qpc_end": 2_000_000},
            "lens_digest": {"signal": "frame_stall", "frames": {"count": 100, "spikes": 2, "p50_ms": 10.0}},
            "lens_events": [
                {"kind": "frame.profile", "source": "guest", "data": {"slow_frame_ms": 33.3}},
                {"kind": "frame.times", "source": "guest", "data": {"pid": 42, "first": 1, "from_qpc": 1000, "count": 51, "unit_ns": 1000, "deltas": d50_fast}},
                {"kind": "frame.times", "source": "guest", "data": {"pid": 42, "first": 51, "from_qpc": 501_000, "count": 51, "unit_ns": 1000, "deltas": d50_slow}}
            ]
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(contig.interval_slow_count, Some(2));
    assert!((contig.interval_slow_span_s.unwrap() - 1.06).abs() < 1e-6);

    let gapped = parse_run_json(
        "gapped",
        &json!({
            "exit_code": 0, "duration_ms": 10_000,
            "clock_sync": {"qpc_freq": 1_000_000, "qpc_start": 0, "qpc_end": 10_000_000},
            "lens_digest": {"signal": "frame_stall", "frames": {"count": 600, "spikes": 5, "p50_ms": 10.0}},
            "lens_events": [
                {"kind": "frame.profile", "source": "guest", "data": {"slow_frame_ms": 33.3}},
                {"kind": "frame.times", "source": "guest", "data": {"pid": 42, "first": 1, "from_qpc": 1000, "count": 51, "unit_ns": 1000, "deltas": d50_fast}},
                {"kind": "frame.times", "source": "guest", "data": {"pid": 42, "first": 551, "from_qpc": 5_501_000, "count": 51, "unit_ns": 1000, "deltas": d50_slow}}
            ]
        })
        .to_string(),
    )
    .unwrap();
    assert!(gapped.fps_from_frame_times);
    assert_eq!(gapped.interval_slow_count, None);
    assert!(!gapped.slow_frames_from_intervals);
}

#[test]
fn finding_9_strict_frame_rules_match_mac_join_and_reject_wayfake_and_out_of_window() {
    // 1. Reviewer's `wayfake`: 100 reported frames, `frame.way` says `[1, 501]` over 1 s -> MUST reject!
    let make_way = |label: &str, last_frame: u64| {
        parse_run_json(
            label,
            &json!({
                "exit_code": 0,
                "duration_ms": 1000,
                "clock_sync": {"qpc_freq": 1_000_000},
                "lens_digest": {"signal": "quiet", "frames": {"count": 100, "spikes": 0, "p50_ms": 10.0}},
                "lens_events": [{
                    "kind": "frame.way",
                    "source": "guest",
                    "data": {"pid": 10, "frame": [1, last_frame], "present_start_qpc": [1000, 1_001_000]}
                }]
            })
            .to_string(),
        )
        .unwrap()
    };
    let wb: Vec<_> = (0..6).map(|i| make_way(&format!("wb{i}"), 101)).collect();
    let wa: Vec<_> = (0..6).map(|i| make_way(&format!("wa{i}"), 501)).collect();
    assert!(wb[0].fps_from_frame_times);
    assert!(!wa[0].fps_from_frame_times, "wayfake 500-frame span vs 100 count must be rejected");
    assert!(wa[0].frame_times_rejected_reason.is_some());
    let rep_way = compare_runs(&wb, &wa, CompareOptions::default());
    assert_eq!(rep_way.verdict, CompareVerdict::Same);
    let fps_m = rep_way.metrics.iter().find(|m| m.metric == MetricId::Fps).unwrap();
    assert!((fps_m.before.median - 100.0).abs() < 1e-6);
    assert!((fps_m.after.median - 100.0).abs() < 1e-6);
    assert!(rep_way.warnings.iter().any(|w| w.kind == WarningKind::PartialFrameTimes));
    assert!(rep_way.warnings.iter().any(|w| w.kind == WarningKind::MixedTimeBasis));

    // 2. Zero-based `first: 0`, interval-count `count == deltas.len()`, `pid: 0`, and non-canonical
    //    base64/LEB are all rejected (matching `shared/lens-capture/src/frame_times.rs`).
    let d100 = pack_deltas(&[10_000u64; 100]);
    let check_rejected = |data: serde_json::Value| {
        let r = parse_run_json(
            "bad",
            &json!({
                "exit_code": 0, "duration_ms": 2000,
                "lens_digest": {"signal": "quiet", "frames": {"count": 100, "p50_ms": 10.0}},
                "lens_events": [{"kind": "frame.times", "source": "guest", "data": data}]
            })
            .to_string(),
        )
        .unwrap();
        assert!(!r.fps_from_frame_times, "should reject {data}");
        assert!(r.frame_times_rejected_reason.is_some());
    };
    // first == 0
    check_rejected(
        json!({"pid": 42, "first": 0, "from_qpc": 1000, "count": 101, "unit_ns": 1000, "deltas": d100}),
    );
    // count == deltas.len() instead of deltas.len() + 1
    check_rejected(
        json!({"pid": 42, "first": 1, "from_qpc": 1000, "count": 100, "unit_ns": 1000, "deltas": d100}),
    );
    // pid == 0
    check_rejected(
        json!({"pid": 0, "first": 1, "from_qpc": 1000, "count": 101, "unit_ns": 1000, "deltas": d100}),
    );
    // unpadded base64
    check_rejected(
        json!({"pid": 42, "first": 1, "from_qpc": 1000, "count": 101, "unit_ns": 1000, "deltas": d100.trim_end_matches('=')}),
    );

    // 3. Out-of-command-window frames (0..1000 ms frame inside a 100 ms command) are rejected!
    let d_long = pack_deltas(&[1_000_000u64]); // 1000 ms at unit_ns = 1000
    let out_of_window = parse_run_json(
        "outwin",
        &json!({
            "exit_code": 0,
            "duration_ms": 100,
            "clock_sync": {"qpc_freq": 1_000_000, "qpc_start": 10_000, "qpc_end": 110_000},
            "lens_digest": {"signal": "quiet", "frames": {"count": 1, "p50_ms": 1000.0}},
            "lens_events": [{
                "kind": "frame.times",
                "source": "guest",
                "data": {"pid": 42, "first": 1, "from_qpc": 10_000, "count": 2, "unit_ns": 1000, "deltas": d_long}
            }]
        })
        .to_string(),
    )
    .unwrap();
    assert!(!out_of_window.fps_from_frame_times);
    assert!(out_of_window.frame_times_rejected_reason.as_deref().unwrap().contains("clock_sync"));

    // 4. `frame.way` with 0-based frame or timestamps past `qpc_end` is also rejected.
    let bad_way_win = parse_run_json(
        "badwaywin",
        &json!({
            "exit_code": 0,
            "duration_ms": 100,
            "clock_sync": {"qpc_freq": 1_000_000, "qpc_start": 10_000, "qpc_end": 110_000},
            "lens_digest": {"signal": "quiet", "frames": {"count": 10, "p50_ms": 10.0}},
            "lens_events": [{
                "kind": "frame.way",
                "source": "guest",
                "data": {"pid": 10, "frame": [1, 11], "present_start_qpc": [10_000, 500_000]}
            }]
        })
        .to_string(),
    )
    .unwrap();
    assert!(!bad_way_win.fps_from_frame_times);
}

#[test]
fn finding_10_rendering_without_p50_never_gets_same_from_duration() {
    let make = |label: &str, count: u64, p95: f64| {
        parse_run_json(
            label,
            &json!({
                "exit_code": 0,
                "duration_ms": 1000,
                "lens_digest": {"signal": "quiet", "frames": {"count": count, "spikes": 0, "p95_ms": p95}},
                "lens_events": []
            })
            .to_string(),
        )
        .unwrap()
    };

    // 1. At 4 and 5 runs/side (`PrimaryOnly`), missing p50 on rendering runs MUST stay Unclear (exit 2).
    for n in [4usize, 5usize] {
        let b: Vec<_> = (0..n).map(|i| make(&format!("b{i}"), 100, 12.0)).collect();
        let a: Vec<_> = (0..n).map(|i| make(&format!("a{i}"), 5, 120.0)).collect();
        let rep = compare_runs(&b, &a, CompareOptions::default());
        assert_eq!(rep.family_policy, FamilyPolicy::PrimaryOnly);
        assert_eq!(rep.verdict, CompareVerdict::Unclear, "n={n} must be unclear, got {:?}", rep.verdict);
        assert_eq!(rep.exit_code, 2);
        let dur = rep.metrics.iter().find(|m| m.metric == MetricId::DurationMs).unwrap();
        assert_eq!(dur.verdict, MetricVerdict::NotJudged);
        assert!(rep.summary.contains("frame p50"), "summary: {}", rep.summary);
    }

    // 2. At 6 runs/side (`HolmAll`), regressed p95/fps STILL gives Slower (exit 1).
    let b6: Vec<_> = (0..6).map(|i| make(&format!("b6_{i}"), 100, 12.0)).collect();
    let a6: Vec<_> = (0..6).map(|i| make(&format!("a6_{i}"), 5, 120.0)).collect();
    let rep6 = compare_runs(&b6, &a6, CompareOptions::default());
    assert_eq!(rep6.verdict, CompareVerdict::Slower);
    assert_eq!(rep6.exit_code, 1);

    // 3. At 6 runs/side, even when p95/fps/duration are identical, rendering without p50 MUST stay Unclear.
    let a6_same: Vec<_> = (0..6).map(|i| make(&format!("s6_{i}"), 100, 12.0)).collect();
    let rep6_same = compare_runs(&b6, &a6_same, CompareOptions::default());
    assert_eq!(rep6_same.verdict, CompareVerdict::Unclear);
    assert_eq!(rep6_same.exit_code, 2);
}

#[test]
fn finding_11_render_fault_with_effect_unclear_is_informational_not_exit_1() {
    let make = |label: &str, fault: Option<serde_json::Value>| {
        let mut events = Vec::new();
        if let Some(f) = fault {
            events.push(json!({"kind": "render.fault", "source": "guest", "data": f}));
        }
        parse_run_json(
            label,
            &json!({
                "exit_code": 0,
                "duration_ms": 1000,
                "lens_digest": {"signal": "quiet", "frames": {"count": 100, "spikes": 0, "p50_ms": 10.0, "p95_ms": 12.0, "max_ms": 16.0}},
                "lens_events": events
            })
            .to_string(),
        )
        .unwrap()
    };

    // 1. 4v4: 1 AFTER run has `render.fault` with `effect: "unclear"` -> exit 0 (`Same`), NOT exit 1!
    let b4: Vec<_> = (0..4).map(|i| make(&format!("b{i}"), None)).collect();
    let mut a4: Vec<_> = (0..4).map(|i| make(&format!("a{i}"), None)).collect();
    a4[0] = make("a0", Some(json!({"what": "error", "effect": "unclear", "count": 1})));
    let rep4 = compare_runs(&b4, &a4, CompareOptions::default());
    assert_eq!(rep4.verdict, CompareVerdict::Same);
    assert_eq!(rep4.exit_code, 0);
    assert!(!rep4.facts.faults_worse);
    assert!(rep4.facts.regressions.is_empty());
    assert!(rep4.facts.unclear_faults_changed);
    assert_eq!(rep4.facts.after.unclear_faults_total, 1);
    assert_eq!(rep4.facts.after.unclear_fault_kinds.get("error"), Some(&1));
    assert!(rep4.facts.notes.iter().any(|n| n.contains("unclear render faults")));
    let txt = format_compare_text(&rep4);
    assert!(txt.contains("Changed facts:") && txt.contains("unclear render faults"), "txt:\n{txt}");

    // 2. 1v1 with `effect: "unclear"` -> Unclear (exit 2), NOT exit 1!
    let rep1 = compare_runs(&b4[..1], &a4[..1], CompareOptions::default());
    assert_eq!(rep1.verdict, CompareVerdict::Unclear);
    assert_eq!(rep1.exit_code, 2);

    // 3. `effect: "missing"` (or absent `effect`) STILL triggers exit 1!
    let mut a4_hard = b4.clone();
    a4_hard[0] = make("ah0", Some(json!({"what": "stand_in", "effect": "missing", "count": 1})));
    let rep_hard = compare_runs(&b4, &a4_hard, CompareOptions::default());
    assert_eq!(rep_hard.verdict, CompareVerdict::Slower);
    assert_eq!(rep_hard.exit_code, 1);
    assert!(rep_hard.facts.faults_worse);
}

#[test]
fn finding_12_open_ci_endpoints_are_shown_in_json_and_text() {
    // Reviewer's exact `opentied` fixture: [98,98,98,98,102] vs [101,101,102,102,104].
    // Exact interval is (0, 4] ms -> left endpoint open, right endpoint closed!
    let make = |label: &str, dur: u64| {
        parse_run_json(label, &json!({"exit_code": 0, "duration_ms": dur}).to_string()).unwrap()
    };
    let b: Vec<_> =
        [98, 98, 98, 98, 102].iter().enumerate().map(|(i, &d)| make(&format!("b{i}"), d)).collect();
    let a: Vec<_> =
        [101, 101, 102, 102, 104].iter().enumerate().map(|(i, &d)| make(&format!("a{i}"), d)).collect();

    let rep = compare_runs(&b, &a, CompareOptions::default());
    assert_eq!(rep.verdict, CompareVerdict::Slower);
    let m = &rep.metrics[0];
    assert_eq!(m.hl_diff_ci, [0.0, 4.0]);
    assert_eq!(m.hl_diff_ci_open, [true, false]);
    assert_eq!(m.pct_ci_open, Some([true, false]));

    let json_val = serde_json::to_value(&rep).unwrap();
    assert_eq!(json_val["metrics"][0]["hl_diff_ci"], json!([0.0, 4.0]));
    assert_eq!(json_val["metrics"][0]["hl_diff_ci_open"], json!([true, false]));
    assert_eq!(json_val["metrics"][0]["pct_ci_open"], json!([true, false]));

    let text = format_compare_text(&rep);
    assert!(rep.summary.contains("(+0.0 to +4.1] %"), "summary: {}", rep.summary);
    assert!(text.contains("(+0.0..+4.1]%"), "table:\n{text}");

    // Swapped sides give right-open interval `[-4.0, 0.0)` (-2.97% change, so Faster at 2% margin) with `[..)` brackets!
    let rep_rev = compare_runs(&a, &b, CompareOptions { min_change_pct: 2.0 });
    assert_eq!(rep_rev.verdict, CompareVerdict::Faster);
    assert_eq!(rep_rev.metrics[0].hl_diff_ci, [-4.0, 0.0]);
    assert_eq!(rep_rev.metrics[0].hl_diff_ci_open, [false, true]);
    assert_eq!(rep_rev.metrics[0].pct_ci_open, Some([false, true]));
    let text_rev = format_compare_text(&rep_rev);
    assert!(rep_rev.summary.contains(" to +0.0) %"), "summary_rev: {}", rep_rev.summary);
    assert!(text_rev.contains("..+0.0)%"), "table_rev:\n{text_rev}");
}

#[test]
fn finding_13_multiple_lens_status_events_join_notes_and_keep_incomplete() {
    let make = |label: &str, events: serde_json::Value| {
        parse_run_json(
            label,
            &json!({
                "exit_code": 0,
                "duration_ms": 1000,
                "lens_digest": {"signal": "quiet", "frames": {"count": 100, "spikes": 0, "p50_ms": 10.0}},
                "lens_events": events
            })
            .to_string(),
        )
        .unwrap()
    };

    // 1. Reviewer's `knownstatus`: guest `complete: false` + host `no_gpu_timestamps` afterwards.
    let b: Vec<_> = (0..4).map(|i| make(&format!("b{i}"), json!([]))).collect();
    let a: Vec<_> = (0..4)
        .map(|i| {
            make(
                &format!("a{i}"),
                json!([
                    {"source": "guest", "kind": "lens.status", "data": {"complete": false, "notes": ["frame events missing"]}},
                    {"source": "host", "kind": "lens.status", "data": {"reason": "no_gpu_timestamps"}}
                ]),
            )
        })
        .collect();
    assert!(a[0].status_incomplete);
    assert_eq!(a[0].status_notes, vec!["frame events missing", "no_gpu_timestamps"]);

    let rep = compare_runs(&b, &a, CompareOptions::default());
    let inc_warn = rep
        .warnings
        .iter()
        .find(|w| w.kind == WarningKind::IncompleteCapture)
        .expect("must not drop guest incomplete warning after host lens.status");
    assert!(inc_warn.message.contains("frame events missing"));
    assert!(inc_warn.message.contains("no_gpu_timestamps"));

    // 2. Normal Mac guest `NO_SAMPLING`-only status + host `no_kosm_commits` stays NOT incomplete!
    const NO_SAMP: &str = "this guest's processor can't sample, so on_ms is measured from thread switches";
    let mac_ok = make(
        "mac",
        json!([
            {"source": "guest", "kind": "lens.status", "data": {"complete": false, "notes": [NO_SAMP]}},
            {"source": "host", "kind": "lens.status", "data": {"reason": "no_kosm_commits", "detail": "No Kosmodrom commits"}}
        ]),
    );
    assert!(!mac_ok.status_incomplete);
    assert_eq!(mac_ok.status_notes, vec![NO_SAMP, "No Kosmodrom commits"]);
}

#[test]
fn new_mac_gpu_frames_fields_exclude_below_95_coverage_and_surface_estimated_starts_and_gpu_bound_frames() {
    let make_gpu = |label: &str, covered_pct: u64, gpu_p50: f64, gbf: Option<u64>, est: u64, scope: &str| {
        let mut gf = json!({
            "pid": 100,
            "scope": scope,
            "frames": 300,
            "covered_pct": covered_pct,
            "gpu_ms": {"p50": gpu_p50, "p95": gpu_p50 * 1.5, "max": gpu_p50 * 2.0},
            "gpu_total_ms": gpu_p50 * 300.0,
            "bound": "wait",
            "starts_estimated": est
        });
        if let Some(n) = gbf {
            gf["gpu_bound_frames"] = json!(n);
        }
        if covered_pct < 95 {
            gf["incomplete_reason"] = json!("rows_lost");
        }
        parse_run_json(
            label,
            &json!({
                "exit_code": 0,
                "duration_ms": 5000,
                "lens_digest": {
                    "signal": "quiet",
                    "frames": {"count": 300, "spikes": 0, "p50_ms": 10.0},
                    "gpu": {"frame_ms": gpu_p50, "busy_pct": 40, "bound": "wait"}
                },
                "lens_events": [{"source": "host", "kind": "gpu.frames", "data": gf}]
            })
            .to_string(),
        )
        .unwrap()
    };

    // 1. `covered_pct: 94` excludes GPU values (even if digest.gpu was populated) and warns `LowGpuCoverage`.
    let low = make_gpu("low", 94, 4.3, Some(10), 100, "process");
    assert!(low.gpu_excluded_low_coverage);
    assert_eq!(low.gpu_frame_ms, None);
    assert_eq!(low.bound, None);
    assert_eq!(low.gpu_bound_frames, None);

    // 2. `covered_pct: 95` IS included, reads `gpu_bound_frames` and `starts_estimated`.
    let ok_b: Vec<_> = (0..6).map(|i| make_gpu(&format!("b{i}"), 95, 4.0, Some(10), 0, "process")).collect();
    let ok_a: Vec<_> =
        (0..6).map(|i| make_gpu(&format!("a{i}"), 100, 4.0, Some(150), 300, "process")).collect();
    let low_a: Vec<_> =
        (0..6).map(|i| make_gpu(&format!("la{i}"), 94, 12.0, Some(200), 0, "process")).collect();

    // Comparing 95%+ BEFORE against 94% AFTER: GPU values on AFTER are NOT compared -> MissingMetric + LowGpuCoverage + Unclear!
    let rep_low = compare_runs(&ok_b, &low_a, CompareOptions::default());
    assert_eq!(rep_low.verdict, CompareVerdict::Unclear);
    assert_eq!(rep_low.exit_code, 2);
    assert!(rep_low.warnings.iter().any(|w| w.kind == WarningKind::LowGpuCoverage));
    assert!(rep_low.missing_metrics.iter().any(|m| m.metric == MetricId::GpuFrameMs));
    assert!(!rep_low.metrics.iter().any(|m| m.metric == MetricId::GpuFrameMs));

    // Comparing 95%+ BEFORE against 100% AFTER with `starts_estimated: 300` and shifted `gpu_bound_frames`:
    let rep_ok = compare_runs(&ok_b, &ok_a, CompareOptions::default());
    assert_eq!(rep_ok.verdict, CompareVerdict::Same);
    assert!(rep_ok.warnings.iter().any(|w| w.kind == WarningKind::EstimatedGpuStarts));
    assert_eq!(rep_ok.facts.before.gpu_bound_frames_total, Some(60));
    assert_eq!(rep_ok.facts.after.gpu_bound_frames_total, Some(900));
    assert!(rep_ok.facts.notes.iter().any(|n| n.contains("gpu-bound frames")));

    // 3. `scope: "machine"` is ignored for per-command GPU values (when digest.gpu is absent).
    let mach = parse_run_json(
        "mach",
        &json!({
            "exit_code": 0,
            "duration_ms": 1000,
            "lens_digest": {"signal": "quiet"},
            "lens_events": [{
                "source": "host",
                "kind": "gpu.frames",
                "data": {"pid": null, "scope": "machine", "frames": 0, "covered_pct": 100, "gpu_ms": {"p50": 5.0}, "bound": "gpu"}
            }]
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(mach.gpu_frame_ms, None);
    assert_eq!(mach.bound, None);
}
