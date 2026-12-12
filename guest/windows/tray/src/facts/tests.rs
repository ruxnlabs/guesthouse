use super::*;

fn adapter(name: &str, guesthouse: bool, state: DeviceState) -> Adapter {
    Adapter {
        name: name.into(),
        manufacturer: None,
        instance_id: None,
        driver_version: None,
        guesthouse,
        state,
    }
}

#[test]
fn each_service_state_has_its_words_and_tone() {
    let cases = [
        (Some(ServiceState::Running), "Running", Tone::Good),
        (Some(ServiceState::Starting), "Starting", Tone::Warning),
        (Some(ServiceState::Stopping), "Stopping", Tone::Warning),
        (Some(ServiceState::Stopped), "Stopped", Tone::Bad),
        (Some(ServiceState::Paused), "Paused", Tone::Warning),
        (Some(ServiceState::Missing), "Not installed", Tone::Bad),
        (None, "Unknown", Tone::Unknown),
    ];
    for (state, text, tone) in cases {
        assert_eq!(service_label(state), Label { text: text.into(), tone }, "{state:?}");
    }
}

#[test]
fn a_fact_windows_did_not_answer_is_unknown() {
    assert_eq!(controller_label(None).tone, Tone::Unknown);
    assert_eq!(running_label(None).text, "Unknown");
    assert_eq!(tools_label(None).text, "Unknown");
    assert_eq!(display_driver_label(None).text, "Unknown");
    assert_eq!(share_label(None).text, "Unknown");
}

#[test]
fn tools_show_their_version() {
    let installed = Tools::Installed { version: Some("0.19.2".into()), folder: None, updated: None };
    assert_eq!(tools_label(Some(&installed)), Label { text: "0.19.2".into(), tone: Tone::Good });
    let unversioned = Tools::Installed { version: None, folder: None, updated: None };
    assert_eq!(tools_label(Some(&unversioned)).text, "Installed");
    assert_eq!(tools_label(Some(&Tools::Missing)).tone, Tone::Warning);
}

#[test]
fn the_display_driver_is_found_among_the_adapters() {
    let basic = adapter("Microsoft Basic Display Adapter", false, DeviceState::Working);
    assert_eq!(display_driver_label(Some(std::slice::from_ref(&basic))).text, "Not installed");
    let ours = adapter("Guesthouse Display", true, DeviceState::Working);
    assert_eq!(display_driver_label(Some(&[basic.clone(), ours])).tone, Tone::Good);
    let broken = adapter("Guesthouse Display", true, DeviceState::Problem(43));
    assert_eq!(display_driver_label(Some(&[basic, broken])).text, "Problem (code 43)");
}

#[test]
fn device_states_read_as_device_manager_says_them() {
    assert_eq!(device_label(DeviceState::Disabled).tone, Tone::Bad);
    assert_eq!(device_label(DeviceState::NotStarted).tone, Tone::Warning);
    assert_eq!(device_label(DeviceState::Unknown).tone, Tone::Unknown);
}

#[test]
fn shares_name_their_drives() {
    let z = Share { drive: "Z:".into(), remote: r"\\10.0.2.4\DavWWWRoot\key".into() };
    let y = Share { drive: "Y:".into(), remote: r"\\10.0.2.4\DavWWWRoot\other".into() };
    assert_eq!(share_label(Some(&[])).tone, Tone::Warning);
    assert_eq!(share_label(Some(std::slice::from_ref(&z))).text, "Mapped as Z:");
    assert_eq!(share_label(Some(&[z, y])).text, "Mapped as Z:, Y:");
}

#[test]
fn a_mode_leaves_out_the_default_refresh() {
    let mut monitor = Monitor {
        device: r"\\.\DISPLAY1".into(),
        name: None,
        width: 2560,
        height: 1440,
        hertz: 60,
        refresh: None,
        hdr: None,
        primary: true,
    };
    assert_eq!(mode_text(&monitor), "2560 × 1440 at 60 Hz");
    monitor.hertz = 1;
    assert_eq!(mode_text(&monitor), "2560 × 1440");
}

