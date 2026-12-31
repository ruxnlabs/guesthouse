use super::door::{
    Accepted, Door, End, First, LINE_TIME, Line, MOST_WAITING, has_token, read_first, read_line,
};
use super::hvsock::{
    AF_HYPERV, HV_GUID_PARENT, HV_GUID_ZERO, HvGuid, SERVICE_GUID, SERVICE_PORT, SockaddrHv, is_parent_peer,
    port_service,
};
use super::shell::{Shell, answer_in};
use super::turn::Way;
use super::*;
use guesthouse_agent_link_core::{
    Answer, Error as LinkError, HostSession, MAX_ANSWER_BYTES, MAX_SCRIPT_BYTES, WORD_RUN, format_host_hello,
    read_guest_hello,
};
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread::{JoinHandle, sleep, spawn};

pub(super) const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const TOKEN_V2_NEW: &str = "fedcba9876543210fedcba9876543210";
const HERE: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

fn next_nonce() -> Option<String> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    Some(format!("{n:032x}"))
}

fn no_nonce() -> Option<String> {
    None
}

fn parse(words: &[&str]) -> Result<Options, String> {
    Options::parse(&words.iter().map(|&word| word.to_owned()).collect::<Vec<_>>())
}

fn parse_serial(words: &[&str]) -> Result<SerialOptions, String> {
    SerialOptions::parse(&words.iter().map(|&word| word.to_owned()).collect::<Vec<_>>())
}

/// A folder of the test's own, gone with it.
pub(super) struct Folder(PathBuf);

impl Folder {
    pub(super) fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name =
            format!("guesthouse-agent-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let folder = std::env::temp_dir().join(name);
        fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    fn file(&self, name: &str, text: impl AsRef<[u8]>) -> PathBuf {
        let file = self.0.join(name);
        fs::write(&file, text).unwrap();
        file
    }

    pub(super) fn token(&self) -> Token {
        Token::read(&self.file("token.txt", format!("{TOKEN}\r\n"))).unwrap()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_controller_is_known_by_its_id() {
    assert!(is_serial_controller(r"PCI\VEN_1AF4&DEV_1003&SUBSYS_00031AF4&REV_00\3&13C0B0C5&0&28"));
    assert!(is_serial_controller(r"pci\ven_1af4&dev_1043&subsys_11001af4&rev_01\4&1"));
    assert!(!is_serial_controller(r"PCI\VEN_1AF4&DEV_1041&SUBSYS_11001AF4&REV_01\4&1"));
    assert!(!is_serial_controller(r"PCI\VEN_8086&DEV_1003&SUBSYS_00031AF4&REV_00\3"));
    assert!(!is_serial_controller(r"PCI\VEN_1AF4&DEV_1003"));
    assert!(!is_serial_controller(""));
}

#[test]
fn the_service_of_every_version_starts_it_with_one_word() {
    let options = parse(&["--restart-on-change"]).unwrap();
    assert_eq!(options, Options { restart_on_change: true, ..Options::default() });
    assert_eq!(options.token_file, Path::new(r"C:\ProgramData\Guesthouse\token.txt"));
    assert_eq!((options.port, options.any_machine), (8765, false));
    assert_eq!(options.listen_address.to_string(), "0.0.0.0");
    assert_eq!(options.host_address.to_string(), "10.0.2.2");
}

#[test]
fn each_option_is_taken_and_nothing_else() {
    let words = ["--any-machine", "--token-file", "t x", "--port", "99", "--listen-address", "127.0.0.1"];
    let options = parse(&[&words[..], &["--host-address", "127.0.0.2"]].concat()).unwrap();
    assert!(options.any_machine && !options.restart_on_change);
    assert_eq!((options.token_file.as_path(), options.port), (Path::new("t x"), 99));
    assert_eq!(options.listen_address.to_string(), "127.0.0.1");
    assert_eq!(options.host_address.to_string(), "127.0.0.2");
    for wrong in [
        &["--port"][..],
        &["--port", "many"],
        &["--port", "65536"],
        &["--token-file"],
        &["--host-address", "host"],
        &["--listen-address", ""],
        &["--restart"],
        &["agent"],
        &[""],
    ] {
        assert!(parse(wrong).is_err(), "{wrong:?}");
    }
}

#[test]
fn serial_only_mode_takes_only_any_machine() {
    assert_eq!(parse_serial(&[]).unwrap(), SerialOptions { any_machine: false });
    assert_eq!(parse_serial(&["--any-machine"]).unwrap(), SerialOptions { any_machine: true });
    for wrong in
        [&["--port", "8765"][..], &["--token-file", "t"], &["--restart-on-change"], &["agent-v2"], &[""]]
    {
        assert!(parse_serial(wrong).is_err(), "{wrong:?}");
    }
}

#[test]
fn a_token_is_the_text_of_its_file() {
    let folder = Folder::new();
    let token = |text: &str| token_in(&folder.file("token.txt", text));
    assert_eq!(token("abc").as_deref(), Some("abc"));
    assert_eq!(token("\u{feff} a b \r\n").as_deref(), Some("a b"));
    for nothing in ["", "\r\n", "\u{feff}", "\u{feff}\r\n "] {
        assert_eq!(token(nothing), None, "{nothing:?}");
    }
    assert_eq!(token_in(&folder.file("token.txt", [0xff, 0xfe, b'a', 0])), None);
    assert!(Token::read(&folder.0.join("none")).is_none());
}

#[test]
fn a_new_token_counts_at_once_and_a_lost_one_goes_on() {
    let folder = Folder::new();
    let token = folder.token();
    assert_eq!(token.now(), TOKEN);
    folder.file("token.txt", "new\r\n");
    assert_eq!(token.now(), "new");
    for nothing in ["", "\r\n", "\u{feff}"] {
        folder.file("token.txt", nothing);
        assert_eq!(token.now(), "new");
    }
    fs::remove_file(folder.0.join("token.txt")).unwrap();
    assert_eq!(token.now(), "new");
}

#[test]
fn a_line_has_the_whole_token_and_a_space() {
    assert!(has_token(b"abc YQ==", "abc") && has_token(b"abc ", "abc") && has_token(b"a b YQ==", "a b"));
    for wrong in ["abd YQ==", "ab YQ==", "abcd YQ==", "ABC YQ==", "abc", "abcYQ==", "ab", "", " YQ=="] {
        assert!(!has_token(wrong.as_bytes(), "abc"), "{wrong}");
    }
    assert!(!has_token(b" YQ==", "") && !has_token(b"", ""));
}

/// Gives a byte at a time, as a slow caller sends them.
struct Slow<'a>(&'a [u8]);

impl Read for Slow<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let one = buffer.len().min(1);
        self.0.read(&mut buffer[..one])
    }
}

