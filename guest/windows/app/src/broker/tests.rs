use super::*;
use std::collections::VecDeque;

fn b64(text: &str) -> String {
    encode(text)
}

#[test]
fn sessions_and_quit_take_no_more_words() {
    assert_eq!(parse_request("sessions").map(|r| r.verb), Some("sessions".into()));
    assert_eq!(parse_request("quit").map(|r| r.verb), Some("quit".into()));
    assert_eq!(parse_request("sessions now"), None);
    assert_eq!(parse_request("quit "), None, "a trailing space is a word");
    assert_eq!(parse_request(""), None);
}

#[test]
fn a_stop_names_what_and_how_long() {
    let request = parse_request("stop viewer 3000").unwrap();
    assert_eq!((request.command.as_str(), request.wait, request.within), ("stop viewer 3000", 3000, 0));
    assert_eq!(parse_request("stop viewer +7").unwrap().command, "stop viewer 7", "as C# reads numbers");
    assert_eq!(parse_request("stop viewer -1"), None);
    assert_eq!(parse_request("stop view_er 1"), None);
    assert_eq!(parse_request("stop  1"), None);
    assert_eq!(parse_request(&format!("stop {} 1", "a".repeat(65))), None);
    assert!(parse_request(&format!("stop {} 1", "a".repeat(64))).is_some());
    assert!(parse_request("stop Zähler-2 1").is_some(), "letters are any letters");
    assert_eq!(parse_request("stop 😀 1"), None, "one past the first plane is no letter in C#");
}

#[test]
fn a_run_says_how_long_and_within_what() {
    let line = format!("run console 5000 {} - 60000", b64("-File x"));
    let request = parse_request(&line).unwrap();
    assert_eq!(request.target, "console");
    assert_eq!(request.command, format!("run 5000 {} -", b64("-File x")));
    assert_eq!((request.wait, request.within), (5000, 60000));
    assert_eq!(parse_request(&format!("run 2 5000 {} - 0", b64("x"))), None, "within has to be more than 0");
    assert_eq!(parse_request(&format!("run 2 -1 {} - 10", b64("x"))), None);
    assert_eq!(parse_request(&format!("run 2 x {} - 10", b64("x"))), None);
    assert_eq!(parse_request("run 2 5 ! - 10"), None, "not Base64");
    assert_eq!(parse_request("run 2 5 - - 10").unwrap().command, "run 5 - -");
    assert_eq!(parse_request("walk 2 5 - - 10"), None);
}

#[test]
fn a_start_has_its_own_time() {
    let request = parse_request(&format!("start 3 viewer {} - 9000", b64("a b"))).unwrap();
    assert_eq!(request.command, format!("start viewer {} -", b64("a b")));
    assert_eq!((request.wait, request.within, request.target.as_str()), (25000, 9000, "3"));
    assert_eq!(parse_request("start 3 vi.ewer - - 9000"), None);
}

#[test]
fn base64_is_taken_as_csharp_takes_it() {
    assert_eq!(decode("aGk=").as_deref(), Some("hi"));
    assert_eq!(decode("").as_deref(), Some(""));
    assert_eq!(decode("aGk"), None, "not in fours");
    assert_eq!(decode("a==="), None);
    assert_eq!(decode("aG=k"), None);
    assert_eq!(decode("aG\tk="), Some("hi".into()), "tabs are passed over");
    assert_eq!(decode(&encode("über")).as_deref(), Some("über"));
}

#[test]
fn words_of_a_line() {
    assert_eq!(word(Some("hello first"), 0), "hello");
    assert_eq!(word(Some("hello first"), 1), "first");
    assert_eq!(word(Some("hello"), 1), "");
    assert_eq!(word(None, 0), "");
}

#[test]
fn console_means_the_console_then_who_is_active_then_the_lowest() {
    assert_eq!(choose("3", &[1, 3], &[], 1), 3);
    assert_eq!(choose("4", &[1, 3], &[], 1), -1);
    assert_eq!(choose("console", &[1, 3], &[], 3), 3);
    assert_eq!(choose("console", &[5, 2, 3], &[3, 5], -1), 3);
    assert_eq!(choose("console", &[5, 2, 3], &[], -1), 2);
    assert_eq!(choose("console", &[], &[], 1), -1);
    assert_eq!(choose("other", &[1], &[1], 1), -1);
    assert_eq!(choose(" 1", &[1], &[], 1), 1, "as C# reads numbers");
}

