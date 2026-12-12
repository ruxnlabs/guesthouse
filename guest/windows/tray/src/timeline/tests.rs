use super::*;
use crate::facts::{Adapter, DeviceState, Helpers, Monitor, Tools};

fn fine() -> Facts {
    Facts {
        service: Some(ServiceState::Running),
        controller: Some(true),
        tools: Some(Tools::Installed { version: Some("0.19.1".into()), folder: None, updated: None }),
        adapters: Some(vec![Adapter {
            name: "RDPUDD Chained DD".into(),
            manufacturer: None,
            instance_id: None,
            driver_version: None,
            guesthouse: true,
            state: DeviceState::Working,
        }]),
        monitors: Some(vec![Monitor {
            device: "D1".into(),
            name: None,
            width: 1920,
            height: 1080,
            hertz: 60,
            refresh: None,
            hdr: None,
            primary: true,
        }]),
        helpers: Some(Helpers::default()),
        ..Facts::default()
    }
}

#[test]
fn a_line_goes_and_comes_back_whole() {
    let entry = Entry::new("2026-12-11 22:14:05", "Tools updated", "0.19.1 → 0.19.2\n\tx");
    assert_eq!(entry.line(), "2026-12-11 22:14:05\tTools updated\t0.19.1 → 0.19.2  x\n");
    assert_eq!(Entry::parse(&entry.line()), Some(entry.clone()));
    assert_eq!((entry.day(), entry.time()), ("2026-12-11", "22:14"));
    assert_eq!(Entry::parse("garbage"), None);
    assert_eq!(Entry::parse("2026-12-11 22:14:05\tStarted").unwrap().detail, "");
}

#[test]
fn the_file_rotates_past_a_megabyte() {
    assert!(!needs_rotation(0, 2_000_000));
    assert!(!needs_rotation(999_000, 1000));
    assert!(needs_rotation(999_500, 1000));
}

#[test]
fn memory_keeps_the_last_two_hundred() {
    let mut recent = Recent::default();
    for n in 0..250 {
        recent.push(Entry::new(&format!("2026-12-11 00:00:{n:03}"), "x", ""));
    }
    assert_eq!(recent.len(), MOST_KEPT);
    assert_eq!(recent.newest(1)[0].at, "2026-12-11 00:00:249");
    assert!(!recent.contains("2026-12-11 00:00:000", "x"));
}

#[test]
fn each_change_is_a_line() {
    assert!(changes(&fine(), &fine()).is_empty());
    let mut after = fine();
    after.service = Some(ServiceState::Stopped);
    after.tools = Some(Tools::Installed { version: Some("0.19.2".into()), folder: None, updated: None });
    after.adapters.as_mut().unwrap()[0].state = DeviceState::NeedsRestart;
    after.monitors.as_mut().unwrap()[0].width = 2202;
    after.helpers = Some(Helpers { clipboard: true, ..Helpers::default() });
    let found = changes(&fine(), &after);
    let whats: Vec<&str> = found.iter().map(|(what, _)| what.as_str()).collect();
    assert_eq!(
        whats,
        ["Host link lost", "Display driver", "Screen mode", "Tools updated", "Clipboard helper"]
    );
    assert_eq!(found[0].1, "agent service stopped");
    assert_eq!(found[1].1, "Working → Needs a restart");
    assert_eq!(found[2].1, "1920 × 1080 at 60 Hz → 2202 × 1080 at 60 Hz");
    assert_eq!(found[3].1, "0.19.1 → 0.19.2");
    assert_eq!(found[4].1, "Started");
    assert_eq!(changes(&after, &fine())[0].0, "Host link back");
}

#[test]
fn what_one_look_didnt_know_isnt_a_change() {
    let unknown = Facts::default();
    assert!(changes(&unknown, &fine()).is_empty());
    assert!(changes(&fine(), &unknown).is_empty());
}

#[test]
fn the_start_line_says_how_things_stand() {
    assert_eq!(start_detail(&fine()), "host link up, display driver working, Tools 0.19.1");
}

#[test]
fn a_gpu_reset_is_read_from_its_xml() {
    let xml = "<Event xmlns='http://schemas.microsoft.com/win/2004/08/events/event'><System><Provider Name='Display'/><EventID Qualifiers='0'>4101</EventID><TimeCreated SystemTime='2026-12-11T20:02:03.1234567Z'/></System><EventData><Data>nvlddmkm</Data></EventData></Event>";
    let event = parse_event(xml).unwrap();
    assert_eq!(event, LogEvent { provider: "Display".into(), id: 4101, utc: (2026, 12, 11, 20, 2, 3) });
    assert_eq!(event_entry(&event).0, "GPU reset");
    let nv = "<Event><System><Provider Name=\"nvlddmkm\" Guid=\"{x}\"/><EventID>13</EventID><TimeCreated SystemTime=\"2026-01-02T03:04:05.0Z\"/></System></Event>";
    assert_eq!(
        event_entry(&parse_event(nv).unwrap()).1,
        "NVIDIA's driver reported an error (nvlddmkm event 13)"
    );
    assert_eq!(parse_event("<Event/>"), None);
}

#[test]
fn stamps_sort_as_text() {
    assert_eq!(stamp(2026, 1, 2, 3, 4, 5), "2026-01-02 03:04:05");
}

#[test]
fn a_day_reads_as_words() {
    assert_eq!(day_heading("2026-12-11"), "Friday 11 December");
    assert_eq!(day_heading("2024-02-29"), "Thursday 29 February");
    assert_eq!(day_heading("2026-01-01"), "Thursday 1 January");
    assert_eq!(day_heading("someday"), "someday");
}

#[test]
fn the_log_query_asks_for_resets_and_nvidia() {
    assert!(GPU_QUERY.contains("Provider[@Name='Display'] and EventID=4101"));
    assert!(GPU_QUERY.contains("nvlddmkm"));
}
