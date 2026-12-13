//! A start keeps the guest's tools as this app has them, and waits for the agent that comes of it.

use super::*;
use crate::actions::boot;
use crate::actions::tests::{machine, plain_task_context, with_vm_running};
use crate::agent::stand_in::ScriptedAgent;
use crate::testing::Scratch;
use crate::vm_host::stand_in::RecordingHost;
use std::sync::Arc;

/// Runs the step with the guest answering so, and says what the guest was asked and what the log says.
fn kept(scratch: &Scratch, answers: &[&str]) -> (Vec<String>, String) {
    let (asked, log, _) = kept_saying(scratch, answers);
    (asked, log)
}

/// The same, and whether the start is to say the tools are behind.
fn kept_saying(scratch: &Scratch, answers: &[&str]) -> (Vec<String>, String, bool) {
    let mut context = plain_task_context(scratch);
    scratch.write("program/guest/guest-tools.ps1", "keep the tools");
    for name in FILES {
        scratch.write(&format!("program/guest/{name}"), format!("the {name}"));
    }
    let agent = Arc::new(ScriptedAgent::answering(answers));
    context.agent = agent.clone();
    let vm = machine(&context);
    crate::agent::make_token(&context, &vm).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", vm);
    keep_guest_tools(&mut task);
    let asked = agent.requests.lock().unwrap().iter().map(|(_, _, script)| script.clone()).collect();
    (asked, fs::read_to_string(context.paths.log_file()).unwrap_or_default(), task.tools_behind)
}

#[test]
fn the_guest_is_sent_every_file_the_apps_version_and_the_script() {
    let scratch = Scratch::new();
    let (asked, log) = kept(&scratch, &["tools current (agent 4242)\r\n"]);
    assert_eq!(asked.len(), 1, "nothing to wait for: {asked:?}");
    let mut sent = String::from("$files = @{\n");
    for name in FILES {
        let data = base64_encode(format!("the {name}").as_bytes());
        sent += &format!("    '{name}' = [Convert]::FromBase64String('{data}')\n");
    }
    assert_eq!(asked[0], format!("{sent}}}\n$refresh = @{{\n}}\n$version = '{VERSION}'\nkeep the tools"));
    assert!(log.contains(": guest tools: tools current (agent 4242)"), "{log}");
}

const APP_SENT: &str = r"C:\ProgramData\Guesthouse\guesthouse-guest-app.exe.sent";

/// The window app is longer than one request of the agent's port may be. A guest without this one
/// gets it ahead of the script, a piece a request, and the script reads it from where it landed
/// and deletes it there.
#[test]
fn a_window_app_the_guest_lacks_goes_ahead_in_pieces() {
    let scratch = Scratch::new();
    let app: Vec<u8> = (0..(2 << 20) + 1000).map(|index| (index * 7 % 251) as u8).collect();
    scratch.write(&format!("program/guest/{WINDOW_APP}"), &app);
    let size = format!("size {}\r\n", app.len());
    let answers = ["\r\n", "piece written", "piece written", &size, "tools current (agent 1)"];
    let (asked, log) = kept(&scratch, &answers);
    assert_eq!(asked.len(), 5, "its hash, two pieces, the finish and the script");
    assert!(asked[0].contains("Get-FileHash") && asked[0].contains(WINDOW_APP), "{}", asked[0]);
    assert!(asked[1].contains(&format!("'{APP_SENT}.part'")) && asked[1].contains("SetLength(0)"));
    assert!(asked[2].contains(&format!("SetLength({})", 2 << 20)));
    assert!(asked[3].contains(&format!("-Destination '{APP_SENT}'")), "{}", asked[3]);
    let script = &asked[4];
    assert!(script.contains(&format!("    '{WINDOW_APP}' = [IO.File]::ReadAllBytes('{APP_SENT}')\n}}\n")));
    assert!(script.contains(&format!(
        "}}\nRemove-Item -LiteralPath '{APP_SENT}' -Force -ErrorAction SilentlyContinue\n$refresh"
    )));
    assert!(script.len() < 1 << 20, "the script carries none of the app: {} bytes", script.len());
    assert!(log.contains(": guest tools: tools current (agent 1)"), "{log}");
}

