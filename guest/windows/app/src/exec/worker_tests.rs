//! The worker with real programs, over a real pipe whose other end is the test. Only on Windows.
//!
//! The programs are this test's own file, which plays one if a variable says so. Who the agent takes for
//! a worker isn't tested here, as only SYSTEM can start one in a user's session.

use super::*;
use crate::broker::lines::Source;
use crate::broker::link::Wire;
use crate::broker::windows::pipe::Pipe;
use crate::broker::windows::sys::{Event, Owned};
use crate::broker::windows::who::Token;
use crate::exec::command::pipe_name;
use crate::exec::copy::temporary_name;
use crate::exec::frames::folder_number;
use crate::exec::frames::window_frame;
use crate::exec::handover::{give_folder, take_folder};
use crate::exec::place::tests::Scratch;
use crate::viewer::windows::nonce;
use guesthouse_guest_exec::{
    CpOpen, CpPutOpen, CpResultPayload, Frame, INITIAL_CREDIT, MAX_PAYLOAD_LEN, encode_frame,
};
use std::io::{Read, Write};
use std::os::windows::io::OwnedHandle;
use windows_sys::Win32::Security::TOKEN_QUERY;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const PLAYS: &str = "GUESTHOUSE_EXEC_TEST";
/// Nothing here takes this long unless it hangs, and nothing that is ended comes this far.
const LONG: Duration = Duration::from_secs(60);
const CRASH: i32 = 0xC000_0005_u32 as i32;

/// Not a test: what the programs of the tests below do.
#[test]
fn plays_a_program() {
    let Ok(part) = std::env::var(PLAYS) else { return };
    match part.as_str() {
        "say" => {
            let mut input = Vec::new();
            std::io::stdin().read_to_end(&mut input).unwrap();
            let words: Vec<_> = std::env::args().skip_while(|word| word != "--").skip(1).collect();
            let folder = std::env::current_dir().unwrap();
            print!("<{}|{:?}|{}>", input.len(), words, folder.display());
            eprint!("<to stderr>");
            finish(3);
        }
        // Tells what it read by its length and by a sum in which every place counts.
        "stdin" => {
            let mut input = Vec::new();
            std::io::stdin().read_to_end(&mut input).unwrap();
            print!("<{}|{}>", input.len(), sum(&input));
            finish(4);
        }
        // Reads a little, and ends with the rest still on its way.
        "stdin-little" => {
            std::io::stdin().read_exact(&mut [0; 3]).unwrap();
            print!("<enough>");
            finish(5);
        }
        "crash" => finish(CRASH),
        "sleep" => {
            print!("<asleep>");
            std::io::stdout().flush().unwrap();
            thread::sleep(LONG);
        }
        "leave" => {
            let mut left = std::process::Command::new(std::env::current_exe().unwrap());
            #[expect(clippy::zombie_processes, reason = "the worker's job ends this left-behind child")]
            let _left = left.args(play_words()).env(PLAYS, "sleep").spawn().unwrap();
            finish(0);
        }
        "flood" => {
            let piece = [b'x'; 10_000];
            (0..100).for_each(|_| std::io::stdout().write_all(&piece).unwrap());
            finish(0);
        }
        part => panic!("there is no part {part}"),
    }
}

fn sum(bytes: &[u8]) -> u32 {
    bytes.iter().fold(7, |sum: u32, byte| sum.wrapping_mul(31).wrapping_add(u32::from(*byte)))
}

fn finish(code: i32) -> ! {
    std::io::stdout().flush().unwrap();
    std::process::exit(code)
}

fn play_words() -> Vec<String> {
    ["--exact", "exec::worker::tests::plays_a_program", "--nocapture"].map(str::to_owned).to_vec()
}

fn play(part: &str) -> ExecOpen {
    ExecOpen {
        command: std::env::current_exe().unwrap().to_str().unwrap().to_owned(),
        args: play_words(),
        cwd: None,
        env: vec![(PLAYS.to_owned(), part.to_owned())],
        admin: false,
        unprivileged: false,
        desktop: false,
        stdin: false,
        timeout_ms: None,
        lens: None,
    }
}

fn own_account() -> String {
    let mut token = std::ptr::null_mut();
    // SAFETY: the token is written during the call, and is taken over at once.
    assert_ne!(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }, 0);
    Token::from_owned(Owned::new(token).unwrap()).account().unwrap()
}

