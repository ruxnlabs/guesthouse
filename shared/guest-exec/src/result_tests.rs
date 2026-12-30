use super::*;
use serde_json::{Value, json};

fn as_json(result: &ExecResult) -> Value {
    serde_json::to_value(result).unwrap()
}

#[test]
fn a_commands_exit_code_is_passed_on_where_there_is_room() {
    for (code, cli) in [
        (0, 0),
        (7, 7),
        (122, 122),
        (123, 123),
        (124, 123),
        (130, 123),
        (255, 123),
        (256, 123),
        (-1, 123),
        (i64::MIN, 123),
        (i64::MAX, 123),
    ] {
        let result = ExecResult::exited(code);
        let beside = (!(0..=122).contains(&code)).then_some(code);
        assert_eq!(map_cli_exit_code(&result), (cli, beside), "{code}");
        assert_eq!(as_json(&result)["exit_code"], json!(code));
        assert_eq!(as_json(&result)["error"], Value::Null);
    }
}

#[test]
fn a_crash_in_windows_is_a_positive_number() {
    let result = ExecResult::exited(windows_exit_code(0xC000_0005));
    assert_eq!(as_json(&result)["exit_code"], json!(3_221_225_477_i64));
    assert_eq!(map_cli_exit_code(&result), (123, Some(3_221_225_477)));
}

#[test]
fn every_error_has_its_code_and_its_word_and_no_exit_code() {
    for (error, cli, word) in [
        (ExecError::Timeout, 124, "timeout"),
        (ExecError::VmNotRunning, 125, "vm_not_running"),
        (ExecError::AgentUnreachable, 125, "agent_unreachable"),
        (ExecError::NoDesktopSession, 125, "no_desktop_session"),
        (ExecError::StartFailed, 125, "start_failed"),
        (ExecError::ConnectionLost, 125, "connection_lost"),
        (ExecError::Cancelled, 130, "cancelled"),
        (ExecError::Busy, 125, "busy"),
        (ExecError::PermissionDenied, 125, "permission_denied"),
    ] {
        let said = ExecResultPayload { exit_code: Some(0), error: Some(error), ..Default::default() };
        for result in [ExecResult::failed(error, "why"), ExecResult::from_guest(said)] {
            assert_eq!((result.error(), result.exit_code()), (Some(error), None));
            assert_eq!(map_cli_exit_code(&result), (cli, None));
            assert_eq!(
                (&as_json(&result)["error"], &as_json(&result)["exit_code"]),
                (&json!(word), &Value::Null)
            );
        }
    }
}

#[test]
fn a_guest_that_says_neither_is_no_success() {
    let result = ExecResult::from_guest(ExecResultPayload::default());
    assert_eq!(map_cli_exit_code(&result), (123, None));
}

fn bounded(limit: usize, pieces: &[&[u8]]) -> BoundedStream {
    let mut stream = BoundedStream::new(limit);
    for piece in pieces {
        stream.push(piece);
        assert!(stream.kept() <= limit);
    }
    stream
}

#[test]
fn a_stream_within_its_limit_is_kept_whole() {
    let stream = bounded(10, &[b"01234", b"", b"56789"]);
    let whole = BoundedText { text: "0123456789".into(), truncated: false };
    assert_eq!(stream.into_text(), whole);
}

#[test]
fn a_longer_stream_keeps_its_start_and_its_end() {
    for pieces in [&[&b"0123456789abc"[..]][..], &[b"012", b"3456", b"789ab", b"c"], &[b"0123456789", b"abc"]]
    {
        let stream = bounded(9, pieces);
        assert_eq!(stream.dropped(), 4);
        assert_eq!(stream.into_text(), BoundedText { text: "012389abc".into(), truncated: true });
    }
    for limit in 0..4 {
        let stream = bounded(limit, &[b"0123", b"4", b"56789"]);
        assert_eq!(stream.dropped(), 10 - limit as u64);
        assert_eq!(stream.into_text().text.len(), limit);
    }
}