#[test]
fn a_line_is_read_however_it_comes() {
    let folder = Folder::new();
    let token = folder.token();
    let right = format!("{TOKEN} YQ==\r\nignored");
    let line = Some(Line { token: TOKEN.into(), script: b"YQ==\r".into() });
    assert_eq!(read_line(&mut right.as_bytes(), &token), line);
    assert_eq!(read_line(&mut Slow(right.as_bytes()), &token), line);
    let empty = read_line(&mut Slow(format!("{TOKEN} \n").as_bytes()), &token).unwrap();
    assert!(empty.script.is_empty());
    for wrong in [
        format!("{TOKEN} YQ=="),
        format!("{TOKEN}\n"),
        format!("{TOKEN}YQ==\n"),
        format!("{} YQ==\n", TOKEN.replace('f', "e")),
        "YQ==\n".into(),
        "\n".into(),
        String::new(),
    ] {
        assert_eq!(read_line(&mut wrong.as_bytes(), &token), None, "{wrong}");
        assert_eq!(read_line(&mut Slow(wrong.as_bytes()), &token), None, "{wrong}");
    }
}

#[test]
fn a_line_that_never_ends_is_given_up() {
    let folder = Folder::new();
    let token = folder.token();
    let start = format!("{TOKEN} ");
    assert_eq!(read_line(&mut start.as_bytes().chain(std::io::repeat(b'A')), &token), None);
    assert_eq!(read_line(&mut std::io::repeat(b'A'), &token), None);
}

#[test]
fn an_answer_is_told_from_noise() {
    let said = Some(Some("né".to_owned()));
    assert_eq!(answer_in(b"m4rk bsOp\n", "m4rk"), said);
    assert_eq!(answer_in(b"m4rk \n", "m4rk"), Some(Some(String::new())));
    // Cut by the end of the output, or with something else in it.
    assert_eq!(answer_in(b"m4rk bsOp", "m4rk"), None);
    assert_eq!(answer_in(b"m4rk bs noise\n", "m4rk"), Some(None));
    for noise in ["bsOp\n", "m4r bsOp\n", "m4rkbsOp\n", "xm4rk bsOp\n", " m4rk bsOp\n", "\n", ""] {
        assert_eq!(answer_in(noise.as_bytes(), "m4rk"), None, "{noise:?}");
    }
}

#[test]
fn another_file_of_the_program_is_seen() {
    let folder = Folder::new();
    let own = folder.file("guesthouse-agent-0123456789ab.exe", "own");
    let changed = |watched: &mut Watched| {
        watched.next_look = Instant::now();
        watched.has_changed()
    };
    let mut watched = Watched::new(&own);
    assert!(!changed(&mut watched));
    // The program is back beside the copy that did its work.
    let program = folder.file(crate::PROGRAM, "program");
    assert!(changed(&mut watched));
    let mut watched = Watched::new(&program);
    assert!(!changed(&mut watched));
    folder.file(crate::PROGRAM, "another");
    fs::File::options().write(true).open(&program).unwrap().set_modified(SystemTime::UNIX_EPOCH).unwrap();
    assert!(changed(&mut watched));
    let mut watched = Watched::new(&program);
    fs::rename(&program, folder.0.join("old.exe")).unwrap();
    assert!(changed(&mut watched));
}

/// An agent without its PowerShell on a port of its own: it says each script back, but for a few words.
struct Agent {
    address: SocketAddr,
    folder: Folder,
    is_other: Arc<AtomicBool>,
    serving: JoinHandle<End>,
}

fn way(is_other: &AtomicBool) -> Way {
    if is_other.load(Ordering::Relaxed) { Way::WhenIdle } else { Way::Stay }
}

impl Agent {
    fn start(host: IpAddr, line_time: Duration) -> Self {
        Self::start_with(host, line_time, TOKEN, next_nonce)
    }