/// A guest that has this window app is sent none, and one the app did not reach keeps what it has
/// and gets the rest.
#[test]
fn a_window_app_is_left_out_where_the_guest_has_it_or_it_did_not_arrive() {
    let scratch = Scratch::new();
    scratch.write(&format!("program/guest/{WINDOW_APP}"), "the app");
    let hash: String = Sha256::digest(b"the app").iter().map(|byte| format!("{byte:02X}")).collect();
    let (asked, _) = kept(&scratch, &[&format!("{hash}\r\n"), "tools current (agent 1)"]);
    assert_eq!(asked.len(), 2, "its hash and the script");
    assert!(!asked[1].contains(WINDOW_APP) && !asked[1].contains("Remove-Item"), "{}", asked[1]);

    let (asked, log) = kept(&scratch, &["", "FAILED: the disk is full", "tools current (agent 1)"]);
    assert_eq!(asked.len(), 3, "its hash, the piece that failed and the script");
    assert!(!asked[2].contains(WINDOW_APP) && !asked[2].contains("Remove-Item"), "{}", asked[2]);
    assert!(log.contains("guest tools: the window app did not reach Windows"), "{log}");
}

/// The sign-in tasks' scripts go too, under their names in the guest's program folder, so a copy a
/// guest made before keeps writing where this app reads.
#[test]
fn the_sign_in_scripts_go_with_them() {
    let scratch = Scratch::new();
    scratch.write("program/guest/setmode.ps1", "set the mode");
    scratch.write("program/display-driver/take-over-display.ps1", "take over");
    let (asked, _) = kept(&scratch, &["tools current (agent 1)"]);
    let refresh = format!(
        "$refresh = @{{\n    'setmode.ps1' = [Convert]::FromBase64String('{}')\n    'idd\\take-over-display.ps1' = [Convert]::FromBase64String('{}')\n}}\n",
        base64_encode(b"set the mode"),
        base64_encode(b"take over")
    );
    assert!(asked[0].contains(&refresh), "{}", asked[0]);
}

/// A hand-over is waited for to its end, through whichever agent answers meanwhile, as the first
/// may be one the hand-over goes on to stop, and what it said last is logged. Once the service runs
/// the new program, the script goes again, for the session's helper to take the old tasks' place.
#[test]
fn a_hand_over_is_waited_for_to_its_end_and_its_word_logged() {
    let scratch = Scratch::new();
    let (asked, log, behind) = kept_saying(
        &scratch,
        &[
            "handing over (agent 100)",
            "handover running\r\n",
            "",
            "2026-12-03T18:00:00 handed over\r\n",
            "tools current; the session helper is new (agent 101)\r\n",
        ],
    );
    assert_eq!(asked.len(), 5, "{asked:?}");
    for script in &asked[1..4] {
        assert!(script.contains("guesthouse-handover") && script.contains("handover.log"), "{script}");
    }
    assert_eq!(asked[4], asked[0], "the same script again");
    assert!(log.contains("guest tools: handing over (agent 100)"), "{log}");
    assert!(log.contains("guest tools: hand-over: 2026-12-03T18:00:00 handed over"), "{log}");
    assert!(log.contains("guest tools: tools current; the session helper is new (agent 101)"), "{log}");
    assert!(!behind);
}

/// A hand-over that failed gave the service its program back, so the guest keeps the tools it had,
/// which the start says, and nothing is sent again.
#[test]
fn a_failed_hand_over_leaves_the_tools_behind() {
    let scratch = Scratch::new();
    let failed = "2026-12-03T18:00:00 FAILED: the new program's agent did not listen within 90 s; the service runs the program it had";
    let (asked, log, behind) = kept_saying(&scratch, &["handing over (agent 100)", failed]);
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(log.contains(&format!("guest tools: hand-over: {failed}")), "{log}");
    assert!(behind);
}

