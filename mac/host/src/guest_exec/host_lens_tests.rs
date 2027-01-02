// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use guesthouse_lens_capture::{MAX_DIGEST_BYTES, serialized_len};
use std::fs;
use std::path::PathBuf;

const S: u64 = 1_000_000_000;
const MS: u64 = 1_000_000;
/// A command from 100 to 110 seconds.
const TIME: CommandTime = CommandTime { from_ns: 100 * S, to_ns: 110 * S };

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("gh-host-lens-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, name: &str, rows: &[String]) {
        fs::write(self.0.join(name), rows.concat()).unwrap();
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn row(id: u64, ts_ns: u64, kind: &str, data: Value) -> String {
    guesthouse_lens_l0::format_host_line(7, "windows-11", id, ts_ns, kind, &data.to_string())
}

fn vram(id: u64, ts_ns: u64, used_mib: u64) -> String {
    row(
        id,
        ts_ns,
        "gpu.vram",
        json!({ "used_bytes": used_mib * MIB, "footprint_bytes": 9, "hostmem_bytes": 0 }),
    )
}

fn refused(id: u64, ts_ns: u64, what: &str) -> String {
    let detail = "Fragment input(s) `user(reg0_0)` mismatching mesh shader output type(s)";
    let data = json!({ "space": null, "stopped": false, "reason": "kosm_pipeline_refused", "what": what, "detail": detail });
    row(id, ts_ns, "gpu.fault", data)
}

fn pipelines(id: u64, ts_ns: u64, built: u64, wait_ms: f64, wait_max_ms: f64) -> String {
    let data = json!({ "queued": built, "built": built, "refused": 0, "archive_hits": 0, "build_ms": 1.0,
        "build_max_ms": 1.0, "waits": 1, "wait_ms": wait_ms, "wait_max_ms": wait_max_ms, "archive_open_ms": 5.0 });
    row(id, ts_ns, "gpu.pipelines", data)
}

/// What a guest's Lens says of a run in which nothing stood out. Its clock is 5 seconds ahead.
fn quiet() -> LensResult {
    let sync = ClockSync {
        guest_start_ns: 105 * S,
        guest_end_ns: 115 * S,
        qpc_freq: 1,
        qpc_start: 0,
        qpc_end: 1,
        ..ClockSync::default()
    };
    let digest = LensDigest {
        signal: LensSignal::Quiet,
        run_id: "r-1-1".into(),
        primary_id: None,
        exception: None,
        own_frame: None,
        threads: None,
        gpu: None,
        faults: None,
        frames: None,
        hotspots: vec![],
        vram: Some(DigestVram { live_mb: Some(0), peak_mb: Some(57), ..DigestVram::default() }),
        alloc_hotspots: vec![],
        next: None,
    };
    LensResult { clock_sync: Some(sync), lens_digest: Some(digest), ..LensResult::default() }
}

fn merged(dir: &Dir, mut lens: LensResult) -> LensResult {
    let ahead = lens.clock_sync.as_ref().and_then(|sync| guest_ahead_ns(sync, TIME));
    add_rows(&mut lens, Rows::read(&dir.0, TIME), "Win11", TIME, ahead);
    lens
}

fn events<'a>(lens: &'a LensResult, kind: &str) -> Vec<&'a Value> {
    lens.lens_events.iter().filter(|event| event["kind"] == kind).collect()
}