    fn start_with(
        host: IpAddr,
        line_time: Duration,
        initial_token: &str,
        nonce: fn() -> Option<String>,
    ) -> Self {
        let folder = Folder::new();
        let token = Token::read(&folder.file("token.txt", format!("{initial_token}\r\n"))).unwrap();
        let listener = TcpListener::bind((HERE, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let door = Door::open(listener, host, token, line_time, nonce).unwrap();
        let is_other = Arc::new(AtomicBool::new(false));
        let (token_file, other) = (folder.0.join("token.txt"), Arc::clone(&is_other));
        let run = move |script: &str| match script {
            "exit" => None,
            "empty" => Some(String::new()),
            "long" => Some("x".repeat(20 << 20)),
            "over 4m utf8" => Some(format!("a{}", "é".repeat(2 << 20))),
            "slow" => {
                sleep(Duration::from_millis(700));
                Some(script.to_owned())
            }
            "new token" => {
                fs::write(&token_file, "new").unwrap();
                Some("changed".into())
            }
            "new token v2" => {
                fs::write(&token_file, TOKEN_V2_NEW).unwrap();
                Some("changed".into())
            }
            _ => Some(script.to_owned()),
        };
        let serving = spawn(move || door.serve(run, || way(&other), || true));
        Self { address, folder, is_other, serving }
    }

    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(self.address).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        stream
    }

    fn send(&self, token: &str, script: &str) -> TcpStream {
        let mut stream = self.connect();
        writeln!(stream, "{token} {}", base64_encode(script.as_bytes())).unwrap();
        stream
    }

    fn ask(&self, token: &str, script: &str) -> String {
        rest(self.send(token, script))
    }
}

pub(super) fn rest(mut stream: TcpStream) -> String {
    let mut said = String::new();
    stream.read_to_string(&mut said).unwrap();
    said
}

/// Asserts that the peer closed the connection without sending any bytes. On macOS/BSD, closing a
/// socket while unread rejected input remains in the receive buffer can surface as `ConnectionReset`.
fn assert_closed_empty(mut stream: TcpStream, context: &str) {
    let mut said = Vec::new();
    match stream.read_to_end(&mut said) {
        Ok(_) => assert!(said.is_empty(), "{context}: got {said:?}"),
        Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => {
            assert!(said.is_empty(), "{context}: got {said:?} before reset");
        }
        Err(err) => panic!("{context}: unexpected read error: {err}"),
    }
}

#[test]
fn a_request_with_the_token_is_answered_and_no_other() {
    let agent = Agent::start(HERE, LINE_TIME);
    assert_eq!(agent.ask(TOKEN, "é ✓"), "é ✓");
    assert_eq!(agent.ask("wrong", "a"), "");
    assert_eq!(agent.ask(&TOKEN.replace('f', "e"), &"a".repeat(3 << 20)), "", "read to its end");
    assert_eq!(agent.ask(TOKEN, "exit"), "");
    let mut stream = agent.connect();
    stream.write_all(format!("{TOKEN} not Base64\n").as_bytes()).unwrap();
    assert_eq!(rest(stream), "");
    let mut stream = agent.connect();
    stream.write_all(format!("{TOKEN} YQ==").as_bytes()).unwrap();
    stream.shutdown(Shutdown::Write).unwrap();
    assert_eq!(rest(stream), "", "half a line is no request");
    let long = "ü".repeat(3 << 20);
    assert_eq!(agent.ask(TOKEN, &long), long);
}

#[test]
fn only_the_host_is_answered() {
    let agent = Agent::start(Ipv4Addr::new(127, 0, 0, 2).into(), LINE_TIME);
    let mut stream = agent.connect();
    let _ = writeln!(stream, "{TOKEN} YQ==");
    let mut said = Vec::new();
    let _ = stream.read_to_end(&mut said);
    assert!(said.is_empty());
}

#[test]
fn a_new_token_works_right_after_the_script_that_makes_it() {
    let agent = Agent::start(HERE, LINE_TIME);
    // The last one had the old token as it came, and has its turn after the change.
    let slow = agent.send(TOKEN, "slow");
    sleep(Duration::from_millis(100));
    let change = agent.send(TOKEN, "new token");
    sleep(Duration::from_millis(100));
    let late = agent.send(TOKEN, "late");
    assert_eq!((rest(slow), rest(change), rest(late)), ("slow".into(), "changed".into(), String::new()));
    assert_eq!(agent.ask("new", "a"), "a");
    assert_eq!(agent.ask(TOKEN, "a"), "");
    fs::remove_file(agent.folder.0.join("token.txt")).unwrap();
    assert_eq!(agent.ask("new", "a"), "a");
}

#[test]
fn silent_callers_hold_up_nobody_and_the_first_gives_way() {
    let agent = Agent::start(HERE, LINE_TIME);
    let mut silent: Vec<TcpStream> = (0..MOST_WAITING).map(|_| agent.connect()).collect();
    sleep(Duration::from_millis(200));
    let begun = Instant::now();
    assert_eq!(agent.ask(TOKEN, "a"), "a");
    assert_eq!(rest(silent.remove(0)), "", "one too many, so the first was closed");
    assert!(begun.elapsed() < Duration::from_secs(2));
    // The others still have their time.
    let mut second = silent.remove(0);
    writeln!(second, "{TOKEN} YQ==").unwrap();
    assert_eq!(rest(second), "a");
}

#[test]
fn a_line_that_trickles_has_no_more_time_than_another() {
    let agent = Agent::start(HERE, Duration::from_millis(500));
    let mut stream = agent.connect();
    let begun = Instant::now();
    let mut writer = stream.try_clone().unwrap();
    let trickle = spawn(move || {
        while begun.elapsed() < Duration::from_secs(5) && writer.write_all(b"a").is_ok() {
            sleep(Duration::from_millis(50));
        }
    });
    let mut said = Vec::new();
    let _ = stream.read_to_end(&mut said);
    assert!(said.is_empty() && begun.elapsed() < Duration::from_secs(3), "{:?}", begun.elapsed());
    trickle.join().unwrap();
}

#[test]
fn a_caller_that_goes_or_does_not_read_holds_up_nobody() {
    let agent = Agent::start(HERE, LINE_TIME);
    drop(agent.send(TOKEN, "slow"));
    let unread = agent.send(TOKEN, "long");
    let begun = Instant::now();
    assert_eq!(agent.ask(TOKEN, "a"), "a");
    assert!(begun.elapsed() < Duration::from_secs(5));
    assert_eq!(rest(unread).len(), 20 << 20);
}

#[test]
fn it_ends_for_a_new_program_only_when_nobody_is_there() {
    let agent = Agent::start(HERE, LINE_TIME);
    let mut waiting = agent.connect();
    let slow = agent.send(TOKEN, "slow");
    let unread = agent.send(TOKEN, "long");
    sleep(Duration::from_millis(100));
    agent.is_other.store(true, Ordering::Relaxed);
    assert_eq!(rest(slow), "slow");
    writeln!(waiting, "{TOKEN} YQ==").unwrap();
    assert_eq!(rest(waiting), "a");
    sleep(Duration::from_millis(500));
    assert!(!agent.serving.is_finished(), "an answer is still on its way");
    assert_eq!(rest(unread).len(), 20 << 20);
    assert_eq!(agent.serving.join().unwrap(), End::Changed);
}

/// The agent's PowerShell with the shell there is, or `None` where there is none.
fn shell(folder: &Folder) -> Option<Shell> {
    let name = std::env::var("GUESTHOUSE_GUEST_SHELL").ok().filter(|name| !name.is_empty());
    let program = PathBuf::from(name.unwrap_or_else(|| "pwsh".into()));
    let mut shell = Shell::new(program.clone(), folder.0.clone(), || Some("m4rk".into()));
    if shell.run("'here'").is_none() {
        eprintln!("skipped: {} does not run here", program.display());
        return None;
    }
    Some(shell)
}

#[test]
fn scripts_share_a_powershell_and_nothing_of_their_own() {
    let folder = Folder::new();
    let Some(mut shell) = shell(&folder) else { return };
    let mut said = |script: &str| shell.run(script).expect("an answer").replace("\r\n", "\n");
    let process = said("$PID");
    assert!(process.trim().parse::<u32>().is_ok(), "{process:?}");
    assert_eq!(said("$PID"), process);
    assert_eq!(said("'é ✓'"), "é ✓\n");
    assert_eq!(said(""), "");
    assert_eq!(said("Write-Host 'noise'; [Console]::Write('more noise'); 'said'"), "said\n");
    assert_eq!(
        said("function Mine { 'mine' }; $mine = 1; $global:kept = 2; $script:too = 3; Mine"),
        "mine\n"
    );
    assert_eq!(
        said("\"$([bool](Get-Command Mine -ErrorAction SilentlyContinue)) $mine $kept $too\""),
        "False  2 3\n"
    );
    assert_eq!(said("'before'; throw 'broke'; 'after'"), "ERROR: broke");
    assert!(said("'before'; if (").starts_with("ERROR: "));
    let error = said("'before'; Write-Error 'told'; 'after'");
    assert!(error.starts_with("before\n") && error.contains("told") && error.ends_with("after\n"), "{error}");
    said("$ErrorActionPreference = 'Stop'; $global:ErrorActionPreference = 'Stop'");
    assert_eq!(said("\"$ErrorActionPreference $ProgressPreference\""), "Continue SilentlyContinue\n");
    // Windows PowerShell wraps plain text there too, and pwsh only what it lays out.
    let wide = said("[pscustomobject]@{ First = 1; Second = 'x' * 300 }");
    assert_eq!(wide.lines().map(|line| line.chars().count()).max(), Some(220));
    assert_eq!(said("'a'; return; 'b'"), "a\n");
    assert_eq!(said("'a'; break; 'b'"), "a\n");
    assert_eq!(said("[Console]::In.ReadLine(); 'went on'"), "went on\n");
    // The temp folder may be given by its short name, and PowerShell says the long one.
    let place = said("(Get-Location).Path");
    assert_eq!(fs::canonicalize(place.trim_end()).unwrap(), fs::canonicalize(&folder.0).unwrap());
    let long = "é".repeat(2 << 20);
    assert_eq!(said(&format!("'{long}'.Length")), format!("{}\n", 2 << 20));
    assert_eq!(said("$PID"), process, "all in one process");
}

#[test]
fn output_without_end_is_ended() {
    let folder = Folder::new();
    let Some(mut shell) = shell(&folder) else { return };
    let said = shell.run("$long = 'x' * 219; while ($true) { ,$long * 1000 }").unwrap();
    assert_eq!(said, "ERROR: it wrote more than 64 Mi letters");
    assert_eq!(shell.run("'next'").unwrap().trim_end(), "next");
}

#[test]
fn a_powershell_that_ends_makes_room_for_another() {
    let folder = Folder::new();
    let Some(mut shell) = shell(&folder) else { return };
    let first = shell.run("$PID").unwrap();
    assert_eq!(shell.run("'lost'; exit"), None);
    let second = shell.run("$PID").unwrap();
    assert_ne!(first, second);
    assert_eq!(shell.run("Stop-Process -Id $PID -Force; Start-Sleep 60"), None);
    let third = shell.run("$PID").unwrap();
    assert_ne!(second, third);
}

/// Something it started has its output open after its end, and writes there.
#[cfg(unix)]
#[test]
fn a_program_left_running_holds_up_nothing() {
    let folder = Folder::new();
    let Some(mut shell) = shell(&folder) else { return };
    let start = "[void][Diagnostics.Process]::Start([Diagnostics.ProcessStartInfo]::new('/bin/sh', \
                 '-c \"for i in 1 2 3 4 5 6 7 8; do printf noise; sleep 1; done\"'))";
    assert_eq!(shell.run(&format!("{start}; 'started'")).unwrap().trim_end(), "started");
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(shell.run("'next'").unwrap().trim_end(), "next");
    let begun = Instant::now();
    assert_eq!(shell.run("exit"), None);
    assert!(begun.elapsed() < Duration::from_secs(4), "{:?}", begun.elapsed());
    assert_eq!(shell.run("'next'").unwrap().trim_end(), "next");
}

/// The bytes that are there, once so many came.
fn some(stream: &mut TcpStream, length: usize) -> Vec<u8> {
    let mut said = vec![0; length];
    stream.read_exact(&mut said).unwrap();
    said
}

/// Asks for frames, and reads the answer to that and no more.
fn with_frames(agent: &Agent, line: &str) -> TcpStream {
    let mut stream = agent.connect();
    stream.write_all(line.as_bytes()).unwrap();
    assert_eq!(some(&mut stream, 11), b"OK frames1\n");
    stream
}

/// The first bytes of a HELLO's frame, up to its version.
const HELLO_START: [u8; 10] = [21, 0, 0, 0, 1, 0, 0, 0, 0, 1];

#[test]
fn a_line_for_frames_is_told_from_a_script() {
    let folder = Folder::new();
    let token = folder.token();
    let asks = |script: &str| {
        let line = format!("{TOKEN} {script}\n");
        read_line(&mut line.as_bytes(), &token).unwrap().asks_for_frames()
    };
    assert!(asks("frames1") && asks("frames1\r"));
    for script in
        ["", "YQ==", "frames", "frames2", "frames12", "Frames1", " frames1", "frames1 ", "frames1\r\r"]
    {
        assert!(!asks(script), "{script:?}");
    }
    assert_eq!(read_line(&mut &b"wrong frames1\n"[..], &token), None);
    // What makes an agent that doesn't know the word close the connection.
    assert!(!"frames1".len().is_multiple_of(4));
}

#[test]
fn a_connection_goes_on_with_frames_beside_the_scripts() {
    let agent = Agent::start(HERE, LINE_TIME);
    let slow = agent.send(TOKEN, "slow");
    sleep(Duration::from_millis(100));
    let begun = Instant::now();
    let mut stream = with_frames(&agent, &format!("{TOKEN} frames1\r\n"));
    assert_eq!(some(&mut stream, 10), HELLO_START);
    assert!(begun.elapsed() < Duration::from_millis(500), "it waited for the script");
    assert_eq!(rest(slow), "slow");
    // It takes none of the places of those who still have to say what they want.
    let silent: Vec<TcpStream> = (0..MOST_WAITING + 1).map(|_| agent.connect()).collect();
    sleep(Duration::from_millis(200));
    drop(silent);
    assert_eq!(agent.ask(TOKEN, "a"), "a");
    stream.shutdown(Shutdown::Write).unwrap();
    assert_eq!(some(&mut stream, 20).len(), 20, "the rest of the HELLO");
    assert_eq!(stream.read(&mut [0; 10]).unwrap(), 0);
}

#[test]
fn frames_need_the_token_in_force() {
    let agent = Agent::start(HERE, LINE_TIME);
    let ask = |token: &str| {
        let mut stream = agent.connect();
        writeln!(stream, "{token} frames1").unwrap();
        rest(stream)
    };
    assert_eq!(ask("wrong"), "");
    assert_eq!(agent.ask(TOKEN, "new token"), "changed");
    assert_eq!(ask(TOKEN), "");
    with_frames(&agent, "new frames1\n");
}

/// Longer than a line's time, as a command may run silently for hours.
#[test]
fn a_connection_with_frames_has_no_end_of_its_own_and_keeps_the_agent() {
    let agent = Agent::start(HERE, Duration::from_millis(300));
    let mut stream = with_frames(&agent, &format!("{TOKEN} frames1\n"));
    some(&mut stream, 30);
    agent.is_other.store(true, Ordering::Relaxed);
    sleep(Duration::from_millis(1500));
    assert!(!agent.serving.is_finished(), "it gave way to another with a command running");
    assert_eq!(agent.ask(TOKEN, "a"), "a");
    drop(stream);
    assert_eq!(agent.serving.join().unwrap(), End::Changed);
}

fn sealed_handshake(stream: &mut TcpStream, token: &str) -> Result<HostSession, LinkError> {
    let h = next_nonce().unwrap();
    let line1 = format_host_hello(&h).unwrap();
    stream.write_all(line1.as_bytes()).map_err(LinkError::Io)?;
    let line2 = match read_guest_hello(stream) {
        Ok(line) => line,
        Err(guesthouse_agent_link_core::ReadHelloError::EmptyClose) => return Err(LinkError::UnexpectedEof),
        Err(guesthouse_agent_link_core::ReadHelloError::Other(err)) => return Err(err),
    };
    HostSession::verify(token.as_bytes(), &h, &line2)
}

fn sealed_ask(agent: &Agent, token: &str, script: &str) -> Result<Answer, LinkError> {
    let mut stream = agent.connect();
    let session = sealed_handshake(&mut stream, token)?;
    let opener = session.send_run(&mut stream, script.as_bytes())?;
    opener.open_answer(&mut stream)
}

#[test]
fn read_first_recognizes_sealed_opening_and_rejects_trailing_bytes() {
    let folder = Folder::new();
    let token = folder.token();
    let line = format!("gh-agent-2 {TOKEN}\n");
    assert!(
        matches!(read_first(&mut line.as_bytes(), &token, Accepted::Any), Some(First::Sealed(got)) if got == line.as_bytes())
    );
    assert!(matches!(
        read_first(&mut Slow(line.as_bytes()), &token, Accepted::Any),
        Some(First::Sealed(got)) if got == line.as_bytes()
    ));
    assert!(matches!(
        read_first(&mut Slow(line.as_bytes()), &token, Accepted::SealedOnly),
        Some(First::Sealed(got)) if got == line.as_bytes()
    ));
    let with_extra = format!("{line}extra");
    assert!(
        read_first(&mut with_extra.as_bytes(), &token, Accepted::Any).is_none(),
        "bytes after line 1 end are rejected"
    );
    let too_long = format!("gh-agent-2 {}\n", "a".repeat(200));
    assert!(read_first(&mut too_long.as_bytes(), &token, Accepted::Any).is_none());

    // SealedOnly rejects legacy lines immediately without accepting them.
    let legacy = format!("{TOKEN} YQ==\n");
    assert!(read_first(&mut legacy.as_bytes(), &token, Accepted::SealedOnly).is_none());
    assert!(read_first(&mut Slow(legacy.as_bytes()), &token, Accepted::SealedOnly).is_none());
    assert!(read_first(&mut b"gh-agent-2\n".as_slice(), &token, Accepted::SealedOnly).is_none());
}

#[test]
fn sealed_requests_answer_truncate_and_refuse_wrong_tokens() {
    let agent = Agent::start(HERE, LINE_TIME);

    // UTF-8 request and answer, plus a multi-MiB script.
    match sealed_ask(&agent, TOKEN, "é ✓").unwrap() {
        Answer::Said(bytes) => assert_eq!(String::from_utf8(bytes).unwrap(), "é ✓"),
        Answer::Failed => panic!("expected said"),
    }
    let long = "ü".repeat(2 << 20);
    match sealed_ask(&agent, TOKEN, &long).unwrap() {
        Answer::Said(bytes) => assert_eq!(String::from_utf8(bytes).unwrap(), long),
        Answer::Failed => panic!("expected said"),
    }

    // Empty output is `said 0`, whereas PowerShell exiting is `failed 0`.
    match sealed_ask(&agent, TOKEN, "empty").unwrap() {
        Answer::Said(bytes) => assert!(bytes.is_empty()),
        Answer::Failed => panic!("empty output must be said 0, not failed"),
    }
    assert!(matches!(sealed_ask(&agent, TOKEN, "exit").unwrap(), Answer::Failed));

    // Wrong token is caught at line 2 proof verification.
    let wrong = TOKEN.replace('f', "e");
    assert!(matches!(sealed_ask(&agent, &wrong, "'up'"), Err(LinkError::BadProof)));

    // Truncation at 4 MiB happens on a UTF-8 character boundary.
    match sealed_ask(&agent, TOKEN, "over 4m utf8").unwrap() {
        Answer::Said(bytes) => {
            assert_eq!(bytes.len(), MAX_ANSWER_BYTES - 1, "must not cut through 2-byte char");
            let text = String::from_utf8(bytes).expect("truncated answer must be valid UTF-8");
            assert!(text.starts_with("aé") && text.ends_with('é'));
        }
        Answer::Failed => panic!("expected truncated said"),
    }

    // Trailing bytes after line 1 or CRLF close silently without line 2.
    let mut stream = agent.connect();
    stream.write_all(format!("gh-agent-2 {TOKEN}\nmore").as_bytes()).unwrap();
    assert_closed_empty(stream, "trailing bytes after line 1 must close silently");
    let mut stream = agent.connect();
    stream.write_all(format!("gh-agent-2 {TOKEN}\r\n").as_bytes()).unwrap();
    assert_closed_empty(stream, "CRLF line 1 must close silently");

    // Short token (< 32 bytes) or missing nonce closes sealed connections.
    let short_agent = Agent::start_with(HERE, LINE_TIME, "short", next_nonce);
    assert!(matches!(sealed_ask(&short_agent, TOKEN, "a"), Err(LinkError::UnexpectedEof)));
    assert_eq!(short_agent.ask("short", "a"), "a", "legacy still works with short token");

    let no_rng = Agent::start_with(HERE, LINE_TIME, TOKEN, no_nonce);
    assert!(matches!(sealed_ask(&no_rng, TOKEN, "a"), Err(LinkError::UnexpectedEof)));
}

#[test]
fn sealed_token_rotation_matches_legacy_semantics() {
    let agent = Agent::start(HERE, LINE_TIME);

    let send_queued = |script: &str| {
        let mut stream = agent.connect();
        let session = sealed_handshake(&mut stream, TOKEN).unwrap();
        let opener = session.send_run(&mut stream, script.as_bytes()).unwrap();
        (stream, opener)
    };

    let (mut slow_s, slow_o) = send_queued("slow");
    sleep(Duration::from_millis(100));
    let (mut change_s, change_o) = send_queued("new token v2");
    sleep(Duration::from_millis(100));
    let (mut late_s, late_o) = send_queued("late");

    match slow_o.open_answer(&mut slow_s).unwrap() {
        Answer::Said(b) => assert_eq!(b, b"slow"),
        Answer::Failed => panic!("slow should succeed"),
    }
    match change_o.open_answer(&mut change_s).unwrap() {
        Answer::Said(b) => assert_eq!(b, b"changed"),
        Answer::Failed => panic!("change answer must be sealed with the old token"),
    }
    assert!(
        matches!(late_o.open_answer(&mut late_s).unwrap(), Answer::Failed),
        "queued request authenticated under the old token must fail after rotation"
    );

    match sealed_ask(&agent, TOKEN_V2_NEW, "a").unwrap() {
        Answer::Said(b) => assert_eq!(b, b"a"),
        Answer::Failed => panic!("new token must work immediately"),
    }
    assert!(matches!(sealed_ask(&agent, TOKEN, "a"), Err(LinkError::BadProof)));

    fs::remove_file(agent.folder.0.join("token.txt")).unwrap();
    match sealed_ask(&agent, TOKEN_V2_NEW, "a").unwrap() {
        Answer::Said(b) => assert_eq!(b, b"a"),
        Answer::Failed => panic!("last token stays in force if file is gone"),
    }
}

#[test]
fn sealed_head_with_48_mib_and_bad_mac_closes_immediately_without_reading_body() {
    let agent = Agent::start(HERE, LINE_TIME);
    let mut stream = agent.connect();
    let _session = sealed_handshake(&mut stream, TOKEN).unwrap();
    let bad_mac = "0".repeat(64);
    let head = format!("{WORD_RUN} {MAX_SCRIPT_BYTES} {bad_mac}\n");
    stream.write_all(head.as_bytes()).unwrap();

    // Do NOT send any body bytes and do NOT shut down writes; the guest must reject the header
    // immediately and close the socket well before LINE_TIME.
    let begun = Instant::now();
    let mut buf = [0u8; 16];
    let read = stream.read(&mut buf);
    assert!(
        begun.elapsed() < Duration::from_secs(2),
        "guest waited instead of rejecting at header: {:?}",
        begun.elapsed()
    );
    assert!(matches!(read, Ok(0) | Err(_)), "expected immediate close, got {read:?}");
}

#[test]
fn sealed_trickling_in_every_stage_ends_at_line_time() {
    let line_time = Duration::from_millis(400);
    let agent = Agent::start(HERE, line_time);

    // Stage 1: trickling line 1.
    let mut s1 = agent.connect();
    let begun = Instant::now();
    let mut w1 = s1.try_clone().unwrap();
    let t1 = spawn(move || {
        for byte in b"gh-agent-2 0123456789abcdef0123456789abcdef\n" {
            if w1.write_all(&[*byte]).is_err() {
                break;
            }
            sleep(Duration::from_millis(80));
        }
    });
    let mut out = Vec::new();
    let _ = s1.read_to_end(&mut out);
    assert!(out.is_empty() && begun.elapsed() < Duration::from_secs(3), "stage 1: {:?}", begun.elapsed());
    t1.join().unwrap();

    // Stage 2: trickling frame header after line 2.
    let mut s2 = agent.connect();
    let _session = sealed_handshake(&mut s2, TOKEN).unwrap();
    let begun = Instant::now();
    let mut w2 = s2.try_clone().unwrap();
    let t2 = spawn(move || {
        while begun.elapsed() < Duration::from_secs(4) && w2.write_all(b"r").is_ok() {
            sleep(Duration::from_millis(60));
        }
    });
    let mut out = Vec::new();
    let _ = s2.read_to_end(&mut out);
    assert!(out.is_empty() && begun.elapsed() < Duration::from_secs(3), "stage 2: {:?}", begun.elapsed());
    t2.join().unwrap();

    // Stage 3: valid head sent, then trickling body bytes.
    let mut s3 = agent.connect();
    let session = sealed_handshake(&mut s3, TOKEN).unwrap();
    let mut wire = Vec::new();
    let _opener = session.send_run(&mut wire, &[b'z'; 200]).unwrap();
    let head_end = wire.iter().position(|&b| b == b'\n').unwrap() + 1;
    s3.write_all(&wire[..head_end]).unwrap();
    let rest_wire = wire[head_end..].to_vec();
    let begun = Instant::now();
    let mut w3 = s3.try_clone().unwrap();
    let t3 = spawn(move || {
        for &byte in &rest_wire {
            if w3.write_all(&[byte]).is_err() || begun.elapsed() >= Duration::from_secs(4) {
                break;
            }
            sleep(Duration::from_millis(60));
        }
    });
    let mut out = Vec::new();
    let _ = s3.read_to_end(&mut out);
    assert!(out.is_empty() && begun.elapsed() < Duration::from_secs(3), "stage 3: {:?}", begun.elapsed());
    t3.join().unwrap();
}

#[test]
fn silent_callers_do_not_evict_a_sealed_caller_after_valid_head() {
    let agent = Agent::start(HERE, LINE_TIME);
    let mut stream = agent.connect();
    let session = sealed_handshake(&mut stream, TOKEN).unwrap();
    let script = "after-valid-head-".repeat(10);
    let mut wire = Vec::new();
    let opener = session.send_run(&mut wire, script.as_bytes()).unwrap();
    let head_end = wire.iter().position(|&b| b == b'\n').unwrap() + 1;

    // Send only the authenticated header and give the guest a moment to promote the caller.
    stream.write_all(&wire[..head_end]).unwrap();
    sleep(Duration::from_millis(150));

    // Flood all waiting slots with silent callers; they must not evict our verified upload,
    // and marking the program as changed must not stop the agent mid-receive.
    let _silent: Vec<TcpStream> = (0..MOST_WAITING + 2).map(|_| agent.connect()).collect();
    agent.is_other.store(true, Ordering::Relaxed);
    sleep(Duration::from_millis(200));
    assert!(!agent.serving.is_finished(), "agent must not exit while receiving a verified request");

    // Now finish sending the body and tag; the request must still succeed.
    stream.write_all(&wire[head_end..]).unwrap();
    match opener.open_answer(&mut stream).unwrap() {
        Answer::Said(bytes) => assert_eq!(String::from_utf8(bytes).unwrap(), script),
        Answer::Failed => panic!("verified upload should have completed"),
    }
}

#[test]
fn sealed_entry_serves_sealed_requests_and_refuses_legacy() {
    let folder = Folder::new();
    let token = folder.token();
    let tcp = TcpListener::bind((HERE, 0)).unwrap();
    let door = Door::open(tcp, HERE, token, LINE_TIME, next_nonce).unwrap();
    let entry = door.sealed_entry();

    // Second listener stands in for the Hyper-V socket feeding into `Door::sealed_entry`.
    let second = TcpListener::bind((HERE, 0)).unwrap();
    let second_addr = second.local_addr().unwrap();
    let feeder = spawn(move || {
        for stream in second.incoming().flatten() {
            if entry.is_closed() {
                break;
            }
            entry.accept(stream);
        }
    });

    let is_other = Arc::new(AtomicBool::new(false));
    let other = Arc::clone(&is_other);
    let serving = spawn(move || {
        door.serve(
            |script| Some(format!("hv:{script}")),
            || if other.load(Ordering::Relaxed) { Way::Now } else { Way::Stay },
            || true,
        )
    });

    // 1. Sealed request through the second entry succeeds.
    let mut stream = TcpStream::connect(second_addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let session = sealed_handshake(&mut stream, TOKEN).unwrap();
    let opener = session.send_run(&mut stream, "é ok".as_bytes()).unwrap();
    match opener.open_answer(&mut stream).unwrap() {
        Answer::Said(bytes) => assert_eq!(String::from_utf8(bytes).unwrap(), "hv:é ok"),
        Answer::Failed => panic!("sealed request via second entry must succeed"),
    }

    // 2. Legacy request with the valid token through the second entry is rejected immediately.
    let mut legacy = TcpStream::connect(second_addr).unwrap();
    legacy.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    writeln!(legacy, "{TOKEN} {}", base64_encode(b"'up'")).unwrap();
    assert_closed_empty(legacy, "second entry must never accept legacy lines");

    is_other.store(true, Ordering::Relaxed);
    assert_eq!(serving.join().unwrap(), End::Changed);
    let _ = TcpStream::connect(second_addr);
    feeder.join().unwrap();
}

#[test]
fn hvsock_service_guid_and_parent_peer_filter_match_spec() {
    assert_eq!(SERVICE_PORT, 8765);
    assert_eq!(
        SERVICE_GUID,
        HvGuid {
            data1: 0x0000_223d,
            data2: 0xfacb,
            data3: 0x11e6,
            data4: [0xbd, 0x58, 0x64, 0x00, 0x6a, 0x79, 0x86, 0xd3],
        }
    );
    assert_eq!(port_service(8765), SERVICE_GUID);

    let full = size_of::<SockaddrHv>() as i32;
    let parent =
        SockaddrHv { family: AF_HYPERV, reserved: 0, vm_id: HV_GUID_PARENT, service_id: SERVICE_GUID };
    assert!(is_parent_peer(&parent, full));
    assert!(!is_parent_peer(&parent, full - 1), "truncated address must be rejected");

    let wrong_family = SockaddrHv { family: 2, ..parent };
    assert!(!is_parent_peer(&wrong_family, full));

    let zero_peer = SockaddrHv { vm_id: HV_GUID_ZERO, ..parent };
    assert!(!is_parent_peer(&zero_peer, full));

    // HV_GUID_LOOPBACK = e0e16197-dd56-4a10-9195-5ee7a155a838
    let loopback_guid = HvGuid {
        data1: 0xe0e1_6197,
        data2: 0xdd56,
        data3: 0x4a10,
        data4: [0x91, 0x95, 0x5e, 0xe7, 0xa1, 0x55, 0xa8, 0x38],
    };
    let loopback_peer = SockaddrHv { vm_id: loopback_guid, ..parent };
    assert!(!is_parent_peer(&loopback_peer, full), "local loopback peer must be rejected");
}

#[test]
fn wait_agent_v2_timeout_bounds_reject_overflow_and_excessive_values() {
    let parse_wait =
        |words: &[&str]| WaitOptions::parse(&words.iter().map(|&word| word.to_owned()).collect::<Vec<_>>());
    assert_eq!(parse_wait(&[]).unwrap().timeout, Duration::from_secs(DEFAULT_WAIT_AGENT_V2_SECS));
    assert_eq!(parse_wait(&["--timeout", "0"]).unwrap().timeout, Duration::ZERO);
    assert_eq!(
        parse_wait(&["--timeout", &MAX_WAIT_AGENT_V2_SECS.to_string()]).unwrap().timeout,
        Duration::from_secs(MAX_WAIT_AGENT_V2_SECS)
    );
    for bad in ["18446744073709551615", &(MAX_WAIT_AGENT_V2_SECS + 1).to_string(), "-1", "not-a-number"] {
        assert!(parse_wait(&["--timeout", bad]).is_err(), "must reject --timeout {bad}");
    }
}
