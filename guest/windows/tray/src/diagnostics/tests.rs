use super::*;
use crate::facts::{Adapter, DeviceState, Encoders, Helpers, LogFile, Monitor, ServiceState, Share, Stamp};

fn full() -> Facts {
    Facts {
        system: Some("Windows 11 Pro 24H2 (build 26100)".into()),
        service: Some(ServiceState::Running),
        controller: Some(true),
        session_helper: Some(true),
        tools: Some(Tools::Installed {
            version: Some("0.19.2".into()),
            folder: Some(r"C:\Program Files\Guesthouse".into()),
            updated: Some(Stamp { year: 2026, month: 12, day: 9, hour: 8, minute: 3 }),
        }),
        adapters: Some(vec![Adapter {
            name: "RDPUDD Chained DD".into(),
            manufacturer: Some("Guesthouse".into()),
            instance_id: Some(r"ROOT\DISPLAY\0000".into()),
            driver_version: Some("0.0.1.0".into()),
            guesthouse: true,
            state: DeviceState::Working,
        }]),
        monitors: Some(vec![Monitor {
            device: r"\\.\DISPLAY1".into(),
            name: Some("Generic Monitor".into()),
            width: 1920,
            height: 1080,
            hertz: 60,
            refresh: None,
            hdr: None,
            primary: true,
        }]),
        shares: Some(vec![Share { drive: "Z:".into(), remote: r"\\10.0.2.4\DavWWWRoot\key".into() }]),
        helpers: Some(Helpers {
            clipboard: true,
            files: false,
            window_size: true,
            app_windows: true,
            idle_input: true,
        }),
        logs: vec![LogFile {
            name: "agent-service.log",
            path: r"C:\ProgramData\Guesthouse\agent-service.log".into(),
            readable: true,
        }],
        restart_pending: Some(false),
        encoders: Some(Encoders { nvenc: true, h264: Some(1), hevc: Some(1) }),
        nvidia_driver: None,
    }
}

#[test]
fn the_report_has_every_fact_in_the_windows_order() {
    let expected = format!(
        "\
Guesthouse guest app: {VERSION}
Windows: Windows 11 Pro 24H2 (build 26100)
Summary: Host can reach this guest

[To look at]
Files: Off. It runs while this machine's window is open in Guesthouse on the host. If it is open, the host has it off: Network › Sharing › Drag Files.

[Connection]
Agent service (GuesthouseAgent): Running
Serial controller: Present
Session helper: Running

[Guesthouse Tools]
Version: 0.19.2
Updated: 9 December 2026 at 08:03, by the host
Restart pending: no
Folder: C:\\Program Files\\Guesthouse

[Graphics]
Guesthouse display driver: Working
Adapter: Guesthouse display: device \"RDPUDD Chained DD\", ROOT\\DISPLAY\\0000, by Guesthouse, driver 0.0.1.0, Working
Monitor: \\\\.\\DISPLAY1 (Generic Monitor), 1920 × 1080 at 60 Hz, primary
Video encoders: NVENC, H.264 and HEVC in hardware

[Sharing]
Shared folder: Mapped as Z:
Drive: Z: = \\\\10.0.2.4\\DavWWWRoot\\key
Clipboard helper: Running
Files helper: Not running
Window size helper: Running

[Logs]
agent-service.log: C:\\ProgramData\\Guesthouse\\agent-service.log (readable)
"
    );
    assert_eq!(text(&full()), expected);
}

#[test]
fn nothing_known_still_makes_a_report() {
    let report = text(&Facts::default());
    assert!(report.contains("Windows: unknown\n"));
    assert!(report.contains("Summary: Not known yet whether the host can reach this guest\n"));
    assert!(report.contains("Agent service (GuesthouseAgent): Unknown\n"));
    assert!(report.contains("Adapters: unknown\n"));
    assert!(report.contains("Monitors: unknown\n"));
    assert!(report.contains("Shared folder: Unknown\n"));
    assert!(report.contains("Clipboard helper: Unknown\n"));
    assert!(!report.contains("Folder:"));
}

#[test]
fn empty_lists_say_none() {
    let facts =
        Facts { adapters: Some(vec![]), monitors: Some(vec![]), shares: Some(vec![]), ..Facts::default() };
    let report = text(&facts);
    assert!(report.contains("Adapters: none\n"));
    assert!(report.contains("Monitors: none\n"));
    assert!(report.contains("Shared folder: Not mapped\n"));
    assert!(report.contains("Guesthouse display driver: Not installed\n"));
}

#[test]
fn hidden_characters_in_names_show_as_codes() {
    let mut facts = full();
    facts.adapters.as_mut().unwrap()[0].name = "Evil\u{202e}Display\nAdapter".into();
    let report = text(&facts);
    assert!(report.contains("device \"Evil<202e>Display<0a>Adapter\""));
}

#[test]
fn a_log_this_user_cant_read_says_so() {
    let mut facts = full();
    facts.logs[0].readable = false;
    assert!(text(&facts).contains("(not readable)\n"));
}

#[test]
fn an_nvidia_card_gets_its_own_driver_version() {
    let mut facts = full();
    facts.adapters.as_mut().unwrap().push(Adapter {
        name: "NVIDIA GeForce RTX 5090".into(),
        manufacturer: Some("NVIDIA".into()),
        instance_id: None,
        driver_version: Some("32.0.15.9144".into()),
        guesthouse: false,
        state: DeviceState::Working,
    });
    assert!(text(&facts).contains("NVIDIA driver: 591.44 (NVIDIA GeForce RTX 5090)\n"));
}

#[test]
fn the_summary_is_one_line() {
    let line = summary(&full());
    assert_eq!(
        line,
        "Guesthouse guest: Host can reach this guest · Windows 11 Pro 24H2 (build 26100) · Tools 0.19.2 · 1920 × 1080 at 60 Hz"
    );
    assert!(!line.contains('\n'));
}