#[test]
fn the_macs_video_memory_stands_in_for_what_the_guest_cannot_see() {
    let dir = Dir::new("vram");
    dir.write(
        LENS_EVENTS_FILE,
        &[
            vram(1, 40 * S, 9_000),
            // Nothing changed from here to the start, so there is no newer row.
            vram(2, 50 * S, 300),
            vram(3, 101 * S, 2_100),
            vram(4, 104 * S, 1_900),
            // Long after the end.
            vram(5, 111 * S, 7_000),
        ],
    );
    let lens = merged(&dir, quiet());
    let of_digest = lens.lens_digest.as_ref().unwrap().vram.unwrap();
    assert_eq!((of_digest.live_mb, of_digest.peak_mb), (Some(1_900), Some(2_100)));
    assert_eq!(of_digest.source, Some(VramSource::HostMetal));
    let [event] = events(&lens, "gpu.vram")[..] else { panic!("one event: {:?}", lens.lens_events) };
    assert_eq!(event["data"]["start_used_bytes"], 300 * MIB);
    assert_eq!(event["data"]["peak_used_bytes"], 2_100 * MIB);
    assert_eq!(event["data"]["used_bytes"], 1_900 * MIB);
    assert_eq!((&event["source"], &event["vm"]), (&"host".into(), &"Win11".into()));
    // The peak was at 101 seconds here, which was 106 in the guest.
    assert_eq!((&event["ts_ns"], &event["guest_ts_ns"]), (&(101 * S).into(), &(106 * S).into()));
}

#[test]
fn a_short_command_has_the_video_memory_from_before_it() {
    let dir = Dir::new("vram-before");
    dir.write(LENS_EVENTS_FILE, &[vram(1, 20 * S, 800)]);
    let of_digest = merged(&dir, quiet()).lens_digest.unwrap().vram.unwrap();
    assert_eq!((of_digest.live_mb, of_digest.peak_mb), (Some(800), Some(800)));
}

#[test]
fn what_the_guest_measured_itself_stays_if_it_is_more() {
    let dir = Dir::new("vram-guest");
    dir.write(LENS_EVENTS_FILE, &[vram(1, 101 * S, 50)]);
    let of_digest = merged(&dir, quiet()).lens_digest.unwrap().vram.unwrap();
    assert_eq!((of_digest.peak_mb, of_digest.source), (Some(57), None));
}

#[test]
fn pipelines_that_were_refused_are_counted_and_pointed_at() {
    let dir = Dir::new("refused");
    dir.write(
        LENS_EVENTS_FILE,
        &[
            refused(1, 90 * S, "render"),
            refused(2, 101 * S, "mesh"),
            refused(3, 102 * S, "mesh"),
            refused(4, 103 * S, "mesh"),
            refused(5, 104 * S, "compute"),
        ],
    );
    let lens = merged(&dir, quiet());
    let faults = events(&lens, "gpu.fault");
    assert_eq!(faults.len(), 2);
    assert_eq!((&faults[0]["id"], &faults[0]["data"]["what"]), (&"h7-2".into(), &"mesh".into()));
    assert_eq!(
        (&faults[0]["data"]["times"], &faults[0]["data"]["last_ts_ns"]),
        (&3.into(), &(103 * S).into())
    );
    assert!(faults[1]["data"].get("times").is_none());
    let digest = lens.lens_digest.unwrap();
    // No draw came out of them, but nothing came to a halt either.
    assert_eq!(digest.signal, LensSignal::Quiet);
    assert_eq!(
        (digest.primary_id.as_deref(), digest.next.as_deref()),
        (Some("h7-2"), Some("inspect gpu.fault"))
    );
}

#[test]
fn a_halt_of_the_gpu_counts_more_than_slow_frames_and_less_than_a_crash() {
    let dir = Dir::new("halt");
    let lost = json!({ "space": 3, "stopped": true, "reason": "guest_context_lost" });
    let closing = json!({ "queue": null, "fence_value": null, "reason": "kosm_close_timeout" });
    let after = |signal, rows: &[String]| {
        dir.write(LENS_EVENTS_FILE, rows);
        let mut lens = quiet();
        lens.lens_digest.as_mut().unwrap().signal = signal;
        merged(&dir, lens).lens_digest.unwrap()
    };
    let lost = [row(1, 109 * S, "gpu.fault", lost)];
    let digest = after(LensSignal::FrameStall, &lost);
    assert_eq!((digest.signal, digest.primary_id.as_deref()), (LensSignal::GpuStall, Some("h7-1")));
    assert_eq!(after(LensSignal::Crash, &lost).signal, LensSignal::Crash);
    let closing = [row(1, 110 * S, "gpu.queue_stall", closing)];
    assert_eq!(after(LensSignal::Quiet, &closing).signal, LensSignal::Quiet);
}

