use super::*;
use std::io::Read;
use std::process::{Command as Process, Stdio};

fn word(text: &str) -> String {
    base64_encode(text.as_bytes())
}

#[test]
fn hello_says_whether_it_is_the_first() {
    assert_eq!(hello(true), "hello first");
    assert_eq!(hello(false), "hello again");
}

#[test]
fn the_pipe_is_only_a_pipe_by_its_bare_name() {
    assert_eq!(pipe_path("Guesthouse-00ff").as_deref(), Some(r"\\.\pipe\Guesthouse-00ff"));
    assert_eq!(pipe_path(""), None);
    assert_eq!(pipe_path(r"..\x"), None);
    assert_eq!(pipe_path("a/b"), None);
}

#[test]
fn tries_for_the_pipe_come_seldom_after_a_while() {
    assert_eq!(retry_wait(1), SOON);
    assert_eq!(retry_wait(14), SOON);
    assert_eq!(retry_wait(15), SELDOM);
    assert_eq!(retry_wait(1000), SELDOM);
}

#[test]
fn commands_are_read_as_the_service_sends_them() {
    let (run, args, input) = (format!("run 7 30000 {} -", word("-File x")), word("-File x"), "-");
    assert_eq!(
        parse_command(&run),
        Some(("7", Command::Run { wait: 30000, arguments: args.as_str(), input }))
    );
    let start = format!("start 8 clipboard {args} {}", word("key"));
    let key = word("key");
    assert_eq!(
        parse_command(&start),
        Some(("8", Command::Start { name: "clipboard", arguments: args.as_str(), input: key.as_str() }))
    );
    assert_eq!(
        parse_command("stop 9 clipboard 500"),
        Some(("9", Command::Stop { name: "clipboard", grace: 500 }))
    );
    assert_eq!(parse_command("quit 10"), Some(("10", Command::Quit)));
    assert_eq!(parse_command("quit 10 more words"), Some(("10", Command::Quit)), "a quit is a quit");
}

#[test]
fn what_isnt_a_command_has_no_answer_or_is_not_understood() {
    assert_eq!(parse_command(""), None);
    assert_eq!(parse_command("run"), None);
    assert_eq!(parse_command("run 1"), Some(("1", Command::Other)));
    assert_eq!(parse_command("run 1 soon - -"), Some(("1", Command::Other)), "a wait that isn't a number");
    assert_eq!(parse_command("start 1 n -"), Some(("1", Command::Other)));
    assert_eq!(parse_command("stop 1 n"), Some(("1", Command::Other)));
    assert_eq!(parse_command("Run 1 0 - -"), Some(("1", Command::Other)));
    assert_eq!(parse_command("run 1 0  - -"), Some(("1", Command::Other)), "every space splits");
}

#[test]
fn numbers_are_read_as_dotnet_read_them() {
    assert_eq!(dotnet_int("42"), Some(42));
    assert_eq!(dotnet_int("+42"), Some(42));
    assert_eq!(dotnet_int("-1"), Some(-1));
    assert_eq!(dotnet_int("\t5"), Some(5));
    assert_eq!(dotnet_int("2147483648"), None);
    assert_eq!(dotnet_int("1.0"), None);
    assert_eq!(dotnet_int(""), None);
}

#[test]
fn waits_are_dotnets() {
    assert_eq!(wait_of(0), Ok(Some(Duration::ZERO)));
    assert_eq!(wait_of(1500), Ok(Some(Duration::from_millis(1500))));
    assert_eq!(wait_of(-1), Ok(None));
    assert!(wait_of(-2).is_err());
}

#[test]
fn words_are_base64_as_strict_as_dotnets() {
    assert_eq!(decode_word("-").as_deref(), Ok(""));
    assert_eq!(decode_word("").as_deref(), Ok(""));
    assert_eq!(decode_word(&word("é ✓")).as_deref(), Ok("é ✓"));
    assert_eq!(decode_word("YQ==").as_deref(), Ok("a"));
    for wrong in ["YQ", "YQ=", "Y===", "YQ==YQ==", "!!!!", "YQ=A"] {
        assert_eq!(decode_word(wrong), Err(NOT_BASE64.to_owned()), "{wrong}");
    }
    assert_eq!(decode_word("/w==").as_deref(), Ok("\u{fffd}"), "not UTF-8");
}

#[test]
fn answers_carry_their_output_in_base64() {
    assert_eq!(done("3", 0, "up"), "done 3 0 dXA=");
    assert_eq!(done("4", -1, ""), "done 4 -1 ");
    assert_eq!(done("5", 0, QUITTING), format!("done 5 0 {}", word("quitting")));
    assert_eq!(started(1234), "started");
    assert_eq!(started(0), "not started");
    assert_eq!(stopped(true), "stopped");
    assert_eq!(stopped(false), "not running");
}