#[test]
fn a_mode_says_its_exact_refresh_and_hdr() {
    let mut monitor = Monitor {
        device: r"\\.\DISPLAY1".into(),
        name: None,
        width: 1920,
        height: 1080,
        hertz: 59,
        refresh: Some((60000, 1001)),
        hdr: Some(Hdr::On),
        primary: true,
    };
    assert_eq!(mode_text(&monitor), "1920 × 1080 at 59.94 Hz, HDR on");
    monitor.refresh = Some((144000, 1000));
    monitor.hdr = Some(Hdr::Off);
    assert_eq!(mode_text(&monitor), "1920 × 1080 at 144 Hz, HDR off");
    monitor.refresh = Some((119880, 1000));
    monitor.hdr = Some(Hdr::Unsupported);
    assert_eq!(mode_text(&monitor), "1920 × 1080 at 119.88 Hz");
    monitor.refresh = Some((75500, 1000));
    assert_eq!(mode_text(&monitor), "1920 × 1080 at 75.5 Hz");
}

#[test]
fn encoders_say_what_there_is() {
    assert_eq!(encoders_text(None), "Unknown");
    let all = Encoders { nvenc: true, h264: Some(1), hevc: Some(1) };
    assert_eq!(encoders_text(Some(&all)), "NVENC, H.264 and HEVC in hardware");
    let h264 = Encoders { nvenc: false, h264: Some(2), hevc: Some(0) };
    assert_eq!(encoders_text(Some(&h264)), "H.264 in hardware");
    let none = Encoders { nvenc: false, h264: Some(0), hevc: Some(0) };
    assert_eq!(encoders_text(Some(&none)), "None");
    let unasked = Encoders { nvenc: false, h264: None, hevc: None };
    assert_eq!(encoders_text(Some(&unasked)), "No NVENC; Media Foundation didn't say");
}

#[test]
fn a_driver_waiting_for_a_restart_says_so() {
    assert_eq!(
        device_label(DeviceState::NeedsRestart),
        Label { text: "Needs a restart".into(), tone: Tone::Warning }
    );
}

#[test]
fn the_share_button_opens_the_first_drive() {
    let mut facts = Facts::default();
    assert_eq!(facts.share_drive(), None);
    facts.shares = Some(vec![Share { drive: "Z:".into(), remote: String::new() }]);
    assert_eq!(facts.share_drive(), Some("Z:"));
}

#[test]
fn the_logs_are_in_the_services_folder() {
    let logs = log_files(r"C:\ProgramData\Guesthouse\", |path| !path.ends_with("handover.log"));
    let paths: Vec<&str> = logs.iter().map(|log| log.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            r"C:\ProgramData\Guesthouse\agent-service.log",
            r"C:\ProgramData\Guesthouse\handover.log",
            r"C:\ProgramData\Guesthouse\cap\console.log",
        ]
    );
    let readable: Vec<bool> = logs.iter().map(|log| log.readable).collect();
    assert_eq!(readable, [true, false, true]);
    assert_eq!(logs[2].name, "console.log");
}

fn chained(index: u32, maker: &str, guesthouse: bool) -> Adapter {
    Adapter {
        name: "RDPUDD Chained DD".into(),
        manufacturer: Some(maker.into()),
        instance_id: Some(format!(r"ROOT\DISPLAY\{index:04}")),
        driver_version: Some("1.0".into()),
        guesthouse,
        state: DeviceState::Working,
    }
}

#[test]
fn adapters_of_one_name_are_told_apart_by_their_maker() {
    let adapters = [
        chained(0, "Guesthouse", true),
        chained(1, "remoteman", false),
        adapter("Microsoft Basic Display Adapter", false, DeviceState::Working),
    ];
    assert_eq!(
        adapter_titles(&adapters),
        ["Guesthouse display", "Display by remoteman", "Microsoft Basic Display Adapter"]
    );
    // The device's real name and ID stay in the row's line under its title.
    assert_eq!(adapter_details(&adapters[1]), r"RDPUDD Chained DD · ROOT\DISPLAY\0001 · driver 1.0");
    assert_eq!(adapter_details(&adapters[2]), "Microsoft Basic Display Adapter");
}

#[test]
fn guesthouses_display_is_named_so_even_alone() {
    assert_eq!(adapter_titles(&[chained(0, "Guesthouse", true)]), ["Guesthouse display"]);
    // Another's alone keeps its device name.
    assert_eq!(adapter_titles(&[chained(1, "remoteman", false)]), ["RDPUDD Chained DD"]);
}