/// The agent's end, and a worker at the other one.
struct Agent {
    pipe: Pipe,
    frames: Frames,
    /// Of the file that the worker writes, once it gave it.
    folder: Option<OwnedHandle>,
    working: thread::JoinHandle<Option<()>>,
}

#[derive(Default)]
struct Said {
    stdout: String,
    stderr: String,
    result: ExecResultPayload,
}

impl Agent {
    fn new(open: &ExecOpen) -> Self {
        Self::with(&OpenKind::Exec(open.clone()))
    }

    fn with(open: &OpenKind) -> Self {
        let temporary = temporary_name(&nonce().unwrap());
        Self::asking(&match open.clone() {
            OpenKind::CpPut(open) => Asked::Put { open, temporary },
            open => Asked::Open(open),
        })
    }

    fn asking(asked: &Asked) -> Self {
        Self::asking_with(INITIAL_CREDIT, asked)
    }

    fn asking_with(window: u32, asked: &Asked) -> Self {
        let (name, account) = (pipe_name(&nonce().unwrap()), own_account());
        let pipe = Pipe::create_only(&name, &format!("O:{account}D:P(A;;GA;;;{account})")).unwrap();
        let working = thread::spawn(move || {
            work(Arc::new(SessionPipe::open(&format!(r"\\.\pipe\{name}"), &account).unwrap()))
        });
        assert!(pipe.wait_for_client(&Event::new().unwrap()).unwrap());
        let mut agent = Self { pipe, frames: Frames::new(), folder: None, working };
        assert_eq!(agent.next().kind, FrameType::Hello);
        for (kind, payload) in window_frame(window).into_iter().chain(asked.frames().unwrap()) {
            agent.send(kind, &payload);
        }
        agent
    }

    fn send(&self, kind: FrameType, payload: &[u8]) {
        let bytes = encode_frame(kind, STREAM, payload).unwrap();
        let mut left = &bytes[..];
        while !left.is_empty() {
            left = &left[self.pipe.write(left, Instant::now() + LONG).unwrap()..];
        }
    }

    /// The worker's next frame, whatever it is.
    fn hear(&mut self) -> Frame {
        let until = Some(Instant::now() + LONG);
        self.frames.next(|buffer| self.pipe.read(buffer, until)).unwrap().expect("the worker goes on")
    }

    /// The next one, after the folder was taken if the worker gave that.
    fn next(&mut self) -> Frame {
        let frame = self.hear();
        if frame.kind != FrameType::Open {
            return frame;
        }
        assert!(self.folder.is_none(), "there is one folder");
        self.folder = Some(taken(&frame));
        self.send(FrameType::Open, &[]);
        self.hear()
    }

    /// Reads until the program said this.
    fn wait_for(&mut self, text: &str) {
        let mut said = String::new();
        while !said.contains(text) {
            let frame = self.next();
            assert_eq!(frame.kind, FrameType::Stdout);
            said.push_str(&String::from_utf8(frame.payload).unwrap());
        }
    }

    /// Reads to the RESULT of a copy: the bytes that came, those there was credit for, and how it ended.
    fn finish_copy(mut self) -> (Vec<u8>, usize, CpResultPayload) {
        let (mut file, mut credit) = (Vec::new(), 0);
        loop {
            let Frame { kind, payload, .. } = self.next();
            match kind {
                FrameType::Data => {
                    assert!(!payload.is_empty(), "the file's end is the agent's to say");
                    self.send(FrameType::Credit, &CreditPayload(payload.len() as u32).encode());
                    file.extend(payload);
                }
                FrameType::Credit => credit += CreditPayload::decode(&payload).unwrap().0 as usize,
                FrameType::Result => {
                    let ResultPayload::Cp(result) = ResultPayload::decode(&payload).unwrap() else {
                        panic!("it is a copy's");
                    };
                    assert_eq!(self.working.join().unwrap(), Some(()));
                    return (file, credit, result);
                }
                kind => panic!("a copy's worker says no {kind:?}"),
            }
        }
    }

