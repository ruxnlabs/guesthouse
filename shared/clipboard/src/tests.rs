// SPDX-License-Identifier: GPL-2.0-or-later
use super::*;
use std::io::Cursor;

impl Texts {
    fn arrived_on(&mut self, line: &str) -> Option<String> {
        self.arrived(line, true)
    }
}

#[test]
fn a_text_goes_once_and_only_to_a_guest_that_listens() {
    let mut texts = Texts::default();
    assert_eq!(texts.offered("one"), None, "nobody said hello yet");
    assert_eq!(texts.arrived_on(r#"{"hello":1}"#).as_deref(), Some("{\"text\":\"one\"}\n"));
    assert_eq!(texts.offered("one"), None, "both ends have it");
    assert_eq!(texts.offered("two\n\"quoted\"").as_deref(), Some("{\"text\":\"two\\n\\\"quoted\\\"\"}\n"));
    assert_eq!(texts.offered(""), None);
    assert_eq!(texts.offered(&"x".repeat(MOST_CLIPBOARD_TEXT + 1)), None);
    texts.hung_up();
    assert_eq!(texts.offered("three"), None);
    assert_eq!(texts.arrived_on(r#"{"hello":1}"#).as_deref(), Some("{\"text\":\"three\"}\n"));
    assert_eq!(texts.arrived_on(r#"{"hello":1}"#), None, "repeat hello on same connection is idempotent");
}

#[test]
fn what_the_guest_copied_is_taken_once_and_its_echo_of_ours_is_not() {
    let mut texts = Texts::default();
    assert_eq!(texts.arrived_on(r#"{"hello":1}"#), None, "nothing to give it yet");
    assert_eq!(texts.offered("ours").as_deref(), Some("{\"text\":\"ours\"}\n"));
    assert_eq!(texts.arrived_on(r#"{"text":"ours"}"#), None);
    assert_eq!(texts.waiting_for_host(), None, "the guest's helper saw what it had just set");
    assert_eq!(texts.arrived_on(r#"{"text":"theirs"}"#), None);
    assert_eq!(texts.take_for_host().as_deref(), Some("theirs"));
    assert_eq!(texts.offered("theirs"), None, "the host's clipboard now holds what the guest gave");
    for line in ["", "not json", r#"{"text":5}"#, r#"{"text":""}"#, r#"{"text":"a\u0000b"}"#, r#"["text"]"#] {
        assert_eq!(texts.arrived_on(line), None, "{line}");
        assert_eq!(texts.waiting_for_host(), None, "{line}");
    }
    assert_eq!(texts.arrived_on(r#"{"text":"theirs again"}"#), None);
    assert_eq!(texts.offered("ours again").as_deref(), Some("{\"text\":\"ours again\"}\n"));
    assert_eq!(texts.waiting_for_host(), None, "what the host copied since is newer");
}

#[test]
fn while_off_nothing_is_kept_but_a_hello_is_noted() {
    let mut texts = Texts::default();
    assert_eq!(texts.arrived(r#"{"hello":1}"#, false), None);
    assert_eq!(texts.arrived(r#"{"text":"quiet"}"#, false), None);
    assert_eq!(texts.waiting_for_host(), None);
    assert_eq!(texts.offered("ours").as_deref(), Some("{\"text\":\"ours\"}\n"), "it listens already");
    assert_eq!(texts.last_text(), Some("ours"));
}

#[test]
fn a_text_is_one_json_line_and_the_size_limits_are_the_documented_ones() {
    assert_eq!(text_line("a\"b"), "{\"text\":\"a\\\"b\"}\n");
    assert!(passes("x") && passes(&"x".repeat(MOST_CLIPBOARD_TEXT)));
    assert!(!passes("") && !passes(&"x".repeat(MOST_CLIPBOARD_TEXT + 1)));
}

#[test]
fn an_overlong_line_is_an_error_and_a_short_one_is_read_without_its_end() {
    let mut short = Cursor::new(b"{\"hello\":1}\nnext\n".to_vec());
    assert_eq!(read_line(&mut short).unwrap().as_deref(), Some("{\"hello\":1}"));
    assert_eq!(read_line(&mut short).unwrap().as_deref(), Some("next"));
    assert_eq!(read_line(&mut short).unwrap(), None);
    let mut long = Cursor::new(vec![b'a'; MOST_LINE + 1]);
    assert!(read_line(&mut long).is_err());
    let mut not_utf8 = Cursor::new(vec![0xff, b'\n']);
    assert!(read_line(&mut not_utf8).is_err());
}

#[test]
fn line_ends_follow_the_linux_host() {
    assert_eq!(to_linux_line_ends("a\r\nb\r\n"), "a\nb\n");
    assert_eq!(to_linux_line_ends("a\nb\rc"), "a\nb\rc", "only CR LF pairs change");
    assert_eq!(to_windows_line_ends("a\nb\n"), "a\r\nb\r\n");
    assert_eq!(
        to_windows_line_ends("a\r\nb"),
        "a\r\r\nb",
        "a CR LF already there gains a CR, as on the Linux host"
    );
    assert_eq!(to_linux_line_ends(&to_windows_line_ends("x\ny")), "x\ny");
}
