//! The runner that goes into an Ubuntu guest, run for real with `sh`, a fake `apt-get` and a fake
//! `systemctl` first in the path, and folders of the test's own.

use super::super::tests::{machine, plain_task_context, with_vm_running};
use super::{Chosen, Stopped, Task, stage};
use crate::guest_shell::{GuestShell, ShellAnswer, ShellRequest, SshShell};
use crate::machine::{Kind, Machine};
use crate::recipe::{Recipe, Source};
use crate::testing::Scratch;
use crate::vm_host::stand_in::RecordingHost;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

/// The runner from the repo, which is what a release copies into a guest.
fn runner() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guest/linux/recipe/run.sh")
}

struct Guest<'a> {
    scratch: &'a Scratch,
}

impl<'a> Guest<'a> {
    fn new(scratch: &'a Scratch) -> Self {
        scratch.write("guest/job", "");
        scratch.program("bin/apt-get", "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$GUEST/apt-calls\"\n[ ! -f \"$GUEST/apt-fails\" ] || exit 100\n");
        scratch.program("bin/systemctl", "#!/bin/sh\ncat \"$GUEST/jobs\" 2>/dev/null\n");
        Self { scratch }
    }

    fn job(&self, text: &str) {
        self.scratch.write("guest/job", text);
    }

    fn run(&self, words: &[&str]) -> Output {
        self.command(words).output().unwrap()
    }

    fn command(&self, words: &[&str]) -> Command {
        let path = format!("{}:{}", self.scratch.path("bin").display(), std::env::var("PATH").unwrap());
        let mut command = Command::new("sh");
        command
            .arg(runner())
            .args(words)
            .env("PATH", path)
            .env("GUEST", self.scratch.path("guest"))
            .env("GUESTHOUSE_RECIPE_FOLDER", self.scratch.path("guest"))
            .env("GUESTHOUSE_FIRST_BOOT_MARKER", self.scratch.path("guest/first-boot-done"))
            .env("GUESTHOUSE_UPDATE_PAUSE", "0");
        command
    }

    fn script(&self, number: usize, text: &str) {
        self.job(&format!("step {number} script {}\n", crate::text::base64_encode(text.as_bytes())));
    }

    /// The process numbers a step wrote into these files, once it has written them all.
    fn pids(&self, files: &[&str]) -> Vec<String> {
        let read = || {
            files
                .iter()
                .map(|file| fs::read_to_string(self.scratch.path("guest").join(file)).ok())
                .map(|text| text.filter(|text| text.ends_with('\n')).map(|text| text.trim().to_owned()))
                .collect::<Option<Vec<_>>>()
        };
        within(10, || read().is_some());
        read().unwrap()
    }

    fn apt_calls(&self) -> String {
        fs::read_to_string(self.scratch.path("guest/apt-calls")).unwrap_or_default()
    }
}

fn within(seconds: u64, done: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(seconds);
    while !done() {
        assert!(Instant::now() < end, "it did not come to it in {seconds} seconds");
        thread::sleep(Duration::from_millis(50));
    }
}

/// Whether a process by this number runs. One that has ended can still be there for its parent to see.
fn there(pid: &str) -> bool {
    fs::read_to_string(Path::new("/proc").join(pid).join("stat"))
        .is_ok_and(|stat| stat.rsplit(") ").next().is_some_and(|rest| !rest.starts_with('Z')))
}

/// A step that hangs, with a child, and with one that has left its session, lost its parent and takes no
/// `TERM`. Each writes its number down.
const HANGS: &str = "echo $$ > \"$GUEST/parent\"
(sh -c 'trap \"\" TERM; echo $$ > \"$GUEST/away\"; while :; do sleep 60; done' &)
setsid sh -c 'setsid sh -c \"trap : TERM; echo \\$\\$ > \\\"\\$GUEST/session\\\"; sleep 60\" &'
sleep 60 &
echo $! > \"$GUEST/child\"
wait
";
const HANGING: [&str; 4] = ["parent", "child", "away", "session"];

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn a_package_is_one_argument_after_two_dashes() {
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    guest.job("step 1 apt git\nstep 2 apt build-essential\n");
    assert!(guest.run(&["run", "2"]).status.success());
    assert_eq!(guest.apt_calls(), "install -y -o DPkg::Lock::Timeout=1800 -- build-essential\n");
}

#[test]
fn a_name_that_is_not_a_package_name_reaches_nothing() {
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    for (number, bad) in
        ["x;touch pwned", "-o Foo=1", "$(touch pwned)", "A", "a b", "`touch pwned`"].into_iter().enumerate()
    {
        guest.job(&format!("step {} apt {bad}\n", number + 1));
        let out = guest.run(&["run", &(number + 1).to_string()]);
        assert_eq!(out.status.code(), Some(2), "{bad}: {}", text(&out.stderr));
    }
    assert_eq!(guest.apt_calls(), "");
    assert!(!scratch.path("pwned").exists() && !scratch.path("guest/pwned").exists());
}

