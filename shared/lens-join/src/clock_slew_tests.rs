// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unit tests for NTP/chrony slew rate scaling in exact clock alignment and `frame.times` decoding.

use super::way_tests::{MS, S};
use super::*;
use guesthouse_guest_exec::ClockSync;
use guesthouse_lens_l0::{CLOCK_FLAG_HAS_COUNTER_OFFSET, ClockLine};
use serde_json::{Value, json};

#[test]
fn exact_clock_scales_ntp_slew_across_long_runs() {
    // 600 s run with +500 ppm Linux CLOCK_MONOTONIC slew relative to 24 MHz CNTVCT_EL0:
    // without rate scaling, qpc_end would drift by 300 ms; with rate scaling it aligns within < 1 us.
    let host_start_mach = 1_000 * S;
    let cnt_dur_s = 600u64;
    let cnt_freq = 24_000_000u64;
    let cnt_start = 10_000_000u64;
    let cnt_end = cnt_start + cnt_dur_s * cnt_freq; // exact 600.000_000 s on CNTVCT_EL0
    let qpc_start = 50 * S;
    // +500 ppm slew: CLOCK_MONOTONIC advances 600.300_000 s over the same 600.000_000 s hardware interval.
    let qpc_end = qpc_start + cnt_dur_s * S + 300 * MS;

    let sync = ClockSync {
        guest_start_ns: 1_700_000_000 * S,
        guest_end_ns: 1_700_000_000 * S + cnt_dur_s * S + 300 * MS,
        qpc_freq: S,
        qpc_start,
        qpc_end,
        counter_start: Some(cnt_start),
        counter_end: Some(cnt_end),
        counter_freq: Some(cnt_freq),
    };
    let host_start_ticks = (host_start_mach / S) * cnt_freq;
    let offset = (host_start_ticks as i64) - (cnt_start as i64);
    let clock_lines = vec![
        ClockLine {
            mach_ns: host_start_mach,
            wall_ns: 1_700_000_000 * S,
            counter_offset: offset,
            timebase_numer: 125,
            timebase_denom: 3,
            flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
            ..ClockLine::default()
        },
        ClockLine {
            mach_ns: host_start_mach + cnt_dur_s * S,
            wall_ns: 1_700_000_000 * S + cnt_dur_s * S,
            counter_offset: offset,
            timebase_numer: 125,
            timebase_denom: 3,
            flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
            ..ClockLine::default()
        },
    ];
    let bracket = HostClockBracket {
        from_wall_ns: 1_700_000_000 * S,
        to_wall_ns: 1_700_000_000 * S + cnt_dur_s * S + 50 * MS,
        from_mach_ns: Some(host_start_mach),
        to_mach_ns: Some(host_start_mach + cnt_dur_s * S + 50 * MS),
    };
    let model = ClockModel::build(Some(&sync), &clock_lines, bracket);
    assert_eq!(model.alignment(), crate::clock::ClockAlignment::Exact);

    // Start, midpoint (300 s), and end (600 s) all stay aligned within 1 microsecond.
    let start_mapped = model.qpc_to_mach_ns(qpc_start).expect("start");
    let mid_mapped = model.qpc_to_mach_ns(qpc_start + 300 * S + 150 * MS).expect("mid");
    let end_mapped = model.qpc_to_mach_ns(qpc_end).expect("end");
    let end_via_add =
        model.qpc_plus_ns_to_mach_ns(qpc_start, cnt_dur_s * S + 300 * MS).expect("end_add").mach_ns;

    assert!(start_mapped.abs_diff(host_start_mach) <= 1_000);
    assert!(mid_mapped.abs_diff(host_start_mach + 300 * S) <= 1_000);
    assert!(end_mapped.abs_diff(host_start_mach + cnt_dur_s * S) <= 1_000);
    assert!(end_via_add.abs_diff(host_start_mach + cnt_dur_s * S) <= 1_000);
}