#[test]
fn pipelines_are_said_for_the_commands_time_alone() {
    let dir = Dir::new("pipelines");
    dir.write(
        LENS_EVENTS_FILE,
        &[
            pipelines(1, 60 * S, 40, 100.0, 90.0),
            pipelines(2, 101 * S, 50, 130.5, 90.0),
            pipelines(3, 109 * S, 66, 180.2, 95.0),
        ],
    );
    let lens = merged(&dir, quiet());
    let data = &events(&lens, "gpu.pipelines")[0]["data"];
    assert_eq!(
        (&data["built"], &data["wait_ms"], &data["wait_max_ms"]),
        (&26.into(), &80.2.into(), &95.0.into())
    );
    // The longest build was before the command, and the store was open by then.
    assert!(data.get("build_max_ms").is_none() && data.get("archive_open_ms").is_none());

    // The store was opened meanwhile.
    let not_open =
        pipelines(1, 60 * S, 40, 100.0, 90.0).replace("\"archive_open_ms\":5.0", "\"archive_open_ms\":0.0");
    dir.write(LENS_EVENTS_FILE, &[not_open, pipelines(2, 109 * S, 66, 180.2, 95.0)]);
    assert_eq!(events(&merged(&dir, quiet()), "gpu.pipelines")[0]["data"]["archive_open_ms"], 5.0);

    // A helper that started anew counts from 0.
    dir.write(LENS_EVENTS_FILE, &[pipelines(1, 60 * S, 40, 100.0, 90.0), pipelines(2, 109 * S, 6, 1.0, 1.0)]);
    let lens = merged(&dir, quiet());
    let data = &events(&lens, "gpu.pipelines")[0]["data"];
    assert_eq!((&data["built"], &data["archive_open_ms"]), (&6.into(), &5.0.into()));
}

#[test]
fn the_frames_the_mac_showed_are_one_event() {
    let dir = Dir::new("presents");
    let rollup = |id, ts_ns, count: u64, max_ms: f64, spikes: u64| {
        row(
            id,
            ts_ns,
            "gpu.present",
            json!({ "layer": "rollup", "count": count, "max_ms": max_ms, "spikes": spikes }),
        )
    };
    let spike = row(9, 102 * S, "gpu.present", json!({ "layer": "frame_done", "seq": 5 }));
    dir.write(
        LENS_EVENTS_FILE,
        &[
            rollup(1, 99 * S, 9, 9.0, 9),
            rollup(2, 101 * S, 60, 11_501.8, 0),
            spike,
            rollup(3, 103 * S, 31, 480.2, 1),
        ],
    );
    let lens = merged(&dir, quiet());
    let [event] = events(&lens, "gpu.present")[..] else { panic!("one event: {:?}", lens.lens_events) };
    assert_eq!(event["data"], json!({ "layer": "run", "count": 91, "spikes": 1, "max_ms": 480.2 }));
}

#[test]
fn rows_are_found_across_the_change_to_a_fresh_file_and_each_once() {
    let dir = Dir::new("rotated");
    let in_both = refused(3, 101 * S, "mesh");
    dir.write(
        LENS_EVENTS_PREVIOUS_FILE,
        &[vram(1, 30 * S, 400), refused(2, 100 * S, "render"), in_both.clone()],
    );
    dir.write(LENS_EVENTS_FILE, &[in_both, vram(4, 105 * S, 500)]);
    let lens = merged(&dir, quiet());
    assert_eq!(events(&lens, "gpu.fault").len(), 2);
    assert!(events(&lens, "gpu.fault").iter().all(|event| event["data"].get("times").is_none()));
    assert_eq!(events(&lens, "gpu.vram")[0]["data"]["start_used_bytes"], 400 * MIB);
}