#[test]
fn a_gibibyte_takes_no_more_room_than_the_limit() {
    const PIECE: usize = 1024 * 1024;
    let mut stream = BoundedStream::default();
    stream.push(b"the start ");
    let piece = vec![b'.'; PIECE];
    for _ in 0..1024 {
        stream.push(&piece);
    }
    stream.push(b" the end");
    assert_eq!(stream.kept(), DEFAULT_JSON_STREAM_LIMIT);
    assert!(stream.head.capacity() + stream.tail.capacity() <= 2 * DEFAULT_JSON_STREAM_LIMIT);
    let all = 1024 * PIECE as u64 + 18;
    assert_eq!(stream.dropped(), all - DEFAULT_JSON_STREAM_LIMIT as u64);

    let result = ExecResult::exited(0).with_output(stream, BoundedStream::default());
    assert!(result.truncated);
    assert_eq!(result.stdout.len(), DEFAULT_JSON_STREAM_LIMIT);
    assert!(result.stdout.starts_with("the start ....") && result.stdout.ends_with(".... the end"));
}

#[test]
fn a_cut_never_leaves_half_a_character() {
    let text = "aä€😀".repeat(40);
    for limit in 0..text.len() {
        for piece in [1, 7, text.len()] {
            let pieces: Vec<&[u8]> = text.as_bytes().chunks(piece).collect();
            let kept = bounded(limit, &pieces).into_text().text;
            assert!(!kept.contains('\u{FFFD}'), "limit {limit}: {kept}");
            assert!(kept.len() <= limit && kept.len() + 6 >= limit, "limit {limit}: {}", kept.len());
        }
    }
}

#[test]
fn bytes_that_are_no_text_become_the_replacement_character() {
    let text = |bytes: &[u8]| bounded(100, &[bytes]).into_text().text;
    assert_eq!(text(b"a\xFFb"), "a\u{FFFD}b");
    // The stream itself ended in the middle of a character, so that shows.
    assert_eq!(text(b"a\xE2\x82"), "a\u{FFFD}");
    assert_eq!(text(b"\x80\x80a"), "\u{FFFD}\u{FFFD}a");
    // Where it was cut, what can't be a cut character stays, as far as there is room for it.
    assert_eq!(bounded(10, &[b"ab\xFF.......\xFFcd"]).into_text().text, "ab\u{FFFD}\u{FFFD}cd");
    assert_eq!(bounded(6, &[b"ab\xFF----\xFFcd"]).into_text().text, "abcd");
}

/// Each byte that is no text becomes three, so the limit has to count what they became.
#[test]
fn the_limit_counts_the_text_and_not_the_bytes_it_was_made_of() {
    for limit in [MCP_STREAM_LIMIT, DEFAULT_JSON_STREAM_LIMIT] {
        for length in [limit / 3 + 1, limit - 1, limit, limit + 1, 3 * limit] {
            let result = ExecResult::exited(0)
                .with_output(bounded(limit, &[&vec![0xFF; length]]), BoundedStream::new(limit));
            assert!(result.stdout.len() <= limit && result.truncated, "{length} bytes in {limit}");
            assert!(result.stdout.len() + 6 > limit, "no more is left out than has to be");
            assert!(result.stdout.chars().all(|letter| letter == '\u{FFFD}'));
        }
        let fits = bounded(limit, &[&vec![0xFF; limit / 3]]).into_text();
        assert_eq!((fits.text.len(), fits.truncated), (limit / 3 * 3, false));
    }
}

#[test]
fn text_that_grew_too_long_keeps_its_start_and_its_end() {
    let bytes = [&b"start"[..], &[0xFF; 30], b"end"].concat();
    for limit in [38, 60] {
        let BoundedText { text, truncated } = bounded(limit, &[&bytes]).into_text();
        assert!(text.starts_with("start\u{FFFD}") && text.ends_with("\u{FFFD}end"), "{text}");
        assert!(truncated && text.len() <= limit);
    }
    // Every limit, with characters of every length among bytes that are none.
    let bytes = b"a\xC3\xA4\xFF\xE2\x82\xAC\xE2\x82\xF0\x9F\x98\x80\x80".repeat(5);
    let whole = String::from_utf8_lossy(&bytes).into_owned();
    for limit in 0..=whole.len() + 1 {
        let BoundedText { text, truncated } = bounded(limit, &[&bytes]).into_text();
        assert!(text.len() <= limit, "{} bytes in {limit}", text.len());
        assert_eq!(truncated, text != whole, "limit {limit}");
    }
}

#[test]
fn a_copy_passes_on_what_the_guest_said() {
    let said = CpResultPayload { files: 1, bytes: 5, skipped: vec!["a".into()], ..Default::default() };
    let expected = json!({"error": null, "message": null, "files": 1, "bytes": 5, "skipped": ["a"]});
    assert_eq!(serde_json::to_value(CpResult::from(said)).unwrap(), expected);
}