#[test]
fn decode_frame_times_keeps_slow_stalls_under_ntp_slew_and_handles_pause_jump() {
    use crate::guest_events::decode_frame_times_detailed;

    let cnt_freq = 24_000_000u64;
    let host_start_mach = 1_000 * S;
    let host_start_ticks = (host_start_mach / S) * cnt_freq;
    let cnt_start = 10_000_000u64;
    let offset0 = (host_start_ticks as i64) - (cnt_start as i64);
    let qpc_start = 50 * S;

    let mk_frame_times = |pid: u32, from_qpc: u64, first: u64, unit_ns: u64, deltas: &[u64]| -> Value {
        json!({
            "id": format!("g-ft-{pid}-{first}"),
            "ts_ns": 1_700_000_000 * S,
            "source": "guest",
            "kind": "frame.times",
            "pid": pid,
            "data": {
                "pid": pid,
                "from_qpc": from_qpc,
                "first": first,
                "count": deltas.len() + 1,
                "unit_ns": unit_ns,
                "deltas": encode_uleb128_base64(deltas),
            }
        })
    };

    // 1. 901 frames at ~16.667 ms with a 250 ms stall in a 60 s run, tested at both 15 ppm and 500 ppm.
    for slew_ppm in [15u64, 500u64] {
        let cnt_dur_s = 60u64;
        let cnt_end = cnt_start + cnt_dur_s * cnt_freq;
        let qpc_slew_ns = cnt_dur_s * slew_ppm * 1_000; // 60 s * ppm * 1e-6 * 1e9
        let qpc_end = qpc_start + cnt_dur_s * S + qpc_slew_ns;

        let sync = ClockSync {
            guest_start_ns: 1_700_000_000 * S,
            guest_end_ns: 1_700_000_000 * S + cnt_dur_s * S + qpc_slew_ns,
            qpc_freq: S,
            qpc_start,
            qpc_end,
            counter_start: Some(cnt_start),
            counter_end: Some(cnt_end),
            counter_freq: Some(cnt_freq),
        };
        let clock_lines = vec![
            ClockLine {
                mach_ns: host_start_mach,
                wall_ns: 1_700_000_000 * S,
                counter_offset: offset0,
                timebase_numer: 125,
                timebase_denom: 3,
                flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
                ..ClockLine::default()
            },
            ClockLine {
                mach_ns: host_start_mach + cnt_dur_s * S,
                wall_ns: 1_700_000_000 * S + cnt_dur_s * S,
                counter_offset: offset0,
                timebase_numer: 125,
                timebase_denom: 3,
                flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
                ..ClockLine::default()
            },
        ];
        let bracket = HostClockBracket {
            from_wall_ns: 1_700_000_000 * S,
            to_wall_ns: 1_700_000_000 * S + cnt_dur_s * S + 50 * MS,
            from_mach_ns: Some(host_start_mach),
            to_mach_ns: Some(host_start_mach + cnt_dur_s * S + 50 * MS),
        };
        let model = ClockModel::build(Some(&sync), &clock_lines, bracket);
        assert_eq!(model.alignment(), crate::clock::ClockAlignment::Exact);

        let mut deltas_us = vec![16_667u64; 901];
        deltas_us[450] = 250_000; // 250 ms stall
        let ft = mk_frame_times(42, qpc_start + 1_000_000, 1, 1_000, &deltas_us);
        let decoded = decode_frame_times_detailed(&[ft], &model);
        let frames = decoded.by_pid.get(&42).expect("decoded frames");
        assert_eq!(frames.len(), 901, "all 901 frames (incl. 250 ms stall) must survive at {slew_ppm} ppm");
        assert_eq!(decoded.excluded_pause_by_pid.get(&42).copied().unwrap_or(0), 0);
        assert!(
            frames.iter().any(|f| f.dur_ns == 250 * MS),
            "250 ms stall must be retained at {slew_ppm} ppm"
        );
    }

    // 2. +500 ppm slew combined with a 30 s mid-run VM pause jump: both sides map cleanly and a
    // frame crossing the pause is still excluded.
    let active_s = 60u64;
    let pause_s = 30u64;
    let cnt_end = cnt_start + active_s * cnt_freq;
    let qpc_slew_ns = active_s * 500 * 1_000; // +30 ms over 60 s
    let qpc_end = qpc_start + active_s * S + qpc_slew_ns;
    let offset1 = offset0 + (pause_s * cnt_freq) as i64;
    let sync = ClockSync {
        guest_start_ns: 1_700_000_000 * S,
        guest_end_ns: 1_700_000_000 * S + (active_s + pause_s) * S,
        qpc_freq: S,
        qpc_start,
        qpc_end,
        counter_start: Some(cnt_start),
        counter_end: Some(cnt_end),
        counter_freq: Some(cnt_freq),
    };
    let clock_lines = vec![
        ClockLine {
            mach_ns: host_start_mach,
            wall_ns: 1_700_000_000 * S,
            counter_offset: offset0,
            timebase_numer: 125,
            timebase_denom: 3,
            flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
            ..ClockLine::default()
        },
        ClockLine {
            mach_ns: host_start_mach + 29 * S,
            wall_ns: 1_700_000_000 * S + 29 * S,
            counter_offset: offset0,
            timebase_numer: 125,
            timebase_denom: 3,
            flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
            ..ClockLine::default()
        },
        ClockLine {
            mach_ns: host_start_mach + (30 + pause_s) * S,
            wall_ns: 1_700_000_000 * S + (30 + pause_s) * S,
            counter_offset: offset1,
            timebase_numer: 125,
            timebase_denom: 3,
            flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
            ..ClockLine::default()
        },
        ClockLine {
            mach_ns: host_start_mach + (active_s + pause_s) * S,
            wall_ns: 1_700_000_000 * S + (active_s + pause_s) * S,
            counter_offset: offset1,
            timebase_numer: 125,
            timebase_denom: 3,
            flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
            ..ClockLine::default()
        },
    ];
    let bracket = HostClockBracket {
        from_wall_ns: 1_700_000_000 * S,
        to_wall_ns: 1_700_000_000 * S + (active_s + pause_s) * S + 50 * MS,
        from_mach_ns: Some(host_start_mach),
        to_mach_ns: Some(host_start_mach + (active_s + pause_s) * S + 50 * MS),
    };
    let model = ClockModel::build(Some(&sync), &clock_lines, bracket);
    assert_eq!(model.alignment(), crate::clock::ClockAlignment::Exact);

    // Pre-pause point (10 s active -> 10.005 s slewed QPC) and post-pause point (50 s active -> 50.025 s slewed QPC).
    let pre = model.qpc_to_mach_ns(qpc_start + 10 * S + 5 * MS).expect("pre");
    let post = model.qpc_to_mach_ns(qpc_start + 50 * S + 25 * MS).expect("post");
    assert!(pre.abs_diff(host_start_mach + 10 * S) <= 1_000);
    assert!(post.abs_diff(host_start_mach + (50 + pause_s) * S) <= 1_000);

    // Also decode `frame.times` across the pause under +500 ppm slew: pre-pause and post-pause
    // 250 ms stalls both survive while the frame spanning the jump is excluded.
    let pre_ft = mk_frame_times(42, qpc_start + 10 * S + 5 * MS, 1, 1_000, &[16_667, 250_000]);
    let jump_ft = mk_frame_times(42, qpc_start + 28 * S + 500 * MS, 10, 1_000, &[3_000_000]);
    let post_ft = mk_frame_times(42, qpc_start + 50 * S + 25 * MS, 20, 1_000, &[250_000, 16_667]);
    let decoded_pause = decode_frame_times_detailed(&[pre_ft, jump_ft, post_ft], &model);
    let kept = decoded_pause.by_pid.get(&42).expect("pre and post frames");
    assert_eq!(kept.len(), 4, "2 pre-pause + 2 post-pause frames must be kept");
    assert_eq!(
        decoded_pause.excluded_pause_by_pid.get(&42).copied().unwrap_or(0),
        1,
        "frame crossing the 30 s VM pause must be excluded"
    );
    assert!(kept[0].start_mach_ns.abs_diff(host_start_mach + 10 * S) <= 1_000);
    assert!(kept[2].start_mach_ns.abs_diff(host_start_mach + (50 + pause_s) * S) <= 1_000);
}