#[test]
fn only_sessions_with_someone_in_them_count() {
    let entries = [
        SessionEntry { id: 0, state: state_name(4), user: String::new() },
        SessionEntry { id: 1, state: state_name(4), user: r"PC\ann".into() },
        SessionEntry { id: 2, state: state_name(0), user: r"PC\bob".into() },
        SessionEntry { id: 3, state: state_name(42), user: r"PC\cy".into() },
    ];
    assert_eq!(target("console", &entries, 0), 2);
    assert_eq!(target("0", &entries, 0), -1);
    assert_eq!(
        sessions_answer(&entries, 1, |id| id == 2),
        "sessions\n1\tdisconnected\tPC\\ann\tconsole\t-\n2\tactive\tPC\\bob\t-\thelper\n3\t42\tPC\\cy\t-\t-"
    );
}

#[test]
fn a_command_goes_with_its_number_after_the_verb() {
    assert_eq!(framed("run 5000 abc -", 7), "run 7 5000 abc -");
    assert_eq!(framed("quit", 12), "quit 12");
}

#[test]
fn an_answer_is_done_id_code_output() {
    let (id, reply) = parse_done(&format!("done 4 -2 {}", b64("out"))).unwrap();
    assert_eq!((id, reply), (4, Reply { code: -2, output: "out".into() }));
    assert_eq!(parse_done("done 4 0 !").unwrap().1.output, "", "output that isn't Base64 is none");
    assert_eq!(parse_done("done x 0 -"), None);
    assert_eq!(parse_done("done 4 0"), None);
    assert_eq!(parse_done("gone 4 0 -"), None);
}

#[test]
fn pipe_names_are_hex() {
    assert_eq!(pipe_name(&[0xab; 16]), format!("Guesthouse-{}", "ab".repeat(16)));
}

