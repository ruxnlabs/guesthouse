use super::*;
use crate::facts::{Adapter, DeviceState, Helpers, LogFile, Monitor, ServiceState, Share};

fn full() -> Facts {
    Facts {
        system: Some("Windows 11 Pro 24H2 (build 26100)".into()),
        service: Some(ServiceState::Running),
        controller: Some(true),
        session_helper: Some(true),
        tools: Some(Tools::Installed {
            version: Some("0.19.2".into()),
            folder: Some(r"C:\Program Files\Guesthouse".into()),
        }),
        adapters: Some(vec![Adapter {
            name: "Guesthouse Display".into(),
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
            primary: true,
        }]),
        shares: Some(vec![Share { drive: "Z:".into(), remote: r"\\10.0.2.4\DavWWWRoot\key".into() }]),
        helpers: Some(Helpers { clipboard: true, files: false, window_size: true }),
        logs: vec![LogFile {
            name: "agent-service.log",
            path: r"C:\ProgramData\Guesthouse\agent-service.log".into(),
            readable: true,
        }],
    }
}

#[test]
fn the_report_has_every_fact_in_the_windows_order() {
    let expected = format!(
        "\
Guesthouse guest app: {VERSION}
Windows: Windows 11 Pro 24H2 (build 26100)
Summary: Connected to the host

[Connection]
Agent service (GuesthouseAgent): Running
Serial controller: Present
Session helper: Running

[Guesthouse Tools]
Version: 0.19.2
Folder: C:\\Program Files\\Guesthouse

[Graphics]
Guesthouse display driver: Working
Adapter: Guesthouse Display, driver 0.0.1.0, Working
Monitor: \\\\.\\DISPLAY1 (Generic Monitor), 1920 × 1080 at 60 Hz, primary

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
    assert!(report.contains("Summary: Unknown\n"));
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
    assert!(report.contains("Adapter: Evil<202e>Display<0a>Adapter, driver"));
}

#[test]
fn a_log_this_user_cant_read_says_so() {
    let mut facts = full();
    facts.logs[0].readable = false;
    assert!(text(&facts).contains("(not readable)\n"));
}
