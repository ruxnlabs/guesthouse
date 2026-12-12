use super::*;

#[test]
fn the_serial_controller_is_known_by_either_id() {
    assert!(is_serial_controller(r"PCI\VEN_1AF4&DEV_1003&SUBSYS_00031AF4&REV_00\3&1"));
    assert!(is_serial_controller(r"pci\ven_1af4&dev_1043&subsys_11001af4&rev_01\3&2"));
    assert!(!is_serial_controller(r"PCI\VEN_1AF4&DEV_1000&SUBSYS_00011AF4"));
    assert!(!is_serial_controller(r"PCI\VEN_8086&DEV_1003&"));
}

#[test]
fn the_session_helper_is_known_by_its_copy_name() {
    assert!(is_session_helper("guesthouse-session-3f2a9c.exe"));
    assert!(is_session_helper("Guesthouse-Session-ABC.EXE"));
    assert!(!is_session_helper("guesthouse-guest.exe"));
    assert!(!is_session_helper("guesthouse-session-3f2a9c.dll"));
}

#[test]
fn a_helpers_command_line_names_its_script() {
    let quoted = r#""C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -Sta -File "C:\Program Files\Guesthouse\clipboard.ps1" -Port 8766"#;
    assert_eq!(helper_script(quoted), Some(HelperScript::Clipboard));
    let last = r"powershell.exe -File C:\PROGRA~1\Guesthouse\window-size.ps1";
    assert_eq!(helper_script(last), Some(HelperScript::WindowSize));
    let older = r"powershell -File C:\gpupv\files.ps1 -X";
    assert_eq!(helper_script(older), Some(HelperScript::Files));
    let upper = r#"POWERSHELL.EXE -FILE "C:\PROGRAM FILES\GUESTHOUSE\FILES.PS1""#;
    assert_eq!(helper_script(upper), Some(HelperScript::Files));
}

#[test]
fn a_script_of_a_similar_name_is_not_a_helper() {
    assert_eq!(helper_script(r"powershell -File C:\Program Files\Guesthouse\clipboard-start.ps1"), None);
    assert_eq!(helper_script(r"powershell -File C:\Program Files\Guesthouse\clipboard.ps1x"), None);
    assert_eq!(helper_script(r"powershell -File C:\Elsewhere\clipboard.ps1"), None);
    assert_eq!(helper_script(r"powershell -File C:\Program Files\Guesthouse\window-size-ask.ps1"), None);
    assert_eq!(helper_script(""), None);
}

#[test]
fn powershell_is_known_by_its_file_name() {
    assert!(is_powershell("powershell.exe"));
    assert!(is_powershell("PowerShell.EXE"));
    assert!(!is_powershell("pwsh.exe"));
}

#[test]
fn the_shared_folder_is_a_drive_on_the_hosts_address() {
    assert!(is_shared_folder(r"\\10.0.2.4\DavWWWRoot\abc123"));
    assert!(is_shared_folder(r"\\10.0.2.4@8080\DavWWWRoot\abc123"));
    assert!(!is_shared_folder(r"\\10.0.2.44\DavWWWRoot\abc123"));
    assert!(!is_shared_folder(r"\\server\share"));
    assert!(!is_shared_folder(r"\\10.0.2.4"));
}

#[test]
fn the_display_driver_is_known_by_its_hardware_id() {
    let ours = vec![r"ROOT\GUESTHOUSEDISPLAY".to_owned()];
    assert!(is_guesthouse_display(&ours));
    assert!(is_guesthouse_display(&["GuesthouseDisplay".to_owned()]));
    let other = vec![r"PCI\VEN_1234&DEV_1111".to_owned(), r"Root\OtherDisplay".to_owned()];
    assert!(!is_guesthouse_display(&other));
    assert!(!is_guesthouse_display(&[]));
}

#[test]
fn wide_text_ends_at_its_nul() {
    let wide: Vec<u16> = "Z:\0junk".encode_utf16().collect();
    assert_eq!(wide_text(&wide), "Z:");
    let unended: Vec<u16> = "abc".encode_utf16().collect();
    assert_eq!(wide_text(&unended), "abc");
}

#[test]
fn a_multi_string_reads_as_its_list() {
    let wide: Vec<u16> = "Root\\GuesthouseDisplay\0GuesthouseDisplay\0\0".encode_utf16().collect();
    assert_eq!(multi_text(&wide), vec![r"Root\GuesthouseDisplay".to_owned(), "GuesthouseDisplay".to_owned()]);
    assert!(multi_text(&[0, 0]).is_empty());
    assert!(multi_text(&[]).is_empty());
}

#[test]
fn a_device_nodes_status_reads_as_its_state() {
    assert_eq!(device_state(DN_STARTED, 0), DeviceState::Working);
    assert_eq!(device_state(DN_HAS_PROBLEM, CM_PROB_DISABLED), DeviceState::Disabled);
    assert_eq!(device_state(DN_HAS_PROBLEM, 43), DeviceState::Problem(43));
    assert_eq!(device_state(DN_STARTED | DN_HAS_PROBLEM, 10), DeviceState::Problem(10));
    assert_eq!(device_state(0, 0), DeviceState::NotStarted);
}

#[test]
fn a_services_status_reads_as_its_state() {
    assert_eq!(service_state(1), Some(ServiceState::Stopped));
    assert_eq!(service_state(2), Some(ServiceState::Starting));
    assert_eq!(service_state(3), Some(ServiceState::Stopping));
    assert_eq!(service_state(4), Some(ServiceState::Running));
    assert_eq!(service_state(7), Some(ServiceState::Paused));
    assert_eq!(service_state(0), None);
    assert_eq!(service_state(99), None);
}

#[test]
fn windows_11_is_told_by_its_build() {
    assert_eq!(
        system_name(Some("Windows 10 Pro"), Some("24H2"), Some("26100")).as_deref(),
        Some("Windows 11 Pro 24H2 (build 26100)")
    );
    assert_eq!(
        system_name(Some("Windows 10 Enterprise"), Some("22H2"), Some("19045")).as_deref(),
        Some("Windows 10 Enterprise 22H2 (build 19045)")
    );
    assert_eq!(system_name(Some("Windows 10 Pro"), None, None).as_deref(), Some("Windows 10 Pro"));
    assert_eq!(system_name(None, Some("24H2"), Some("26100")), None);
}