#[test]
fn adapters_still_alike_get_their_instance_ids() {
    let adapters = [chained(1, "remoteman", false), chained(2, "remoteman", false)];
    assert_eq!(
        adapter_titles(&adapters),
        [r"Display by remoteman (ROOT\DISPLAY\0001)", r"Display by remoteman (ROOT\DISPLAY\0002)"]
    );
    // Without a maker, the name and then the ID.
    let mut nameless = adapters.clone();
    for adapter in &mut nameless {
        adapter.manufacturer = None;
    }
    assert_eq!(
        adapter_titles(&nameless),
        [r"RDPUDD Chained DD (ROOT\DISPLAY\0001)", r"RDPUDD Chained DD (ROOT\DISPLAY\0002)"]
    );
}

#[test]
fn the_tools_say_when_the_host_last_updated_them() {
    let stamp = Stamp { year: 2026, month: 12, day: 11, hour: 14, minute: 5 };
    assert_eq!(stamp_text(&stamp), "11 December 2026 at 14:05");
    let tools = Tools::Installed { version: None, folder: None, updated: Some(stamp) };
    assert_eq!(tools_updated_text(Some(&tools)).unwrap(), "Last updated 11 December 2026 at 14:05");
    let unknown = Tools::Installed { version: None, folder: None, updated: None };
    assert_eq!(tools_updated_text(Some(&unknown)), None);
    assert_eq!(tools_updated_text(Some(&Tools::Missing)), None);
    // A month Windows never gives still makes a line.
    assert!(stamp_text(&Stamp { month: 0, ..stamp }).contains('?'));
}

#[test]
fn the_gpu_is_nvidias_or_the_first_real_card() {
    let mut nvidia = adapter("NVIDIA GeForce RTX 5090", false, DeviceState::Working);
    nvidia.driver_version = Some("32.0.15.9144".into());
    let ours = adapter("RDPUDD Chained DD", true, DeviceState::Working);
    let remoteman = adapter("RDPUDD Chained DD", false, DeviceState::Working);
    let basic = adapter("Microsoft Basic Display Adapter", false, DeviceState::Working);
    let amd = adapter("AMD Radeon", false, DeviceState::Working);
    let list = [ours.clone(), remoteman.clone(), basic.clone(), nvidia.clone()];
    assert_eq!(gpu_adapter(&list), Some(&nvidia));
    assert_eq!(gpu_driver_text(&nvidia, None).unwrap(), "NVIDIA driver 591.44");
    // Under GPU-PV: Microsoft's numbering is shown as it is, unless NVIDIA's own is known.
    nvidia.driver_version = Some("10.0.26100.1150".into());
    assert_eq!(gpu_driver_text(&nvidia, None).unwrap(), "Driver 10.0.26100.1150");
    assert_eq!(gpu_driver_text(&nvidia, Some("566.94")).unwrap(), "NVIDIA driver 566.94");
    assert_eq!(gpu_driver_text(&amd, None), None);
    assert_eq!(gpu_adapter(&[ours.clone(), remoteman.clone(), basic.clone(), amd.clone()]), Some(&amd));
    assert_eq!(gpu_adapter(&[ours, remoteman, basic]), None);
}

#[test]
fn the_encoders_tile_says_the_codecs() {
    let all = Encoders { nvenc: true, h264: Some(1), hevc: Some(2) };
    assert_eq!(encoders_tile(Some(&all)), ("NVENC".into(), "H.264 · HEVC".into()));
    let none = Encoders { nvenc: false, h264: Some(0), hevc: None };
    assert_eq!(encoders_tile(Some(&none)), ("None in hardware".into(), String::new()));
    assert_eq!(encoders_tile(None).0, "Unknown");
}

#[test]
fn the_screen_tile_shows_the_main_screen() {
    let screen = |device: &str, primary: bool| Monitor {
        device: device.into(),
        name: None,
        width: 1920,
        height: 1080,
        hertz: 60,
        refresh: None,
        hdr: None,
        primary,
    };
    let list = [screen("one", false), screen("two", true)];
    assert_eq!(main_monitor(&list).unwrap().device, "two");
    assert_eq!(main_monitor(&list[..1]).unwrap().device, "one");
    assert!(main_monitor(&[]).is_none());
    assert_eq!(TOOLS_KEPT, "Kept up to date by the host");
}

#[test]
fn ago_picks_its_unit() {
    assert_eq!(ago_text(4), "4 s ago");
    assert_eq!(ago_text(200), "3 min ago");
    assert_eq!(ago_text(7200), "2 h ago");
    assert_eq!(ago_text(5 * 86_400), "5 days ago");
}