/// What the start is to say: tools the guest couldn't make, no answer, a hand-over that ended
/// without a word, or a second run that didn't finish the change. Tools that are this app's say
/// nothing.
#[test]
fn the_start_says_when_the_tools_are_behind() {
    for (answers, behind) in [
        (&["FAILED: the compiler said no (agent 7)"][..], true),
        (&[""], true),
        (&["handing over (agent 100)", "2026-12-03T18:00:00 handing over"], true),
        (&["handing over (agent 100)", "2026-12-03T18:00:00 handed over", "FAILED: no (agent 101)"], true),
        (&["handing over (agent 100)", "2026-12-03T18:00:00 handed over", "handing over (agent 101)"], true),
        (&["tools installed (agent 7)"], false),
        (&["tools current (agent 7)"], false),
        (&["agent updated (agent 7)", "8"], false),
    ] {
        let scratch = Scratch::new();
        let (_, log, said) = kept_saying(&scratch, answers);
        assert_eq!(said, behind, "{answers:?}: {log}");
    }
}

/// A hand-over that ended without writing its own word leaves the line written before it began last,
/// which isn't taken for a word of this one.
#[test]
fn a_hand_over_that_wrote_nothing_is_logged_so() {
    let scratch = Scratch::new();
    let (_, log) = kept(&scratch, &["handing over (agent 100)", "2026-12-03T18:00:00 handing over\r\n"]);
    assert!(log.contains("guest tools: hand-over: it ended without saying how it went"), "{log}");
}

/// One a start before began is waited for too, and one that doesn't end in time is logged.
#[test]
fn a_hand_over_that_does_not_end_is_logged() {
    let scratch = Scratch::new();
    let (asked, log, behind) = kept_saying(&scratch, &["handover running (agent 5)"]);
    let polls = HAND_OVER_WAIT.as_secs() / NEW_AGENT_POLL.as_secs();
    assert_eq!(asked.len() as u64, 1 + polls, "{}", asked.len());
    let said = format!("guest tools: no end of the hand-over within {} s", HAND_OVER_WAIT.as_secs());
    assert!(log.contains(&said), "{log}");
    assert!(behind);
}

/// A hand-over a start before began may end with a program older than this app's, so the run after
/// it starts one of its own, which is waited for as well before the start goes on, and then the run
/// that makes the change. A third isn't started.
#[test]
fn a_hand_over_after_one_from_before_is_waited_for_too() {
    let scratch = Scratch::new();
    let handed = "2026-12-03T18:00:00 handed over";
    let (asked, log, behind) = kept_saying(
        &scratch,
        &[
            "handover running (agent 5)",
            handed,
            "handing over (agent 6)",
            handed,
            "tools current; the session helper is new (agent 7)",
        ],
    );
    assert_eq!(asked.len(), 5, "{asked:?}");
    assert_eq!([&asked[2], &asked[4]], [&asked[0], &asked[0]], "the script again after each");
    assert!(log.contains("guest tools: tools current; the session helper is new (agent 7)"), "{log}");
    assert!(!behind);
    let scratch = Scratch::new();
    let (asked, _, behind) = kept_saying(
        &scratch,
        &[
            "handover running (agent 5)",
            handed,
            "handing over (agent 6)",
            handed,
            "handing over (agent 7)",
            handed,
        ],
    );
    assert_eq!(asked.len(), 6, "waited for, and nothing sent after: {asked:?}");
    assert!(behind);
}

/// The host waits for a hand-over as long as handover.ps1 can take, by its own waits.
#[test]
fn the_wait_for_a_hand_over_is_the_scripts_own() {
    let path = format!("{}/../../guest/windows/handover.ps1", env!("CARGO_MANIFEST_DIR"));
    let script = fs::read_to_string(path).unwrap();
    assert!(script.contains(&format!("[int]$AnswerSeconds = {HAND_OVER_ANSWER_SECONDS},")), "{script}");
    assert!(script.contains(&format!("[int]$UpSeconds = {HAND_OVER_UP_SECONDS}\n")), "{script}");
    assert!(HAND_OVER_WAIT.as_secs() > HAND_OVER_ANSWER_SECONDS + 2 * HAND_OVER_UP_SECONDS);
}