    /// Sends all of it as the credit for it comes, and the end. Gives what the program said until then.
    fn send_stdin(&mut self, input: &[u8]) -> String {
        let (mut credit, mut left, mut said) = (INITIAL_CREDIT as usize, input, String::new());
        while !left.is_empty() {
            let length = MAX_PAYLOAD_LEN.min(credit).min(left.len());
            if length > 0 {
                self.send(FrameType::Data, &left[..length]);
                (credit, left) = (credit - length, &left[length..]);
                continue;
            }
            let Frame { kind, payload, .. } = self.next();
            if kind == FrameType::Credit {
                credit += CreditPayload::decode(&payload).unwrap().0 as usize;
                assert!(credit <= INITIAL_CREDIT as usize, "more credit than was used");
            } else {
                assert_eq!(kind, FrameType::Stdout);
                said.push_str(std::str::from_utf8(&payload).unwrap());
            }
        }
        self.send(FrameType::Data, &[]);
        said
    }

    /// Reads to the RESULT, and gives credit for what comes.
    fn finish(mut self) -> Said {
        let mut said = Said::default();
        loop {
            let Frame { kind, payload, .. } = self.next();
            let output = match kind {
                FrameType::Stdout => &mut said.stdout,
                FrameType::Stderr => &mut said.stderr,
                // Only one that has an input says a CREDIT.
                FrameType::Data | FrameType::Credit => continue,
                FrameType::Result => {
                    let ResultPayload::Exec(result) = ResultPayload::decode(&payload).unwrap() else {
                        panic!("it is a command's");
                    };
                    said.result = result;
                    assert_eq!(self.working.join().unwrap(), Some(()));
                    return said;
                }
                kind => panic!("a worker says no {kind:?}"),
            };
            output.push_str(std::str::from_utf8(&payload).unwrap());
            self.send(FrameType::Credit, &CreditPayload(payload.len() as u32).encode());
        }
    }
}

/// The folder that the worker, which is of this process, gave.
fn taken(frame: &Frame) -> OwnedHandle {
    // SAFETY: it is this process's stand-in for itself.
    unsafe { take_folder(GetCurrentProcess(), folder_number(&frame.payload).unwrap()) }.unwrap()
}

/// Asks another worker to remove the file of that name from the folder, and gives its word on that.
fn clear(folder: &OwnedHandle, temporary: &str) -> CpResultPayload {
    // SAFETY: as above.
    let folder = unsafe { give_folder(folder, GetCurrentProcess()) }.unwrap();
    Agent::asking(&Asked::Clear { temporary: temporary.to_owned(), folder }).finish_copy().2
}

fn run(open: &ExecOpen) -> Said {
    Agent::new(open).finish()
}

