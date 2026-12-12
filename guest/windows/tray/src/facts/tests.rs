use super::*;

fn adapter(name: &str, guesthouse: bool, state: DeviceState) -> Adapter {
    Adapter { name: name.into(), driver_version: None, guesthouse, state }
}

fn connected() -> Facts {
    Facts {
        service: Some(ServiceState::Running),
        controller: Some(true),
        session_helper: Some(true),
        ..Facts::default()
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
    assert_eq!(connection_label(&Facts::default()).tone, Tone::Unknown);
}

#[test]
fn tools_show_their_version() {
    let installed = Tools::Installed { version: Some("0.19.2".into()), folder: None };
    assert_eq!(tools_label(Some(&installed)), Label { text: "0.19.2".into(), tone: Tone::Good });
    let unversioned = Tools::Installed { version: None, folder: None };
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
fn the_summary_follows_the_service_and_the_controller() {
    assert_eq!(connection_label(&connected()).tone, Tone::Good);

    let no_vm = Facts { controller: Some(false), ..connected() };
    assert_eq!(connection_label(&no_vm).text, "Not in a Guesthouse VM");

    let missing = Facts { service: Some(ServiceState::Missing), ..connected() };
    assert_eq!(connection_label(&missing).text, "Guesthouse Tools aren't installed");

    let stopped = Facts { service: Some(ServiceState::Stopped), ..connected() };
    assert_eq!(connection_label(&stopped).tone, Tone::Bad);

    let starting = Facts { service: Some(ServiceState::Starting), ..connected() };
    assert_eq!(connection_label(&starting).tone, Tone::Warning);

    let no_helper = Facts { session_helper: Some(false), ..connected() };
    assert_eq!(connection_label(&no_helper).tone, Tone::Warning);

    // A helper not known about still counts as connected: the service and controller decide.
    let helper_unknown = Facts { session_helper: None, ..connected() };
    assert_eq!(connection_label(&helper_unknown).tone, Tone::Good);
}

#[test]
fn a_mode_leaves_out_the_default_refresh() {
    let mut monitor = Monitor {
        device: r"\\.\DISPLAY1".into(),
        name: None,
        width: 2560,
        height: 1440,
        hertz: 60,
        primary: true,
    };
    assert_eq!(mode_text(&monitor), "2560 × 1440 at 60 Hz");
    monitor.hertz = 1;
    assert_eq!(mode_text(&monitor), "2560 × 1440");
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
