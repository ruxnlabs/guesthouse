// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::tests::temp_dir;
use super::*;
use guesthouse_helper_mac::lens_log::LENS_EVENTS_FILE;
use std::fs;

#[test]
fn a_pipeline_that_metal_refused_is_said_with_its_reason() {
    let dir = temp_dir("refused-pipeline");
    {
        let session = LensSession::open_with_limit(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
        let h = session.handle();
        let why = "Fragment input(s) `user(reg0_0)` mismatching \"mesh\" shader output (AGXMetalG18G:3)";
        h.record_kosm_log(1, &format!("mesh pipeline refused: {why}"));
        h.record_kosm_log(1, "render pipeline refused: no function");
        // What the store says when it opened is no fault.
        h.record_kosm_log(2, "pipeline store /x: 3 archives, 9 bytes, open after 0.3 ms");
        h.record_kosm_log(1, " pipeline refused: ");
        h.record_kosm_log(1, "library 7 (9 bytes, kind 1) refused: program_source:1:1: error: unknown type");
        // The guest names the functions in Metal's reason.
        h.record_kosm_log(1, "mesh pipeline refused: error in function vkQueueSubmit failed (-4)");
    }
    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let rows: Vec<&str> = text.lines().collect();
    assert_eq!(rows.len(), 4, "{text}");
    let of = "\"kind\":\"gpu.fault\",\"pid\":null,\"proc\":null,\"data\":{\"space\":null,\"stopped\":false,\
              \"reason\":\"kosm_pipeline_refused\",";
    assert!(rows.iter().all(|row| row.contains(of)), "{text}");
    assert!(
        rows[0].ends_with(
            "\"what\":\"mesh\",\"detail\":\"Fragment input(s) `user(reg0_0)` mismatching \\\"mesh\\\" shader \
             output (AGXMetalG18G:3)\"}}"
        ),
        "{text}"
    );
    assert!(rows[1].ends_with("\"what\":\"render\",\"detail\":\"no function\"}}"), "{text}");
    assert!(rows[2].contains("\"what\":\"library\",\"detail\":\"program_source:1:1: error"), "{text}");
    assert!(rows[3].contains("\"what\":\"mesh\",\"detail\":\"error in function vkQueueSubmit"), "{text}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn pipelines_are_recorded_when_their_counts_change_and_once_more_at_the_end() {
    let dir = temp_dir("pipelines");
    {
        let mut session = LensSession::open_with_limit(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
        let h = session.handle();
        let built = Arc::new(AtomicU64::new(0));
        let reader = built.clone();
        h.attach_pipelines(move || PipelineCounts {
            built: reader.load(Ordering::Relaxed),
            wait_ns: 12_340_000,
            ..PipelineCounts::default()
        });
        session.start_flusher_with_interval(Duration::from_millis(5));
        std::thread::sleep(Duration::from_millis(60));
        built.store(7, Ordering::Relaxed);
        h.detach_pipelines();
        built.store(9, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(30));
    }
    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let rows: Vec<&str> = text.lines().filter(|row| row.contains("\"kind\":\"gpu.pipelines\"")).collect();
    assert_eq!(rows.len(), 2, "{text}");
    assert!(rows[0].contains("\"built\":0,") && rows[1].contains("\"built\":7,"), "{text}");
    assert!(rows[0].contains("\"wait_ms\":12.3,"), "{text}");
    fs::remove_dir_all(dir).unwrap();
}