#[test]
fn a_program_gets_its_words_and_folder_and_no_input() {
    let folder = std::env::temp_dir().canonicalize().unwrap();
    let folder = folder.to_str().unwrap().trim_start_matches(r"\\?\");
    let mut open = play("say");
    open.args.extend(["--", "", "a b", r#"c:\"d\"#, "%PATH%"].map(str::to_owned));
    open.cwd = Some(folder.to_owned());
    let said = run(&open);
    let words = ["", "a b", r#"c:\"d\"#, "%PATH%"];
    assert!(said.stdout.contains(&format!("<0|{words:?}|{folder}>")), "{}", said.stdout);
    assert!(said.stderr.contains("<to stderr>"), "{}", said.stderr);
    assert_eq!((said.result.exit_code, said.result.error), (Some(3), None), "{:?}", said.result);
    assert!(!said.result.killed_children, "a console's own process counts for nothing");
}

fn play_with_stdin(part: &str) -> ExecOpen {
    ExecOpen { stdin: true, ..play(part) }
}

#[test]
fn a_program_reads_its_input_as_it_was_and_then_its_end() {
    let long: Vec<u8> = (0..1_000_003_u32).map(|number| (number % 251) as u8).collect();
    for input in [&long[..], b"\0\r\n\x1a\xff", b""] {
        let mut agent = Agent::new(&play_with_stdin("stdin"));
        let before = agent.send_stdin(input);
        let said = agent.finish();
        let all = before + &said.stdout;
        assert!(all.contains(&format!("<{}|{}>", input.len(), sum(input))), "{all}");
        assert_eq!((said.result.exit_code, said.result.error), (Some(4), None), "{:?}", said.result);
    }
}

#[test]
fn a_program_that_ends_before_its_input_does_holds_up_nothing() {
    let begun = Instant::now();
    let agent = Agent::new(&play_with_stdin("stdin-little"));
    // All that there is credit for, and no end.
    for _ in 0..INITIAL_CREDIT as usize / MAX_PAYLOAD_LEN {
        agent.send(FrameType::Data, &[b'x'; MAX_PAYLOAD_LEN]);
    }
    let said = agent.finish();
    assert!(said.stdout.contains("<enough>"), "{}", said.stdout);
    assert_eq!((said.result.exit_code, said.result.error), (Some(5), None), "{:?}", said.result);
    assert!(begun.elapsed() < LONG / 2);
}

#[test]
fn a_program_that_never_reads_its_input_can_be_cancelled() {
    let agent = Agent::new(&play_with_stdin("sleep"));
    for _ in 0..INITIAL_CREDIT as usize / MAX_PAYLOAD_LEN {
        agent.send(FrameType::Data, &[b'x'; MAX_PAYLOAD_LEN]);
    }
    agent.send(FrameType::Cancel, &[]);
    // It ends whether or not the program came as far as to say something.
    let result = agent.finish().result;
    assert_eq!(result.error, Some(ExecError::Cancelled), "{result:?}");
}

#[test]
fn an_input_for_a_program_that_doesnt_start_is_nothing() {
    let agent = Agent::new(&ExecOpen {
        command: "guesthouse-no-such-program".to_owned(),
        ..play_with_stdin("stdin")
    });
    let result = agent.finish().result;
    assert_eq!((result.exit_code, result.error), (None, Some(ExecError::StartFailed)));
}

#[test]
fn a_worker_whose_command_has_no_input_takes_none() {
    let mut agent = Agent::new(&play("sleep"));
    agent.wait_for("<asleep>");
    agent.send(FrameType::Data, b"not asked for");
    assert_eq!(agent.working.join().unwrap(), None);
}

/// Its console's own process is on its way out by then, and is nothing that it left.
#[test]
fn a_program_that_starts_nothing_and_ends_at_once_left_nothing() {
    for _ in 0..20 {
        let result =
            run(&ExecOpen { command: "whoami.exe".to_owned(), args: Vec::new(), ..play("say") }).result;
        assert_eq!((result.exit_code, result.killed_children), (Some(0), false), "{result:?}");
    }
}

#[test]
fn a_crash_has_its_whole_code() {
    assert_eq!(run(&play("crash")).result.exit_code, Some(3_221_225_477));
}

#[test]
fn a_program_that_isnt_there_or_is_a_batch_file_doesnt_start() {
    for (command, why) in [
        ("guesthouse-no-such-program", "program not found"),
        ("build.cmd", "use cmd.exe /d /c npm test"),
        ("Build.BAT", "use cmd.exe /d /c npm test"),
    ] {
        let result = run(&ExecOpen { command: command.to_owned(), ..play("say") }).result;
        assert_eq!((result.exit_code, result.error), (None, Some(ExecError::StartFailed)));
        let message = result.message.as_ref().unwrap();
        assert!(message.contains(why) && !message.contains(command), "{result:?}");
    }
}

#[test]
fn time_that_is_up_ends_the_program_and_its_output_still_comes() {
    let open = ExecOpen { timeout_ms: Some(3000), ..play("sleep") };
    let said = run(&open);
    assert_eq!((said.result.exit_code, said.result.error), (None, Some(ExecError::Timeout)));
    assert!(said.stdout.contains("<asleep>"), "{}", said.stdout);
    assert!((3000..LONG.as_millis() as u64 / 2).contains(&said.result.duration_ms));
}

#[test]
fn a_cancel_ends_the_program() {
    let mut agent = Agent::new(&play("sleep"));
    agent.wait_for("<asleep>");
    agent.send(FrameType::Cancel, &[]);
    assert_eq!(agent.finish().result.error, Some(ExecError::Cancelled));
}

#[test]
fn what_a_program_leaves_running_ends_with_it() {
    let begun = Instant::now();
    let result = run(&play("leave")).result;
    assert_eq!((result.exit_code, result.error, result.killed_children), (Some(0), None, true));
    assert!(begun.elapsed() < LONG / 2);
}

#[test]
fn a_program_waits_for_credit_and_none_of_its_output_is_lost() {
    let mut agent = Agent::new(&play("flood"));
    let mut length = 0;
    while length < INITIAL_CREDIT as usize {
        let frame = agent.next();
        length += if frame.kind == FrameType::Stdout { frame.payload.len() } else { 0 };
    }
    assert_eq!(length, INITIAL_CREDIT as usize);
    agent.send(FrameType::Credit, &CreditPayload(INITIAL_CREDIT).encode());
    let said = agent.finish();
    // The test's own runner says a few words before.
    assert!((1_000_000..1_001_000).contains(&(length + said.stdout.len())));
    assert_eq!(said.result.exit_code, Some(0));
}

#[test]
fn an_agent_that_goes_ends_the_program() {
    let mut agent = Agent::new(&play("sleep"));
    agent.wait_for("<asleep>");
    let begun = Instant::now();
    let Agent { pipe, working, .. } = agent;
    pipe.close();
    drop(pipe);
    assert_eq!(working.join().unwrap(), None);
    assert!(begun.elapsed() < LONG / 2, "it waited for the program");
}

fn put_open(path: &str) -> OpenKind {
    OpenKind::CpPut(CpPutOpen { path: path.to_owned(), size_hint: None, mode: None, recursive: false })
}

#[test]
fn a_file_goes_in_and_comes_out_as_it_was() {
    let scratch = Scratch::new();
    let path = scratch.path("file");
    let bytes: Vec<u8> = (0..1_000_000_u32).map(|number| (number % 251) as u8).collect();
    let mut agent = Agent::with(&put_open(&path));
    let (mut credit, mut sent) = (INITIAL_CREDIT as usize, 0);
    while sent < bytes.len() {
        let length = MAX_PAYLOAD_LEN.min(credit).min(bytes.len() - sent);
        if length == 0 {
            let frame = agent.next();
            assert_eq!(frame.kind, FrameType::Credit);
            credit += CreditPayload::decode(&frame.payload).unwrap().0 as usize;
            continue;
        }
        agent.send(FrameType::Data, &bytes[sent..sent + length]);
        (credit, sent) = (credit - length, sent + length);
    }
    assert!(!std::fs::exists(&path).unwrap());
    agent.send(FrameType::Data, &[]);
    let (_, _, result) = agent.finish_copy();
    let copied = CpResultPayload { files: 1, bytes: 1_000_000, ..Default::default() };
    assert_eq!(result, copied);
    assert!(std::fs::read(&path).unwrap() == bytes);
    let get = OpenKind::CpGet(CpOpen { path: path.clone(), recursive: false });
    let (file, _, result) = Agent::with(&get).finish_copy();
    assert_eq!(result, copied);
    assert!(file == bytes);
    assert_eq!(scratch.names(), ["file"]);
}

#[test]
fn a_folder_goes_in_and_comes_out_as_it_was_and_replaces_nothing() {
    let scratch = Scratch::new();
    let (from, to) = (scratch.path("from"), scratch.path("to"));
    std::fs::create_dir_all(format!(r"{from}\a\empty")).unwrap();
    std::fs::write(format!(r"{from}\a\file"), "some text").unwrap();
    std::fs::write(format!(r"{from}\nothing"), "").unwrap();
    let get = |path: &str| OpenKind::CpGet(CpOpen { path: path.to_owned(), recursive: true });
    let (archive, _, copied) = Agent::with(&get(&from)).finish_copy();
    assert_eq!(copied, CpResultPayload { files: 2, bytes: 9, ..Default::default() });
    let put = |archive: &[u8]| {
        let open = CpPutOpen { path: to.clone(), size_hint: None, mode: None, recursive: true };
        let mut agent = Agent::with(&OpenKind::CpPut(open));
        // The worker's first word is where the folder is to be, or that there is no place for it.
        let first = agent.hear();
        if first.kind == FrameType::Result {
            assert_eq!(agent.working.join().unwrap(), Some(()));
            return match ResultPayload::decode(&first.payload).unwrap() {
                ResultPayload::Cp(result) => result,
                other => panic!("it is a copy's: {other:?}"),
            };
        }
        agent.folder = Some(taken(&first));
        agent.send(FrameType::Open, &[]);
        agent.send(FrameType::Data, archive);
        agent.send(FrameType::Data, &[]);
        agent.finish_copy().2
    };
    assert_eq!(put(&archive), copied);
    assert!(Agent::with(&get(&to)).finish_copy().0 == archive);
    let again = put(&archive);
    assert_eq!(again.error, Some(ExecError::StartFailed));
    assert!(again.message.unwrap().contains("already exists"));
    assert_eq!(scratch.names(), ["from", "to"]);
}

#[test]
fn a_worker_sends_no_more_than_the_window_it_was_told() {
    let scratch = Scratch::new();
    let path = scratch.path("file");
    std::fs::write(&path, vec![b'x'; 200_000]).unwrap();
    let asked = [
        Asked::Open(OpenKind::CpGet(CpOpen { path, recursive: false })),
        Asked::Open(OpenKind::Exec(play("flood"))),
    ];
    for (asked, whole) in asked.iter().zip([200_000, 1_000_000]) {
        let mut agent = Agent::asking_with(65_536, asked);
        let (mut came, mut given) = (0, 65_536);
        loop {
            let frame = agent.next();
            match frame.kind {
                FrameType::Result => break,
                FrameType::Data | FrameType::Stdout => came += frame.payload.len(),
                kind => panic!("it says no {kind:?} here"),
            }
            assert!(came <= given, "{came} bytes came for {given}");
            if came == given {
                given += 50_000;
                agent.send(FrameType::Credit, &CreditPayload(50_000).encode());
            }
        }
        assert!(came >= whole);
    }
}

#[test]
fn a_copy_that_is_cancelled_or_whose_agent_goes_leaves_the_old_file_and_nothing_else() {
    let scratch = Scratch::new();
    let path = scratch.path("file");
    std::fs::write(&path, "old").unwrap();
    for is_cancelled in [true, false] {
        let mut agent = Agent::with(&put_open(&path));
        agent.send(FrameType::Data, b"some of it");
        assert_eq!(agent.next().kind, FrameType::Credit);
        assert_eq!(scratch.names().len(), 2);
        if is_cancelled {
            agent.send(FrameType::Cancel, &[]);
            assert_eq!(agent.finish_copy().2.error, Some(ExecError::Cancelled));
        } else {
            let Agent { pipe, working, .. } = agent;
            pipe.close();
            drop(pipe);
            assert_eq!(working.join().unwrap(), None);
        }
        assert_eq!(scratch.names(), ["file"]);
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
    }
}

#[test]
fn another_worker_removes_the_unfinished_file_and_nothing_else() {
    let scratch = Scratch::new();
    let (path, name) = (scratch.path("file"), ".gh-cp-01.tmp");
    std::fs::write(&path, "old").unwrap();
    std::fs::write(scratch.path(name), "some of it").unwrap();
    let place = Place::find(&path, Side::Destination, None).unwrap();
    // The second time there is none, which is as good.
    for _ in 0..2 {
        assert_eq!(clear(place.folder(), name).error, None);
        assert_eq!(scratch.names(), ["file"]);
    }
    assert_eq!(std::fs::read(&path).unwrap(), b"old");
    let file = OwnedHandle::from(std::fs::File::open(&path).unwrap());
    assert_eq!(clear(&file, name).error, Some(ExecError::StartFailed));
}

#[test]
fn no_file_is_made_before_the_agent_has_its_folder_and_it_is_cleared_wherever_that_is() {
    let scratch = Scratch::new();
    std::fs::create_dir(scratch.path("dir")).unwrap();
    let count = |name: &str| std::fs::read_dir(scratch.path(name)).unwrap().count();
    let mut agent = Agent::with(&put_open(&scratch.path(r"dir\file")));
    agent.send(FrameType::Data, b"some of it");
    let frame = agent.hear();
    assert_eq!(frame.kind, FrameType::Open);
    let folder = taken(&frame);
    thread::sleep(Duration::from_millis(100));
    assert_eq!(count("dir"), 0);
    // It is told that it is over in place of that.
    agent.send(FrameType::Cancel, &[]);
    assert_eq!(agent.finish_copy().2.error, Some(ExecError::Cancelled));
    assert_eq!(count("dir"), 0);

    // As one that was ended in the wrong moment leaves it.
    let name = ".gh-cp-01.tmp";
    std::fs::write(scratch.path(&format!(r"dir\{name}")), "some of it").unwrap();
    std::fs::rename(scratch.path("dir"), scratch.path("dir_moved")).unwrap();
    std::fs::create_dir(scratch.path("dir")).unwrap();
    assert_eq!(clear(&folder, name).error, None);
    assert_eq!((count("dir_moved"), count("dir")), (0, 0));
}

#[test]
fn a_copy_that_is_refused_says_why_and_never_which() {
    let scratch = Scratch::new();
    for open in [
        OpenKind::CpGet(CpOpen { path: scratch.path("missing"), recursive: false }),
        put_open(&scratch.path("a:b")),
    ] {
        let result = Agent::with(&open).finish_copy().2;
        assert_eq!((result.error, result.files), (Some(ExecError::StartFailed), 0));
        assert!(!result.message.unwrap().contains("missing"));
    }
    assert!(scratch.names().is_empty());
}
