use super::*;

#[test]
fn names_are_taken_out_where_they_stand_as_words() {
    let names = names(Some("DESKTOP-K3Y9"), &["alice".to_owned(), "Administrator".to_owned()]);
    let text = r"C:\Users\Alice\AppData on DESKTOP-K3Y9; alicesmith and malice stay; ALICE: done";
    assert_eq!(
        scrub_names(text, &names),
        r"C:\Users\<guest-user>\AppData on <guest-pc>; alicesmith and malice stay; <guest-user>: done"
    );
}

#[test]
fn windows_own_accounts_and_short_names_stay() {
    let names = names(None, &["Guest".to_owned(), "DefaultAccount".to_owned(), "jo".to_owned()]);
    // Short names are kept out of the list's effect, as the host does.
    assert_eq!(scrub_names("Guest jo DefaultAccount", &names), "Guest jo DefaultAccount");
}

#[test]
fn a_mark_holding_a_name_isnt_taken_apart() {
    // The user's name is "guest-user" spelled as a word next to the mark's own.
    let names = names(Some("pc"), &["user".to_owned(), "Guesthouse".to_owned()]);
    let once = scrub_names("user and Guesthouse", &names);
    assert_eq!(once, "<guest-user> and <guest-user>");
}

#[test]
fn the_longer_name_wins() {
    let names = names(Some("bob"), &["bobby".to_owned()]);
    assert_eq!(scrub_names("bobby bob", &names), "<guest-user> <guest-pc>");
}

#[test]
fn a_name_is_listed_once_whatever_its_case() {
    let names = names(Some("HOST1"), &["Alice".to_owned(), "alice".to_owned(), " ".to_owned()]);
    assert_eq!(names, [(GUEST_PC_MARK, "HOST1".to_owned()), (GUEST_USER_MARK, "Alice".to_owned())]);
}

#[test]
fn a_tail_keeps_the_last_lines() {
    assert_eq!(tail("a\nb\nc\n", 2), "b\nc\n");
    assert_eq!(tail("a\r\nb", 5), "a\nb\n");
    assert_eq!(tail("", 5), "");
}

#[test]
fn only_remotemans_lines_about_pictures_are_kept() {
    let log = "\
2026-12-11 INFO remoteman_host::encode: frame 3 ms
2026-12-11 INFO remoteman_host::pairing: phone \"Bob's\" at 192.168.1.4
2026-12-11 INFO remoteman_host::capture: dxgi
2026-12-11 INFO remoteman_host::encoder: not a part
";
    assert_eq!(
        remote_lines(log),
        "2026-12-11 INFO remoteman_host::encode: frame 3 ms\n2026-12-11 INFO remoteman_host::capture: dxgi\n"
    );
}

#[test]
fn the_report_has_its_parts_and_no_names() {
    let names = names(Some("WIN-PC"), &["carol".to_owned()]);
    let logs = [
        ("agent-service.log", LogText::Read("started for carol on WIN-PC\n".into())),
        ("setup.log", LogText::Missing),
        ("console.log", LogText::Unreadable),
        ("nv-files.log", LogText::Read(String::new())),
    ];
    let report = text("Windows: Windows 11\n", &logs, &names);
    assert_eq!(
        report,
        "\
Guesthouse guest report

=== diagnostics
Windows: Windows 11

=== log agent-service.log
started for <guest-user> on <guest-pc>

=== log setup.log
(not there)

=== log console.log
(not readable by this user)

=== log nv-files.log
(empty)
=== end
"
    );
}

#[test]
fn the_logs_are_report_ps1s() {
    let names: Vec<&str> = LOGS.iter().map(|(name, _)| *name).collect();
    assert_eq!(names, ["setup-out.log", "setup.log", "nv-files.log", "agent-service.log", "console.log"]);
}

#[test]
fn a_reports_name_sorts_by_time() {
    assert_eq!(file_name(2026, 12, 1, 9, 5, 7), "guesthouse-guest-report-20261201-090507.txt");
}

#[test]
fn logs_in_utf16_or_utf8_read_as_text() {
    let mut utf16 = vec![0xff, 0xfe];
    utf16.extend("Hé\n".encode_utf16().flat_map(u16::to_le_bytes));
    assert_eq!(decode(&utf16), "Hé\n");
    assert_eq!(decode(b"\xef\xbb\xbfok"), "ok");
    assert_eq!(decode(b"a\xffb"), "a\u{fffd}b");
}

#[test]
fn any_users_own_folder_loses_its_name() {
    let text = r"C:\Users\someone\AppData; c:\users\Public\x; C:\Users\<guest-user>\y; D:\USERS\Bob Smith";
    assert_eq!(
        scrub_user_folders(text),
        r"C:\Users\<guest-user>\AppData; c:\users\Public\x; C:\Users\<guest-user>\y; D:\USERS\<guest-user>"
    );
    assert_eq!(
        redact(r"C:\Users\ann\x on PC1", &names(Some("PC1"), &[])),
        r"C:\Users\<guest-user>\x on <guest-pc>"
    );
}

#[test]
fn remotemans_log_is_reported_under_report_ps1s_name() {
    assert!(REMOTE_LOG.ends_with(r"\remoteman\host\host.log"));
    assert_eq!(REMOTE_NAME, "remote-view.log");
}