#[test]
fn a_script_runs_from_a_file_of_its_own_and_its_status_is_the_steps() {
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    let script = "echo \"hello from $0\" | sed 's/script.*//'\necho 'step 1 apt evil'\nexit 7\n";
    guest.job(&format!("step 1 apt git\nstep 2 script {}\n", crate::text::base64_encode(script.as_bytes())));
    let out = guest.run(&["run", "2"]);
    assert_eq!(out.status.code(), Some(7));
    let said = text(&out.stdout);
    assert!(said.contains("hello from") && said.contains("step 1 apt evil"), "{said}");
    assert_eq!(guest.apt_calls(), "", "what the script printed is not read as the job");
    let leftovers: Vec<_> = fs::read_dir(scratch.path("guest"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("script."))
        .collect();
    assert!(leftovers.is_empty(), "the script's file is removed");
}

#[test]
fn a_step_the_job_does_not_have_or_a_word_it_does_not_know_is_refused() {
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    guest.job("step 1 apt git\nstep 2 rm -rf\n");
    assert_eq!(guest.run(&["run", "9"]).status.code(), Some(2));
    assert_eq!(guest.run(&["run", "2"]).status.code(), Some(2));
    assert_eq!(guest.run(&["run", "1; id"]).status.code(), Some(2));
    assert_eq!(guest.run(&["run"]).status.code(), Some(2));
    assert_eq!(guest.run(&["nothing"]).status.code(), Some(2));
    assert_eq!(guest.apt_calls(), "");
}

#[test]
fn the_guest_is_ready_only_after_its_first_boot_is_over_and_it_has_restarted() {
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    assert_eq!(guest.run(&["ready"]).status.code(), Some(1), "no marker yet");
    scratch.write("guest/first-boot-done", "");
    assert_eq!(guest.run(&["ready"]).status.code(), Some(1), "the marker is newer than this boot");
    let marker = scratch.path("guest/first-boot-done");
    assert!(Command::new("touch").args(["-d", "@1"]).arg(&marker).status().unwrap().success());
    assert_eq!(guest.run(&["ready"]).status.code(), Some(0));
    scratch.write("guest/jobs", "1 reboot.target start waiting\n");
    assert_eq!(guest.run(&["ready"]).status.code(), Some(1), "a restart is on its way");
}

#[test]
fn the_guest_is_not_ready_while_its_gpu_step_waits_or_runs_and_is_once_it_has_ended() {
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    let marker = scratch.write("guest/first-boot-done", "");
    assert!(Command::new("touch").args(["-d", "@1"]).arg(&marker).status().unwrap().success());
    for (job, what) in [("start waiting", "waits for its turn"), ("start running", "is setting the GPU up")] {
        scratch.write("guest/jobs", format!("JOB UNIT TYPE STATE\n7 nvfwd-gpu.service {job}\n"));
        assert_eq!(guest.run(&["ready"]).status.code(), Some(1), "the GPU step {what}");
    }
    // Ended, with the GPU on or off, or a guest that has no GPU step: no job for it.
    scratch.write("guest/jobs", "JOB UNIT TYPE STATE\n9 nvfwd-desktop.service start waiting\n");
    assert_eq!(guest.run(&["ready"]).status.code(), Some(0));
    scratch.write("guest/jobs", "No jobs running.\n");
    assert_eq!(guest.run(&["ready"]).status.code(), Some(0));
}

#[test]
fn the_package_lists_are_tried_again_while_something_else_holds_them() {
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    scratch.program(
        "bin/apt-get",
        "#!/bin/sh\necho x >> \"$GUEST/tries\"\n[ \"$(wc -l < \"$GUEST/tries\")\" -ge 3 ]\n",
    );
    assert!(guest.run(&["prepare"]).status.success());
    assert_eq!(fs::read_to_string(scratch.path("guest/tries")).unwrap().lines().count(), 3);
}

#[test]
fn a_busy_step_says_it_is_alive_before_the_end_of_what_it_said() {
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    guest.script(1, "for i in 1 2 3 4 5 6 7 8; do echo line $i; sleep 1; done; echo the end >&2");
    let out = guest.run(&["run", "1", "1"]);
    let said = text(&out.stdout);
    assert!(out.status.success(), "{said}{}", text(&out.stderr));
    let (beats, rest) = said.split_at(said.find("line 1").unwrap());
    assert!(beats.lines().count() >= 2, "{said}");
    for (index, line) in beats.lines().enumerate() {
        assert_eq!(line, format!("{} {}", super::ubuntu::ALIVE, index + 1));
    }
    assert_eq!(rest, "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\nthe end\n");
    let left: Vec<_> =
        fs::read_dir(scratch.path("guest")).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(left, ["job"], "nothing of the run is left");
}

#[test]
fn a_step_that_only_waits_is_silent() {
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    guest.script(1, "exec sleep 5");
    let said = text(&guest.run(&["run", "1", "1"]).stdout);
    assert!(said.lines().count() <= 1, "no more than its start: {said}");
}

#[test]
fn stop_ends_a_stuck_step_and_all_it_started() {
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    guest.script(1, HANGS);
    let mut runs = guest.command(&["run", "1", "1"]).stdout(Stdio::null()).spawn().unwrap();
    let pids = guest.pids(&HANGING);
    assert!(pids.iter().all(|pid| there(pid)), "{pids:?}");
    let folder = scratch.path("guest");
    let out = guest.run(&["stop", folder.to_str().unwrap()]);
    assert_eq!(text(&out.stdout), "STOPPED\n");
    assert!(out.status.success());
    assert!(!pids.iter().any(|pid| there(pid)), "none is left when it says so");
    assert!(!runs.wait().unwrap().success());
    assert_eq!(text(&guest.run(&["stop"]).stdout), "STOPPED\n", "with nothing left to stop");
}

#[test]
fn a_runner_that_is_ended_takes_its_step_along() {
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    guest.script(1, HANGS);
    let mut runs = guest.command(&["run", "1"]).stdout(Stdio::null()).spawn().unwrap();
    let pids = guest.pids(&HANGING);
    assert!(Command::new("kill").arg(runs.id().to_string()).status().unwrap().success());
    assert_eq!(runs.wait().unwrap().code(), Some(143));
    within(5, || !pids.iter().any(|pid| there(pid)));
}

/// As after a host that went away in the middle of a step.
#[test]
fn a_new_step_ends_one_that_still_runs() {
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    guest.script(1, "echo $$ > \"$GUEST/parent\"\nsleep 60\n");
    let mut runs = guest.command(&["run", "1"]).stdout(Stdio::null()).spawn().unwrap();
    let pids = guest.pids(&["parent"]);
    runs.kill().unwrap();
    runs.wait().unwrap();
    assert!(there(&pids[0]), "its step goes on");
    guest.script(2, "echo second");
    assert_eq!(text(&guest.run(&["run", "2"]).stdout), "second\n");
    within(5, || !there(&pids[0]));
}

/// The number in a note can be another program's by now, and is of no use after a restart.
#[test]
fn stop_leaves_a_process_that_is_not_the_steps_alone() {
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    let mut other = Command::new("sleep").arg("60").spawn().unwrap();
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let other_boot = "0a1b2c3d-0000-4000-8000-0123456789ab";
    for boot in [boot.trim(), other_boot] {
        scratch.write("guest/running", format!("{} 1 {boot} word\n", other.id()));
        scratch.write("guest/seen.word", format!("{}:1\n", other.id()));
        assert_eq!(text(&guest.run(&["stop"]).stdout), "STOPPED\n", "{boot}");
        assert!(other.try_wait().unwrap().is_none(), "{boot}");
        assert!(!scratch.path("guest/seen.word").exists());
    }
    other.kill().unwrap();
    other.wait().unwrap();
    assert_eq!(guest.run(&["stop", "/nowhere"]).status.code(), Some(1));
}

/// A stop that a restart cut off left a note, and what was seen of a step since then is not that one's.
#[test]
fn what_is_left_of_an_earlier_boot_takes_nothing_of_a_step_of_this_one_along() {
    let mut other = Command::new("sleep").arg("60").spawn().unwrap();
    // Known to be the step's only by what was seen of it.
    let stat = fs::read_to_string(format!("/proc/{}/stat", other.id())).unwrap();
    let began = stat.rsplit(") ").next().unwrap().split(' ').nth(19).unwrap().to_owned();
    let (note, seen) = (format!("4194999 1 {} now\n", this_boot()), format!("{}:{began}\n", other.id()));
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    scratch.write("guest/stopping", "4194999 1 0a1b2c3d-0000-4000-8000-0123456789ab before\n");
    scratch.write("guest/seen.before", "4194998:1\n");
    scratch.write("guest/running", &note);
    scratch.write("guest/seen.now", &seen);
    scratch.write("guest/said.abcdef", "said");
    // The earlier one needs no look, and this boot's can't be had.
    scratch.program("bin/awk", "#!/bin/sh\nexit 2\n");
    let out = guest.run(&["stop"]);
    assert_eq!(text(&out.stdout), "STOP_FAILED The guest's processes can't be read.\n");
    let read = |name: &str| fs::read_to_string(scratch.path("guest").join(name)).ok();
    assert_eq!((read("stopping"), read("seen.before")), (None, None), "the earlier one is over");
    assert_eq!((read("running"), read("seen.now")), (Some(note), Some(seen)));
    assert_eq!(read("said.abcdef").as_deref(), Some("said"));
    assert!(other.try_wait().unwrap().is_none());

    fs::remove_file(scratch.path("bin/awk")).unwrap();
    scratch.write("guest/stopping", "4194999 1 0a1b2c3d-0000-4000-8000-0123456789ab before\n");
    let out = guest.run(&["stop"]);
    assert_eq!(text(&out.stdout), "STOPPED\n");
    assert!(!other.wait().unwrap().success(), "it was found by what was seen, and ended");
    let left: Vec<_> =
        fs::read_dir(scratch.path("guest")).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(left, ["job"], "nothing of either is left");
}

/// Neither "stop" nor the next step can know what a note that can't be read is about.
#[test]
fn a_note_that_cannot_be_read_stops_nothing_starts_nothing_and_stays() {
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let boot = boot.trim();
    for bad in [
        String::new(),
        "not a note\n".to_owned(),
        format!("4194999 1 {boot}\n"),
        format!("4194999 1 {} word\n", &boot[..20]),
        format!("4194999 1 {boot} word more\n"),
        format!("4194999 1 {boot} wo"),
        format!("4194999 1 {boot} word \n"),
        format!("4194999  1 {boot} word\n"),
        format!("4194999 1 {boot} word\r\n"),
        format!("4194999 1 {boot} word\nmore\n"),
        format!("4194999 1 {boot} word\n\n"),
        format!("4194999 1 {boot} word\n\0"),
        // As long as a boot's, and none.
        format!("4194999 1 {} word\n", "-".repeat(36)),
        format!("4194999 1 {} word\n", "0".repeat(36)),
        format!("4194999 1 {} word\n", "0a1b2c3d-0000-4000-80000-123456789ab"),
        format!("4194999 1 {} word\n", "0a1b2c3g-0000-4000-8000-0123456789ab"),
        format!("4194999 1 {boot}0 word\n"),
        format!("-1 1 {boot} word\n"),
        format!("0 1 {boot} word\n"),
        // A whole one, with nothing of what was seen of its step.
        format!("4194999 1 {boot} word\n"),
    ] {
        for name in ["running", "stopping"] {
            let scratch = Scratch::new();
            let guest = Guest::new(&scratch);
            scratch.write(&format!("guest/{name}"), &bad);
            guest.script(1, "touch \"$GUEST/started\"");
            for words in [["stop", ""], ["run", "1"], ["stop", ""], ["prepare", "60"]] {
                let out = guest.run(&words);
                assert_eq!(out.status.code(), Some(1), "{words:?} {bad:?}");
                if words[0] == "stop" {
                    assert!(text(&out.stdout).starts_with("STOP_FAILED"), "{bad:?}: {}", text(&out.stdout));
                } else {
                    let said = text(&out.stderr);
                    assert!(said.contains("can't be read") && said.contains("Nothing was started"), "{said}");
                }
                let kept = ["running", "stopping"]
                    .iter()
                    .find_map(|name| fs::read_to_string(scratch.path("guest").join(name)).ok());
                assert_eq!(kept.as_ref(), Some(&bad), "{words:?}");
            }
            assert!(!scratch.path("guest/started").exists() && guest.apt_calls().is_empty(), "{bad:?}");
        }
    }
}

/// "stop", a step and "prepare" all say no, start nothing, end nothing and leave the note and what was seen as
/// they are.
fn cannot_tell(guest: &Guest, note: &str, seen: Option<&[u8]>, what: &str) {
    let scratch = guest.scratch;
    scratch.write("guest/running", note);
    let file = scratch.path("guest/seen.word");
    for words in [["stop", ""], ["run", "1"], ["prepare", "60"], ["stop", ""]] {
        let out = guest.run(&words);
        let (said, wrong) = (text(&out.stdout), text(&out.stderr));
        assert_eq!(out.status.code(), Some(1), "{words:?} {what}: {said}{wrong}");
        assert!(!said.contains("STOPPED"), "{what}: {said}");
        if words[0] == "stop" {
            assert!(said.starts_with("STOP_FAILED ") && said.contains("can't be read"), "{what}: {said}");
        } else {
            assert!(wrong.contains("Nothing was started"), "{what}: {wrong}");
        }
        assert_eq!(fs::read_to_string(scratch.path("guest/running")).unwrap(), note, "{what}");
        assert!(!scratch.path("guest/stopping").exists(), "{what}");
        if let Some(seen) = seen {
            assert_eq!(fs::read(&file).unwrap(), seen, "{what}");
        }
    }
    assert!(!scratch.path("guest/started").exists() && guest.apt_calls().is_empty(), "{what}");
}

fn this_boot() -> String {
    fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap().trim().to_owned()
}

#[test]
fn what_was_seen_is_known_only_when_every_line_of_it_is_whole() {
    let mut other = Command::new("sleep").arg("60").spawn().unwrap();
    // One that a step could have, so that "stop" would end it if it took the rest as good.
    let stat = fs::read_to_string(format!("/proc/{}/stat", other.id())).unwrap();
    let began = stat.rsplit(") ").next().unwrap().split(' ').nth(19).unwrap().to_owned();
    let good = format!("{}:{began}\n", other.id());
    let note = format!("4194999 1 {} word\n", this_boot());
    for bad in [
        "what\n",
        "12\n",
        "12:\n",
        ":12\n",
        "12:34:5\n",
        "12:34 \n",
        " 12:34\n",
        "12:34\r\n",
        "-12:34\n",
        "0:34\n",
        "12:3x4\n",
        "\n",
        "12:34",
        "12345678901:1\n",
        "12:34\0\n",
        "\0\0\0\0",
    ] {
        for text in [format!("{good}{bad}"), format!("{bad}{good}")] {
            let scratch = Scratch::new();
            let guest = Guest::new(&scratch);
            guest.script(1, "touch \"$GUEST/started\"");
            scratch.write("guest/seen.word", &text);
            // A half line before a good one makes one that is neither.
            cannot_tell(&guest, &note, Some(text.as_bytes()), &format!("{text:?}"));
        }
    }
    for kind in ["a folder", "a link to nothing"] {
        let scratch = Scratch::new();
        let guest = Guest::new(&scratch);
        guest.script(1, "touch \"$GUEST/started\"");
        let file = scratch.path("guest/seen.word");
        if kind == "a folder" {
            fs::create_dir(&file).unwrap();
        } else {
            std::os::unix::fs::symlink("nowhere", &file).unwrap();
        }
        cannot_tell(&guest, &note, None, kind);
    }
    assert!(other.try_wait().unwrap().is_none());

    // And with nothing wrong in it, it is ended.
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    scratch.write("guest/running", &note);
    scratch.write("guest/seen.word", good);
    assert_eq!(text(&guest.run(&["stop"]).stdout), "STOPPED\n");
    assert!(!other.wait().unwrap().success());
}

/// A boot is the same however it is written, and one that is taken for another ends nothing.
#[test]
fn a_boot_in_capitals_is_the_same_boot() {
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    guest.script(1, HANGS);
    let mut runs = guest.command(&["run", "1", "1"]).stdout(Stdio::null()).spawn().unwrap();
    let pids = guest.pids(&HANGING);
    let note = fs::read_to_string(scratch.path("guest/running")).unwrap();
    let boot = this_boot();
    scratch.write("guest/running", note.replace(&boot, &boot.to_uppercase()));
    assert_eq!(text(&guest.run(&["stop"]).stdout), "STOPPED\n");
    assert!(!pids.iter().any(|pid| there(pid)));
    runs.wait().unwrap();
}

/// No answer to what runs is not that nothing does.
#[test]
fn a_look_that_fails_is_never_taken_as_nothing_left() {
    let seen = "4194998:1\n";
    let note = format!("4194999 1 {} word\n", this_boot());
    let real = |name: &str| {
        let out = Command::new("sh").args(["-c", &format!("command -v {name}")]).output().unwrap();
        text(&out.stdout).trim().to_owned()
    };
    let environments = "case \"$*\" in */environ*)";
    for (name, program) in [
        ("awk", "exit 1".to_owned()),
        ("awk", "exit 2".to_owned()),
        ("awk", "echo 0; exit 2".to_owned()),
        ("awk", "echo; echo 0; exit 1".to_owned()),
        ("awk", "kill -9 $$".to_owned()),
        ("grep", "exit 2".to_owned()),
        ("grep", format!("{environments} exit 2 ;; esac\nexec {} \"$@\"", real("grep"))),
        ("grep", format!("{environments} exit 127 ;; esac\nexec {} \"$@\"", real("grep"))),
        (
            "grep",
            format!(
                "{environments} echo 'grep: /proc/9/environ: Input/output error'; exit 2 ;; esac\nexec {} \"$@\"",
                real("grep")
            ),
        ),
    ] {
        let scratch = Scratch::new();
        let guest = Guest::new(&scratch);
        guest.script(1, "touch \"$GUEST/started\"");
        scratch.write("guest/seen.word", seen);
        scratch.program(&format!("bin/{name}"), &format!("#!/bin/sh\n{program}\n"));
        cannot_tell(&guest, &note, Some(seen.as_bytes()), &format!("{name}: {program}"));
        fs::remove_file(scratch.path("bin").join(name)).unwrap();
        assert_eq!(text(&guest.run(&["stop"]).stdout), "STOPPED\n", "once it can look again");
    }
}

/// An environment that can't be read may be the step's, unless its process has ended or is another account's.
#[test]
fn an_environment_that_is_refused_is_nothing_only_when_its_process_is_gone_or_anothers() {
    let seen = "4194998:1\n";
    let note = format!("4194999 1 {} word\n", this_boot());
    let real = text(&Command::new("sh").args(["-c", "command -v grep"]).output().unwrap().stdout);
    let refused = |pid: u32| format!("grep: /proc/{pid}/environ: Permission denied");
    let (live, gone) = (std::process::id(), 4_194_998);
    // Ended, and there until it is waited for.
    let mut ended = Command::new("true").spawn().unwrap();
    within(5, || !there(&ended.id().to_string()));
    let gone_too = "grep: /proc/4194997/environ: No such file or directory";
    // What `id` says when it is not the real one: root, and an account that has none of these processes.
    let (root, stranger) = (Some("echo 0"), Some("echo 4294967294"));
    for (said, id, can_tell) in [
        (refused(live), None, false),
        (refused(live), root, false),
        (refused(live), Some("exit 1"), false),
        (format!("{gone_too}\n{}\n{}", refused(gone), refused(live)), None, false),
        (format!("{}\n/proc/4194996/environ", refused(live)), None, false),
        (format!("{}\ngrep: /proc/{live}/environ: Input/output error", refused(live)), stranger, false),
        ("grep: /proc/[0-9]*/environ: No such file or directory".to_owned(), None, false),
        (refused(live), stranger, true),
        (refused(gone), None, true),
        (refused(gone), root, true),
        (refused(ended.id()), None, true),
        (refused(ended.id()), root, true),
        (format!("{}\n{}", refused(ended.id()), refused(live)), None, false),
        (gone_too.to_owned(), root, true),
        // One of the kernel's own is there and has no environment.
        (format!("grep: /proc/{live}/environ: No such process"), root, true),
    ] {
        let scratch = Scratch::new();
        let guest = Guest::new(&scratch);
        guest.script(1, "touch \"$GUEST/started\"");
        scratch.write("guest/seen.word", seen);
        scratch.write("said", format!("{said}\n"));
        scratch.program(
            "bin/grep",
            &format!(
                "#!/bin/sh\ncase \"$*\" in */environ*) cat '{}' >&2; exit 2 ;; esac\nexec {} \"$@\"\n",
                scratch.path("said").display(),
                real.trim()
            ),
        );
        if let Some(id) = id {
            scratch.program("bin/id", &format!("#!/bin/sh\n{id}\n"));
        }
        let what = format!("{said} {id:?}");
        if can_tell {
            scratch.write("guest/running", &note);
            assert_eq!(text(&guest.run(&["stop"]).stdout), "STOPPED\n", "{what}");
        } else {
            cannot_tell(&guest, &note, Some(seen.as_bytes()), &what);
        }
    }
    ended.wait().unwrap();
}

/// One that fails after the step was asked to end leaves the note too, and the next try finds the rest.
#[test]
fn a_look_that_fails_in_the_middle_of_a_stop_keeps_the_note() {
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    guest.script(1, HANGS);
    let mut runs = guest.command(&["run", "1"]).stdout(Stdio::null()).spawn().unwrap();
    let pids = guest.pids(&HANGING);
    runs.kill().unwrap();
    runs.wait().unwrap();
    let real = text(&Command::new("sh").args(["-c", "command -v awk"]).output().unwrap().stdout);
    scratch.program(
        "bin/awk",
        &format!(
            "#!/bin/sh\necho x >> \"$GUEST/looks\"\n[ \"$(wc -l < \"$GUEST/looks\")\" -le 3 ] || exit 2\nexec {} \"$@\"\n",
            real.trim()
        ),
    );
    let out = guest.run(&["stop"]);
    assert_eq!(text(&out.stdout), "STOP_FAILED The guest's processes can't be read.\n");
    assert_eq!(out.status.code(), Some(1));
    assert!(scratch.path("guest/stopping").exists() && pids.iter().any(|pid| there(pid)));
    fs::remove_file(scratch.path("bin/awk")).unwrap();
    assert_eq!(text(&guest.run(&["stop"]).stdout), "STOPPED\n");
    assert!(!pids.iter().any(|pid| there(pid)));
}

/// The signs of life come from the next look that works.
#[test]
fn a_look_that_fails_does_not_end_the_signs_of_life() {
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    let real = text(&Command::new("sh").args(["-c", "command -v awk"]).output().unwrap().stdout);
    scratch.program(
        "bin/awk",
        &format!("#!/bin/sh\n[ ! -e \"$GUEST/blind\" ] || exit 2\nexec {} \"$@\"\n", real.trim()),
    );
    scratch.write("guest/blind", "");
    guest.script(1, "sleep 3; rm \"$GUEST/blind\"; for i in 1 2 3 4 5 6 7 8 9; do echo $i; sleep 1; done");
    let said = text(&guest.run(&["run", "1", "1"]).stdout);
    assert!(said.lines().filter(|line| line.starts_with(super::ubuntu::ALIVE)).count() >= 3, "{said}");
}

/// What starts a child with a session of its own and no environment, and ends once that was seen. `$1` is
/// what the child does after it wrote its number.
fn leaves_one(does: &str) -> String {
    format!(
        "sh -c 'setsid env -i PATH=\"$PATH\" sh -c \"echo \\$\\$ > \\\"$GUEST/lost\\\"; {does}\" & sleep 5'\n\
         echo gone > \"$GUEST/gone\"\n"
    )
}

#[test]
fn stop_ends_one_that_left_its_session_its_environment_and_its_parent() {
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    guest.script(1, &format!("{}exec sleep 60\n", leaves_one("sleep 60; sleep 61")));
    let mut runs = guest.command(&["run", "1", "1"]).stdout(Stdio::null()).spawn().unwrap();
    let pids = guest.pids(&["lost", "gone"]);
    let environment = fs::read(Path::new("/proc").join(&pids[0]).join("environ")).unwrap();
    assert!(!text(&environment).contains("GUESTHOUSE"), "nothing of the step's is on it");
    let out = guest.run(&["stop"]);
    assert_eq!(text(&out.stdout), "STOPPED\n");
    assert!(!there(&pids[0]));
    runs.wait().unwrap();
    let left: Vec<_> =
        fs::read_dir(scratch.path("guest")).unwrap().flatten().map(|e| e.file_name()).collect();
    assert!(!left.iter().any(|name| name.to_string_lossy().contains("seen")), "{left:?}");
}

#[test]
fn what_only_a_lost_one_does_is_a_sign_of_life() {
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    let busy = leaves_one("while :; do :; done");
    // The step itself only waits to be let go, and starts nothing for that.
    guest.script(
        1,
        &format!(
            "mkfifo \"$GUEST/go\"\n{busy}read -r _ < \"$GUEST/go\"\nkill -9 \"$(cat \"$GUEST/lost\")\"\n"
        ),
    );
    let mut runs = guest.command(&["run", "1", "1"]).stdout(Stdio::piped()).spawn().unwrap();
    let lines = BufReader::new(runs.stdout.take().unwrap()).lines();
    let (say, heard) = mpsc::channel();
    let reader = thread::spawn(move || lines.map_while(Result::ok).for_each(|line| drop(say.send(line))));
    guest.pids(&["lost", "gone"]);
    // Those from before its parent ended are not counted. The end of that is one more, or two when it is
    // seen in parts.
    while heard.try_recv().is_ok() {}
    let after = (0..5).take_while(|_| heard.recv_timeout(Duration::from_secs(20)).is_ok()).count();
    fs::write(scratch.path("guest/go"), "\n").unwrap();
    assert!(runs.wait().unwrap().success());
    reader.join().unwrap();
    assert_eq!(after, 5, "signs of life after its parent ended");
}

/// The room on the disk goes, and that it goes on saying something is still seen.
#[test]
fn a_step_that_says_a_lot_takes_little_room_and_its_end_is_kept() {
    use std::os::unix::fs::MetadataExt;
    // Not in step with the runner, which looks once a second and may take all of it away just after it
    // was written, so its size could be there too briefly to be seen.
    let script =
        "for i in 1 2 3 4 5 6; do head -c 8000000 /dev/zero | tr '\\0' x; sleep 1.3; done; echo the end";
    for no_holes in [false, true] {
        let scratch = Scratch::new();
        let guest = Guest::new(&scratch);
        if no_holes {
            scratch.program("bin/fallocate", "#!/bin/sh\nexit 1\n");
        }
        guest.script(1, script);
        let runs = guest.command(&["run", "1", "1"]).stdout(Stdio::piped()).spawn().unwrap();
        let said = || {
            fs::read_dir(scratch.path("guest"))
                .unwrap()
                .flatten()
                .find(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    name.starts_with("said.") && !name.ends_with(".end")
                })
                .and_then(|entry| entry.metadata().ok())
        };
        within(20, || said().is_some_and(|file| file.size() >= 40_000_000));
        within(5, || said().is_none_or(|file| file.blocks() * 512 < 20_000_000));
        let out = runs.wait_with_output().unwrap();
        let said = text(&out.stdout);
        assert!(out.status.success() && said.ends_with("the end\n"), "{}", &said[said.len() - 20..]);
        assert!(said.lines().filter(|line| line.starts_with(super::ubuntu::ALIVE)).count() >= 3);
        assert!(said.len() < 10_000 && !said.contains('\0'), "{}", said.len());
    }
}