#[test]
fn the_helper_at_sign_in_is_a_program_in_the_program_folder() {
    let folder = r"C:\Program Files\Guesthouse";
    let old = sign_in_helper(r#""C:\Program Files\Guesthouse\guesthouse-session-ab12.exe""#, folder).unwrap();
    assert_eq!(old.program, r"C:\Program Files\Guesthouse\guesthouse-session-ab12.exe");
    assert_eq!(old.command_line, r#""C:\Program Files\Guesthouse\guesthouse-session-ab12.exe""#);
    let new = sign_in_helper(
        r#""c:\program files\guesthouse\guesthouse-guest.exe" session"#,
        r"C:\Program Files\Guesthouse\",
    )
    .unwrap();
    assert_eq!(new.program, r"c:\program files\guesthouse\guesthouse-guest.exe");
    assert_eq!(new.command_line, r#""c:\program files\guesthouse\guesthouse-guest.exe" session"#);
    assert_eq!(sign_in_helper(r"C:\Program Files\Guesthouse\x.exe", folder), Err("no helper at sign-in"));
    assert_eq!(sign_in_helper(r#""""#, folder), Err("no helper at sign-in"));
    assert_eq!(sign_in_helper(r#""x" other"#, folder), Err("no helper at sign-in"));
    assert_eq!(sign_in_helper(r#""C:\Temp\x.exe""#, folder), Err("the helper at sign-in isn't Guesthouse's"));
    assert_eq!(
        sign_in_helper(r#""C:\Program Files\Guesthouse\sub\x.exe" session"#, folder),
        Err("the helper at sign-in isn't Guesthouse's")
    );
    assert_eq!(
        sign_in_helper(r#""C:\Program Files\Guesthouse\a" "b.exe""#, folder),
        Err("the helper at sign-in isn't Guesthouse's")
    );
}

#[test]
fn a_hello_first_at_the_console_is_a_turn_once() {
    let mut turns = ConsoleTurns::default();
    assert!(!turns.hello(2, 7, true, 1), "not at the console");
    assert!(turns.hello(1, 7, true, 1));
    assert_eq!(turns.given(), 1);
    assert!(!turns.hello(1, 7, true, 1), "the same time at the console");
    assert!(!turns.connected(1, true, 7), "Windows' word of the same arrival");
    turns.disconnected(1);
    assert!(turns.connected(1, true, 7), "back at the console");
    assert_eq!(turns.given(), 2);
}

#[test]
fn a_helper_that_connects_again_has_no_turn() {
    let mut turns = ConsoleTurns::default();
    assert!(!turns.hello(1, 7, false, 1));
    assert!(!turns.connected(1, true, 7));
    assert!(turns.hello(1, 8, true, 1), "a new logon is a new sign-in");
}

#[test]
fn a_session_that_comes_without_its_helper_waits_for_its_hello() {
    let mut turns = ConsoleTurns::default();
    assert!(!turns.connected(3, false, 0));
    assert!(turns.hello(3, 9, false, 3), "even a hello again is the turn it waited for");
    assert_eq!(turns.given(), 1);
    let mut turns = ConsoleTurns::default();
    assert!(!turns.connected(3, false, 0));
    turns.disconnected(3);
    assert!(!turns.hello(3, 9, false, 3), "it left before its helper came");
}

#[test]
fn a_missed_turn_goes_to_the_next_helper() {
    let mut turns = ConsoleTurns::default();
    assert!(turns.hello(1, 7, true, 1));
    let first = turns.given();
    turns.missed(first);
    assert!(turns.hello(1, 7, false, 1), "the same logon's next helper");
    assert_eq!(turns.given(), 2);
    turns.missed(first);
    assert!(!turns.hello(1, 7, false, 1), "an earlier turn missed changes nothing");
    turns.clear();
    assert!(turns.hello(1, 7, true, 1), "a start of the pipes anew forgets the console");
}

/// What a pipe would give: each read takes the next piece; past the last, the other end went.
struct Pieces(VecDeque<Vec<u8>>);

impl ReadSome for Pieces {
    fn read_some(&mut self, buffer: &mut [u8], _wait: Option<Duration>) -> Option<usize> {
        let piece = self.0.pop_front()?;
        buffer[..piece.len()].copy_from_slice(&piece);
        Some(piece.len())
    }
}

fn reader(pieces: &[&[u8]]) -> LineReader<Pieces> {
    LineReader::new(Pieces(pieces.iter().map(|piece| piece.to_vec()).collect()))
}

#[test]
fn lines_come_whole_across_reads() {
    let mut lines = reader(&[b"hel", b"lo first\r\r\nsecond\nthi", b"rd"]);
    assert_eq!(lines.read_line(None, 100).as_deref(), Some("hello first"));
    assert_eq!(lines.read_line(None, 100).as_deref(), Some("second"));
    assert_eq!(lines.read_line(None, 100), None, "half a line when the other end went");
}

#[test]
fn a_line_past_its_most_is_none() {
    let mut lines = reader(&[b"12345\n"]);
    assert_eq!(lines.read_line(None, 4), None);
    let mut lines = reader(&[b"1234\n"]);
    assert_eq!(lines.read_line(None, 4).as_deref(), Some("1234"));
}

#[test]
fn a_log_is_cut_to_its_newer_half() {
    assert_eq!(newer_half(b"\xEF\xBB\xBFabcdef"), "def");
    assert_eq!(newer_half("a😀".as_bytes()), "😀", "halved by UTF-16, as C# did");
    assert_eq!(newer_half("😀".as_bytes()), "\u{fffd}");
    assert_eq!(newer_half(b""), "");
}

#[test]
fn a_log_grows_then_halves() {
    let folder = std::env::temp_dir().join(format!("guesthouse-broker-log-{}", std::process::id()));
    let file = folder.join("cap").join("console.log");
    append_log(&file, "one");
    assert_eq!(std::fs::read(&file).unwrap(), b"\xEF\xBB\xBFone\r\n");
    let long = "x".repeat(300 * 1024);
    std::fs::write(&file, &long).unwrap();
    append_log(&file, "two");
    let text = std::fs::read_to_string(&file).unwrap();
    assert_eq!(text.len(), 150 * 1024 + 5);
    assert!(text.ends_with("xtwo\r\n"));
    let _ = std::fs::remove_dir_all(&folder);
}