#[test]
fn only_rows_of_the_commands_time_count_whatever_else_is_in_the_file() {
    let dir = Dir::new("window");
    let forged = refused(1, 105 * S, "mesh").replace("\"source\":\"host\"", "\"source\":\"guest\"");
    let cut_off = refused(2, 105 * S, "mesh")[..60].to_owned() + "\n";
    dir.write(
        LENS_EVENTS_FILE,
        &[
            forged,
            cut_off,
            "no row\n\n".into(),
            refused(3, 100 * S - 101 * MS, "a"),
            refused(4, 100 * S - 99 * MS, "b"),
            refused(5, 110 * S + 199 * MS, "c"),
            refused(6, 110 * S + 201 * MS, "d"),
        ],
    );
    let lens = merged(&dir, quiet());
    let what: Vec<&str> =
        lens.lens_events.iter().map(|event| event["data"]["what"].as_str().unwrap()).collect();
    assert_eq!(what, ["b", "c"]);
}

#[test]
fn without_a_log_or_without_lens_the_result_stays_as_it_is() {
    let dir = Dir::new("none");
    assert_eq!(merged(&dir, quiet()), quiet());
    dir.write(LENS_EVENTS_FILE, &[vram(1, 20 * S, 800)]);
    assert!(Rows::read(&dir.0, TIME).vram_before.is_some());
    let mut result = ExecResult::exited(0);
    add_host_events(&mut result, &dir.0, "Win11", now_ns() - S, mach_now_ns().saturating_sub(S), false);
    assert!(result.lens.is_none());
    // No link is followed.
    fs::rename(dir.0.join(LENS_EVENTS_FILE), dir.0.join("other")).unwrap();
    std::os::unix::fs::symlink(dir.0.join("other"), dir.0.join(LENS_EVENTS_FILE)).unwrap();
    assert!(Rows::read(&dir.0, TIME).vram_before.is_none());
}

#[test]
fn many_different_rows_keep_to_their_limits() {
    let dir = Dir::new("many");
    let rows: Vec<String> = (0..500).map(|at| refused(at, 101 * S + at, &format!("mesh{at}"))).collect();
    dir.write(LENS_EVENTS_FILE, &rows);
    let mut lens = quiet();
    let digest = lens.lens_digest.as_mut().unwrap();
    digest.own_frame = Some("f".repeat(300));
    digest.next = Some("n".repeat(200));
    let lens = merged(&dir, lens);
    assert!(serde_json::to_vec(&lens.lens_events).unwrap().len() <= MOST_BYTES);
    assert_eq!(lens.lens_events.len() as u32 + lens.lens_events_dropped.unwrap(), 500);
    assert!(serialized_len(lens.lens_digest.as_ref().unwrap()) <= MAX_DIGEST_BYTES);
}

#[test]
fn a_guests_clock_is_told_by_when_it_got_the_command() {
    let sync = |start, end| ClockSync { guest_start_ns: start, guest_end_ns: end, ..ClockSync::default() };
    // The clocks agree. The command was there after 20 ms and over after 7 s, and the report took the rest.
    let same = sync(100 * S + 20 * MS, 107 * S);
    let ahead = guest_ahead_ns(&same, TIME);
    assert_eq!(ahead, Some(i128::from(20 * MS)));
    assert_eq!(TIME.until_the_commands_end(Some(&same), ahead).to_ns, 107 * S - 20 * MS);
    assert_eq!(guest_ahead_ns(&sync(90 * S, 100 * S), TIME), Some(-i128::from(10 * S)));
    // More time went by in the guest than here, so one of the clocks was set meanwhile.
    assert_eq!(guest_ahead_ns(&sync(100 * S, 190 * S), TIME), None);
    for none in [ClockSync::default(), sync(100 * S, 0)] {
        assert_eq!(guest_ahead_ns(&none, TIME), None);
        assert_eq!(TIME.until_the_commands_end(Some(&none), None).to_ns, TIME.to_ns);
    }
}