/// Where the disk can't let go of a part of a file, its end is copied and then all of it goes. The step says
/// its last here once the copy is made and before the file goes.
#[test]
fn what_a_step_says_while_its_end_is_copied_is_kept() {
    let scratch = Scratch::new();
    let guest = Guest::new(&scratch);
    scratch.program("bin/fallocate", "#!/bin/sh\nexit 1\n");
    scratch.program(
        "bin/tail",
        "#!/bin/sh
PATH=${PATH#*:}
tail \"$@\"
case \"$*\" in *said.*) ;; *) exit ;; esac
[ ! -e \"$GUEST/copied\" ] || exit 0
: >\"$GUEST/copied\"
for _ in $(seq 200); do [ ! -e \"$GUEST/ended\" ] || exit 0; sleep 0.05; done
",
    );
    guest.script(
        1,
        "head -c 3000000 /dev/zero | tr '\\0' x
for _ in $(seq 400); do [ ! -e \"$GUEST/copied\" ] || break; sleep 0.05; done
[ -e \"$GUEST/copied\" ] || exit 1
echo the end
: >\"$GUEST/ended\"
sleep 2",
    );
    let out = guest.run(&["run", "1", "1"]);
    let said = text(&out.stdout);
    assert!(scratch.path("guest/ended").exists(), "nothing was copied while the step ran");
    assert!(out.status.success() && said.ends_with("the end\n"), "{}", &said[said.len() - 20..]);
}

/// The host's own SSH with a minute as short as five seconds.
struct ShortMinutes(SshShell);

impl GuestShell for ShortMinutes {
    fn run(&self, request: &ShellRequest) -> ShellAnswer {
        self.0.run(request)
    }

    fn run_while_heard(&self, request: &ShellRequest) -> ShellAnswer {
        self.0.run_while_heard(&ShellRequest { seconds: request.seconds / 12, ..*request })
    }
}

/// The host and the runner together: an `ssh` that runs its command here, in the test's folder, with a sign
/// of life each second.
fn whole_run(scratch: &Scratch, script: &str) -> Result<(), Stopped> {
    let guest = Guest::new(scratch);
    let marker = scratch.write("guest/first-boot-done", "");
    assert!(Command::new("touch").args(["-d", "@1"]).arg(marker).status().unwrap().success());
    let folder = scratch.path("guest");
    let ssh = format!(
        "#!/bin/sh\nfor last; do :; done\nexport GUEST='{0}' GUESTHOUSE_RECIPE_FOLDER='{0}' \
         GUESTHOUSE_FIRST_BOOT_MARKER='{0}/first-boot-done' PATH='{1}':\"$PATH\"\n\
         # A shell that only waits for the runner would leave it running, with the pipes, when it is ended.\n\
         exec sh -c \"$(printf %s \"$last\" | sed 's|/var/lib/guesthouse-recipe|{0}|g; s/ 15$/ 1/; s/^sh /exec sh /')\"\n",
        folder.display(),
        scratch.path("bin").display(),
    );
    let mut context = plain_task_context(scratch);
    with_vm_running(&context);
    context.shell = Arc::new(ShortMinutes(SshShell { program: scratch.program("ssh", &ssh) }));
    scratch.write("program/linux/recipe/run.sh", fs::read_to_string(runner()).unwrap());
    scratch.write("program/linux/allow.txt", "");
    let text = "name = \"Box\"\ndescription = \"A box.\"\nguest = \"ubuntu\"\n[steps]\nstep_minutes = 1\n";
    let mut recipe = Recipe::parse(&format!("{text}script = \"x\"\n")).unwrap();
    recipe.steps.script = Some(script.to_owned());
    let chosen = Chosen { source: Source::Yours, file: "/x.toml".into(), recipe };
    let vm = Machine { kind: Kind::Linux, ..machine(&context) };
    fs::create_dir_all(vm.folder(&context).join("ssh")).unwrap();
    fs::write(vm.folder(&context).join("ssh/id"), "key").unwrap();
    crate::recipe::write_chosen(&context, &vm, &chosen).unwrap();
    assert_eq!(guest.apt_calls(), "");
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "install", vm);
    stage(&mut task, &chosen)
}

#[test]
fn a_busy_step_goes_on_past_the_limit_of_the_host() {
    let scratch = Scratch::new();
    let busy = "for i in 1 2 3 4 5 6 7 8; do echo $i; sleep 1; done; touch \"$GUEST/finished\"";
    whole_run(&scratch, busy).unwrap();
    assert!(scratch.path("guest/finished").exists());
}

#[test]
fn a_stuck_step_is_ended_by_the_host_and_is_gone_when_it_says_so() {
    let scratch = Scratch::new();
    let begun = Instant::now();
    let stopped = whole_run(&scratch, HANGS).unwrap_err();
    assert_eq!(stopped.why, "It made no progress for 1 minute and was stopped.");
    // Five seconds of silence, ten for what takes no TERM, and some to spare. What hangs does for a minute.
    assert!(begun.elapsed() < Duration::from_secs(40), "{:?}", begun.elapsed());
    let pids = Guest { scratch: &scratch }.pids(&HANGING);
    within(5, || !pids.iter().any(|pid| there(pid)));
}