#[test]
fn lines_end_as_dotnets_readers_end_them() {
    let mut lines = LineCutter::new(100);
    assert_eq!(lines.push(b"a\r\nb\nc\rd"), [b"a".to_vec(), b"b".to_vec(), b"c".to_vec()]);
    assert_eq!(lines.push(b"\r"), [b"d".to_vec()]);
    assert!(lines.push(b"\n").is_empty(), "the \\n of a \\r\\n split between reads");
    assert_eq!(lines.push(b"\n"), [Vec::<u8>::new()], "an empty line");
    lines.push(b"tail");
    assert_eq!(lines.finish(), Some(b"tail".to_vec()));
    assert_eq!(lines.finish(), None);
}

#[test]
fn a_long_line_keeps_its_start() {
    let mut lines = LineCutter::new(4);
    assert!(lines.push(b"abcdefgh").is_empty());
    assert_eq!(lines.push(b"ij\nok\n"), [b"abcd".to_vec(), b"ok".to_vec()]);
}

#[test]
fn output_is_collected_up_to_the_most() {
    let mut output = Collected::new(7);
    output.add("abcd");
    output.add("efgh");
    output.add("ijkl");
    assert_eq!(output.text(), "abcd\r\nefgh\r\n", "the line that passes the most is kept whole");
    assert_eq!(run_output(output.text(), "", 7), "abcd\r\ne");
    assert_eq!(run_output("out\r\n", "err\r\n", 100), "out\r\nerr\r\n", "errors come after");
}

#[test]
fn the_cut_counts_utf16_as_dotnet_did() {
    assert_eq!(cut_utf16("aé✓", 3), "aé✓");
    assert_eq!(cut_utf16("aé✓", 2), "aé");
    assert_eq!(cut_utf16("a😀b", 3), "a😀");
    assert_eq!(cut_utf16("a😀b", 2), "a\u{fffd}", "half a pair");
    assert_eq!(cut_utf16("abc", 0), "");
}

/// As Windows PowerShell writes a redirected error stream.
const CLIXML: &str = "#< CLIXML\r\n<Objs Version=\"1.1.0.1\" xmlns=\"http://schemas.microsoft.com/powershell/2004/04\">\
<Obj S=\"progress\" RefId=\"0\"><TN RefId=\"0\"><T>System.Management.Automation.PSCustomObject</T></TN>\
<MS><I64 N=\"SourceId\">1</I64><PR N=\"Record\"><AV>Preparing modules for first use.</AV></PR></MS></Obj>\
<S S=\"Error\">Write-Error 'b&lt;o&gt;m &amp; &quot;x&quot;' : b&lt;o&gt;m_x000D__x000A_</S>\
<S S=\"Error\">    + CategoryInfo : NotSpecified_x000D__x000A_</S>\
<S S=\"Error\">_xD83D__xDE00_ _x005F_x0041_ &amp;lt;</S></Objs>\r\n";

#[test]
fn clixml_errors_are_their_text_without_the_progress() {
    assert_eq!(
        clixml_errors(CLIXML),
        "Write-Error 'b<o>m & \"x\"' : b<o>m\r\n    + CategoryInfo : NotSpecified\r\n😀 _x0041_ &lt;"
    );
    assert_eq!(clixml_errors("plain error\r\n"), "plain error\r\n", "not CLIXML");
    assert_eq!(clixml_errors("#< CLIXML\r\n<S S=\"Error\">no end"), "");
    assert_eq!(clixml_errors("#< CLIXML\r\n<S S=\"Error\">_xD800_</S>"), "\u{fffd}", "half a pair");
    assert_eq!(run_output("out\r\n", CLIXML, 9), "out\r\nWrit");
}

/// What a real PowerShell writes is cut into the lines .NET's reader gave, in PowerShell 7 where this
/// machine has it.
#[test]
fn a_real_powershells_lines() {
    let Ok(mut child) = Process::new("pwsh")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "'one'; ''; [Console]::Out.Write(\"two`rthree`r`nlast\")",
        ])
        .stdout(Stdio::piped())
        .spawn()
    else {
        eprintln!("no pwsh here");
        return;
    };
    let mut bytes = Vec::new();
    child.stdout.take().unwrap().read_to_end(&mut bytes).unwrap();
    child.wait().unwrap();
    let mut cutter = LineCutter::new(MOST_OUTPUT_LINE);
    let mut output = Collected::new(MOST_OUTPUT);
    for line in cutter.push(&bytes).into_iter().chain(cutter.finish()) {
        output.add(&String::from_utf8_lossy(&line));
    }
    assert_eq!(output.text(), "one\r\n\r\ntwo\r\nthree\r\nlast\r\n");
}