#[test]
fn a_halt_is_not_lost_among_many_refused_pipelines() {
    let dir = Dir::new("halt-among-many");
    for many in [40, 64, 400] {
        let mut rows: Vec<String> =
            (0..many).map(|at| refused(at, 101 * S + at, &format!("mesh{at}"))).collect();
        let halt = json!({ "queue": 0, "fence_value": 1, "reason": "guest_metal_timeout" });
        rows.push(vram(900, 102 * S, 2_000));
        rows.push(row(901, 109 * S, "gpu.queue_stall", halt));
        dir.write(LENS_EVENTS_FILE, &rows);
        let lens = merged(&dir, quiet());
        let digest = lens.lens_digest.as_ref().unwrap();
        assert_eq!((digest.signal, digest.primary_id.as_deref()), (LensSignal::GpuStall, Some("h7-901")));
        assert_eq!(events(&lens, "gpu.queue_stall").len(), 1, "{many}");
        assert_eq!(events(&lens, "gpu.vram").len(), 1, "{many}");
        let times: Vec<u64> = lens.lens_events.iter().map(ts_of).collect();
        assert!(times.is_sorted());
    }
}

#[test]
fn more_video_memory_than_the_machine_may_have_is_said_by_itself() {
    let dir = Dir::new("cap");
    let cap = |id, ts_ns| {
        let data = json!({ "cap_exceeded": true, "wanted_bytes": MIB, "used_bytes": 9_000 * MIB, "cap_bytes": 8_000 * MIB });
        row(id, ts_ns, "gpu.vram", data)
    };
    // The first one is not of this command.
    dir.write(LENS_EVENTS_FILE, &[vram(1, 80 * S, 700), cap(2, 90 * S), vram(3, 101 * S, 900)]);
    let lens = merged(&dir, quiet());
    assert!(events(&lens, "gpu.vram").iter().all(|event| event["data"].get("cap_exceeded").is_none()));
    assert_eq!(lens.lens_digest.unwrap().vram.unwrap().peak_mb, Some(900));

    dir.write(LENS_EVENTS_FILE, &[vram(1, 80 * S, 700), cap(2, 102 * S), vram(3, 103 * S, 9_500)]);
    let lens = merged(&dir, quiet());
    assert_eq!(events(&lens, "gpu.vram").len(), 2);
    let digest = lens.lens_digest.unwrap();
    assert_eq!((digest.signal, digest.primary_id.as_deref()), (LensSignal::VramCap, Some("h7-2")));
}

#[test]
fn rows_stay_found_while_the_log_is_moved_to_its_other_file() {
    use guesthouse_lens_l0::rotate_own_slots;
    let dir = Dir::new("moving");
    let lost = json!({ "space": 3, "stopped": true, "reason": "guest_context_lost" });
    let mut rows: Vec<String> = (0..20_000).map(|at| vram(at, 50 * S + at * MS, at)).collect();
    rows.push(pipelines(30_000, 51 * S, 1, 1.0, 1.0));
    rows.push(row(30_001, 109 * S, "gpu.fault", lost));
    for _ in 0..30 {
        dir.write(LENS_EVENTS_FILE, &rows);
        dir.write(LENS_EVENTS_PREVIOUS_FILE, &[]);
        let open = |name| OpenOptions::new().read(true).write(true).open(dir.0.join(name)).unwrap();
        let (active, previous) = (open(LENS_EVENTS_FILE), open(LENS_EVENTS_PREVIOUS_FILE));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _lock = FlockGuard::acquire_bounded(active.as_raw_fd(), Duration::from_secs(5)).unwrap();
                let size = active.metadata().unwrap().len();
                rotate_own_slots(active.as_raw_fd(), previous.as_raw_fd(), size).unwrap();
            });
            let found = Rows::read(&dir.0, TIME);
            assert_eq!(found.of_kind(FAULT_KIND).count(), 1);
        });
    }
}