/// The service's agent ends itself to take a new agent, so the next answer must come from another.
#[test]
fn a_new_agent_is_waited_for_and_no_verdict_is_asked() {
    let scratch = Scratch::new();
    let (asked, log) = kept(&scratch, &["agent updated (agent 7)", "", "8"]);
    assert_eq!(asked[1..], ["$PID", "$PID"]);
    assert!(log.contains("guest tools: agent updated (agent 7)"), "{log}");
    assert!(!log.contains("hand-over"), "{log}");
}

/// No agent after it: the start goes on, the log says so, and the start says the tools are behind.
#[test]
fn an_agent_that_never_comes_back_is_logged() {
    let scratch = Scratch::new();
    let (asked, log, behind) = kept_saying(&scratch, &["agent updated (agent 7)"]);
    let polls = NEW_AGENT_WAIT.as_secs() / NEW_AGENT_POLL.as_secs();
    assert_eq!(asked.len() as u64, 1 + polls, "{}", asked.len());
    assert!(log.contains("guest tools: no agent answered within 150 s"), "{log}");
    assert!(behind);
}

/// An old agent, a failure, a service installed to start with Windows, or no answer: no other
/// agent comes, so nothing to wait for.
#[test]
fn an_answer_that_brings_no_new_agent_ends_the_step() {
    for said in ["", "FAILED: the compiler said no (agent 7)", "tools installed (agent 7)", "agent updated"] {
        let scratch = Scratch::new();
        let (asked, _) = kept(&scratch, &[said]);
        assert_eq!(asked.len(), 1, "{said}: {asked:?}");
    }
}

#[test]
fn the_agents_process_is_read_from_the_end() {
    assert_eq!(agent_process("handing over (agent 3124)\r\n"), Some(3124));
    assert_eq!(agent_process("FAILED: (agent x) (agent 9)"), Some(9));
    assert_eq!(agent_process("tools current"), None);
}

/// A start brings the tools before anything else it asks of the guest, once the driver of the
/// agent's port is in.
#[test]
fn a_start_keeps_the_tools_first() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    scratch.write("program/guest/display.ps1", "what the session sees");
    scratch.write("program/guest/guest-tools.ps1", "keep the tools");
    for name in FILES {
        scratch.write(&format!("program/guest/{name}"), "a tool");
    }
    let agent = Arc::new(ScriptedAgent::answering(&[
        "tools current (agent 1)\r\n",
        "3\n",
        "gpu working 1\n",
        "device missing",
        "",
        "screen basic 1920x1080 64 hdr 0",
        "",
        "screen 1920x1080\n",
        "",
        "screen basic 1920x1080 64 hdr 0",
    ]));
    context.agent = agent.clone();
    let vm = machine(&context);
    crate::agent::make_token(&context, &vm).unwrap();
    fs::create_dir_all(context.run_folder(None)).unwrap();
    with_vm_running(&context);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", vm.clone());
    boot(&mut task).unwrap();
    assert_eq!(task.error, "");
    let asked = agent.requests.lock().unwrap();
    assert!(asked[0].2.ends_with("keep the tools"), "{}", asked[0].2);
    assert!(asked[2].2.contains("Win32_VideoController"), "{}", asked[2].2);
}

/// A script this app couldn't make never reached the guest, which keeps what it had: the log says why,
/// and the start nothing.
#[test]
fn a_script_that_cant_be_made_is_only_logged() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    let agent = Arc::new(ScriptedAgent::answering(&[]));
    context.agent = agent.clone();
    let vm = machine(&context);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", vm);
    keep_guest_tools(&mut task);
    assert!(agent.requests.lock().unwrap().is_empty());
    assert!(!task.tools_behind);
    let log = fs::read_to_string(context.paths.log_file()).unwrap_or_default();
    assert!(log.contains(": guest tools: "), "{log}");
}

/// A start whose guest couldn't take this app's tools goes on with the ones it has, and says so once
/// it is done.
#[test]
fn a_start_says_the_tools_are_behind() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    scratch.write("program/guest/display.ps1", "what the session sees");
    scratch.write("program/guest/guest-tools.ps1", "keep the tools");
    for name in FILES {
        scratch.write(&format!("program/guest/{name}"), "a tool");
    }
    let agent = Arc::new(ScriptedAgent::answering(&[
        "FAILED: the compiler said no (agent 1)\r\n",
        "3\n",
        "gpu working 1\n",
        "device missing",
        "",
        "screen basic 1920x1080 64 hdr 0",
        "",
        "screen 1920x1080\n",
        "",
        "screen basic 1920x1080 64 hdr 0",
    ]));
    context.agent = agent.clone();
    let vm = machine(&context);
    crate::agent::make_token(&context, &vm).unwrap();
    fs::create_dir_all(context.run_folder(None)).unwrap();
    with_vm_running(&context);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", vm.clone());
    boot(&mut task).unwrap();
    assert_eq!(task.error, NOT_UPDATED);
}

/// Guesthouse Tools' setup carries what a start sends, and runs guest-tools.ps1 with the same files, so
/// a guest it installed and a start find the same folder.
#[test]
fn the_tools_setup_carries_and_sends_what_a_start_does() {
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let payload = fs::read_to_string(repo.join("guest/windows-tools/payload.sh")).unwrap();
    let setup = fs::read_to_string(repo.join("guest/windows-tools/setup.ps1")).unwrap();
    let scripts: Vec<&str> = payload
        .lines()
        .find_map(|line| line.strip_prefix("scripts='")?.strip_suffix('\''))
        .unwrap()
        .split(' ')
        .collect();
    for name in FILES {
        assert!(setup.contains(&format!("'{name}'")), "setup.ps1 sends {name}");
        let built = name == "guesthouse-guest.exe";
        assert!(
            scripts.contains(&name) || built && payload.contains(&format!("\"$build/{name}\"")),
            "payload.sh carries {name}"
        );
    }
    assert!(scripts.contains(&SCRIPT) && scripts.contains(&SETMODE), "{scripts:?}");
    assert!(payload.contains(&format!("\"$build/{WINDOW_APP}\"")));
    assert!(payload.contains(&format!("$display/setup/{TAKE_OVER}")));
    let release = fs::read_to_string(repo.join("packaging/build-release.sh")).unwrap();
    assert!(release.contains(&format!("TOOLS_SETUP={TOOLS_SETUP}")));
}

/// Tools of a later version than this app's, as Guesthouse Tools' setup run by hand installs, are left
/// as they are: the start isn't told they are behind, but that this app is the older one.
#[test]
fn later_tools_are_left_and_the_start_says_this_app_is_older() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    scratch.write("program/guest/guest-tools.ps1", "keep the tools");
    for name in FILES {
        scratch.write(&format!("program/guest/{name}"), format!("the {name}"));
    }
    let agent = Arc::new(ScriptedAgent::answering(&["tools newer 99.0.0 (agent 4)\r\n"]));
    context.agent = agent.clone();
    let vm = machine(&context);
    crate::agent::make_token(&context, &vm).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", vm);
    assert!(!keep_guest_tools(&mut task));
    assert!(!task.tools_behind);
    assert_eq!(task.tools_newer.as_deref(), Some("99.0.0"));
    assert_eq!(agent.requests.lock().unwrap().len(), 1, "nothing is waited for");
    let log = fs::read_to_string(context.paths.log_file()).unwrap();
    assert!(log.contains(&format!("guest tools: they are 99.0.0's, later than {VERSION}'s")), "{log}");
    let note = newer_tools_note("99.0.0");
    assert!(note.contains("Guesthouse Tools 99.0.0") && note.contains(VERSION), "{note}");
}
