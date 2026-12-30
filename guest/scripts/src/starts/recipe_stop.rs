//! The host's script that ends a recipe's steps, against made-up processes, and on Linux against the ones
//! of a real run of `recipe-run.ps1`.

use super::{Guest, TASKS};
use crate::{Said, quote, shell};
use std::fs;
use std::path::PathBuf;

/// What the script is given for Windows. A made-up process is `number parent began session command`, and
/// `began` is in minutes from the run's start.
pub(super) struct Stop<'a> {
    processes: &'a [&'a str],
    /// What ending one does, with its number in `$id`.
    ends: &'a str,
    /// The task's state, or an expression that says it.
    state: &'a str,
    /// Anything else in place of Windows' own commands.
    more: &'a str,
}

const ENDS: &str =
    "$global:there = [Collections.ArrayList]@($global:there | Where-Object { $_.ProcessId -ne $id })";

impl<'a> Stop<'a> {
    pub(super) fn of(processes: &'a [&'a str]) -> Self {
        Self { processes, ends: ENDS, state: "'Ready'", more: "" }
    }

    pub(super) fn run(&self, guest: &Guest) -> Said {
        let list: Vec<String> =
            self.processes.iter().map(|line| format!("'{}'", named(guest, line))).collect();
        let before = format!(
            "{TASKS}
            $global:zero = {ZERO}
            $global:there = [Collections.ArrayList]@(@({}) | ForEach-Object {{
                $number, $parent, $began, $session, $command = $_ -split ' ', 5
                [pscustomobject]@{{ ProcessId = [uint32]$number; ParentProcessId = [uint32]$parent; CommandLine = $command
                    SessionId = [uint32]$session; CreationDate = $global:zero.AddMinutes([double]$began).ToLocalTime() }}
            }})
            function Get-CimInstance($Class, $ErrorAction) {{ @($global:there) }}
            function Get-Process($Id, $ErrorAction) {{
                $one = @($global:there | Where-Object {{ $_.ProcessId -eq $Id }})[0]
                if (-not $one) {{ throw 'There is none.' }}
                [pscustomobject]@{{ Id = $Id; Handle = 1; StartTime = $one.CreationDate }} |
                    Add-Member -PassThru ScriptMethod Kill {{ \"end $($this.Id)\" | Out-Host; $id = $this.Id; {} }}
            }}
            function Get-ScheduledTask($TaskName, $ErrorAction) {{ [pscustomobject]@{{ State = {} }} }}
            function Stop-ScheduledTask($TaskName, $ErrorAction) {{ }}
            {}",
            list.join(", "),
            self.ends,
            self.state,
            self.more
        );
        let said = guest.run(quick_stop(guest).to_str().unwrap(), &before);
        assert!(said.stderr.is_empty(), "{said}");
        said
    }
}

/// When the runs here start.
pub(super) const ZERO: &str = "[datetime]::new(2030, 1, 1, 0, 0, 0, [DateTimeKind]::Utc)";
/// The same in ticks, and how many are in a minute.
const ZERO_TICKS: i64 = 640_290_528_000_000_000;
const MINUTE: i64 = 600_000_000;

pub(super) fn began(minutes: i64) -> i64 {
    ZERO_TICKS + minutes * MINUTE
}

/// The host's script, with a second in place of its twenty.
fn quick_stop(guest: &Guest) -> PathBuf {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../linux/app-core/data/recipe-stop.ps1");
    let text = fs::read_to_string(&script).unwrap();
    let patient = "$seconds = 20";
    assert!(text.contains(patient));
    let quick = guest.0.path("recipe-stop.ps1");
    fs::write(&quick, text.replace(patient, "$seconds = 1")).unwrap();
    quick
}

/// A line with this guest's runner and run in it.
fn named(guest: &Guest, line: &str) -> String {
    let runner = guest.programs().join("recipe-run.ps1").display().to_string();
    line.replace("RUNNER", &runner).replace("WORK", &guest.0.path("runs/work").display().to_string())
}

/// A guest with a run whose runner is number 11, began at minute 2 and saw `seen`, each a number and the
/// minute it began.
pub(super) fn with_a_run(seen: &[(u32, i64)]) -> Guest {
    let guest = Guest::new("");
    let work = guest.0.path("runs/work");
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(guest.data().join("recipe")).unwrap();
    fs::write(work.join("run.pid"), format!("11\r\n{}\r\n", began(2))).unwrap();
    let lines: String =
        seen.iter().map(|(number, minute)| format!("{number} {}\r\n", began(*minute))).collect();
    fs::write(work.join("processes.txt"), format!("step\r\n9 {}\r\nstep\r\n{lines}", began(1))).unwrap();
    let work_file = guest.data().join("recipe").join("work.txt");
    fs::write(&work_file, work.display().to_string()).unwrap();
    let zero = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_893_456_000);
    fs::File::options().write(true).open(&work_file).unwrap().set_modified(zero).unwrap();
    guest
}

const CONHOST: &str = "10 1 1 1 conhost.exe --headless powershell.exe -File \"RUNNER\" -Work \"WORK\"";
const RUNNER: &str = "11 10 2 1 powershell.exe -File \"RUNNER\" -Work \"WORK\"";
pub(super) const EXPLORER: &str = "20 1 1 1 explorer.exe";
const STEPS: [&str; 5] = [CONHOST, RUNNER, "12 11 3 1 winget.exe install", "13 12 4 1 setup.exe", EXPLORER];

/// The numbers it ended, in the order it did.
pub(super) fn ended(said: &Said) -> Vec<u32> {
    said.lines().iter().filter_map(|line| line.strip_prefix("end ")?.parse().ok()).collect()
}

#[test]
fn stuck_steps_are_stopped_only_when_none_of_their_processes_is_left() {
    if shell().is_none() {
        return;
    }
    let guest = with_a_run(&[(12, 3), (13, 4)]);
    let said = Stop::of(&STEPS).run(&guest);
    assert_eq!(said.last(), "STOPPED", "{said}");
    assert_eq!(ended(&said), [10, 11, 12, 13], "{said}");
    let said = Stop::of(&[EXPLORER]).run(&guest);
    assert!(said.last() == "STOPPED" && ended(&said).is_empty(), "{said}");
}

/// Only a task that says it has ended has.
#[test]
fn a_task_that_waits_runs_or_says_nothing_is_never_taken_as_stopped() {
    if shell().is_none() {
        return;
    }
    let guest = with_a_run(&[(12, 3)]);
    for (state, wanted) in [
        ("'Running'", "STILL_RUNNING the task"),
        ("'Queued'", "STOP_FAILED The task's state is 'Queued'."),
        ("'Unknown'", "STOP_FAILED The task's state is 'Unknown'."),
        ("$null", "STOP_FAILED The task's state is ''."),
        (
            "$(Write-Error 'No such task.' -ErrorAction SilentlyContinue)",
            "STOP_FAILED The task's state is ''.",
        ),
        ("$(throw 'No scheduler.')", "STOP_FAILED No scheduler."),
        ("'Disabled'", "STOPPED"),
    ] {
        let said = Stop { state, ..Stop::of(&[EXPLORER]) }.run(&guest);
        assert_eq!(said.last(), wanted, "{state}{said}");
    }
}

#[test]
fn processes_that_cannot_be_asked_for_are_never_taken_as_gone() {
    if shell().is_none() {
        return;
    }
    let guest = with_a_run(&[(12, 3)]);
    let fails = "function Get-CimInstance { throw 'No WMI.' }";
    assert_eq!(Stop { more: fails, ..Stop::of(&STEPS) }.run(&guest).last(), "STOP_FAILED No WMI.");
    let none = Stop::of(&[]).run(&guest);
    assert_eq!(none.last(), "STOP_FAILED Windows named no processes.");
}

/// Without the run's own notes, one that lost its parent can't be known.
#[test]
fn a_run_with_no_notes_is_not_said_to_be_stopped() {
    if shell().is_none() {
        return;
    }
    let (processes, runner, work) =
        ("runs/work/processes.txt", "runs/work/run.pid", "ProgramData/Guesthouse/recipe/work.txt");
    let none = "STOP_FAILED The run left no note of its processes.";
    for (files, wanted) in [
        (&[processes][..], none),
        (&[runner], none),
        (&[processes, runner], none),
        (&[work], "STOP_FAILED There is no note of the run."),
    ] {
        // Also when the runner is found, and ended with all that can be known to be its.
        for there in [&[EXPLORER][..], &STEPS] {
            let guest = with_a_run(&[(12, 3)]);
            for file in files {
                fs::remove_file(guest.0.path(file)).unwrap();
            }
            let said = Stop::of(there).run(&guest);
            assert_eq!(said.last(), wanted, "{files:?}{said}");
        }
    }
}

/// What a line that can't be read was about is not known, so nothing is ended and nothing is said to be.
#[test]
fn a_note_that_is_not_whole_is_never_taken_as_an_empty_one() {
    if shell().is_none() {
        return;
    }
    let known = format!("12 {}", began(3));
    let bad = [
        String::new(),
        "12".to_owned(),
        format!("{known}\r\n"),
        format!("step\r\n{known}"),
        format!("step\r\n{known}\r\n13 \r\n"),
        format!("step\r\n{known} 5\r\n"),
        format!("step\r\n {known}\r\n"),
        format!("step\r\n\r\n{known}\r\n"),
        format!("step\r\n-{known}\r\n"),
        // Also when it is of an earlier step.
        format!("step\r\nwhat\r\nstep\r\n{known}\r\n"),
        "step\r\nSTEP\r\n".to_owned(),
        "\0\0\0\0\0\0".to_owned(),
    ];
    for bad in &bad {
        let guest = with_a_run(&[]);
        let file = guest.0.path("runs/work/processes.txt");
        fs::write(&file, bad).unwrap();
        for there in [&[EXPLORER][..], &STEPS] {
            let said = Stop::of(there).run(&guest);
            assert!(said.last().starts_with("STOP_FAILED The note of the steps' processes"), "{bad:?}{said}");
            assert!(ended(&said).is_empty(), "{bad:?}{said}");
        }
        assert_eq!(&fs::read_to_string(&file).unwrap(), bad);
    }
    // One that is there and can't be read at all, and one of a try before this.
    let guest = with_a_run(&[]);
    fs::remove_file(guest.0.path("runs/work/processes.txt")).unwrap();
    fs::create_dir(guest.0.path("runs/work/processes.txt")).unwrap();
    let said = Stop::of(&[EXPLORER]).run(&guest);
    assert!(said.last().starts_with("STOP_FAILED The note of the steps' processes"), "{said}");
    let guest = with_a_run(&[]);
    fs::write(guest.data().join("recipe").join("stop-left.txt"), "12\r\n").unwrap();
    let said = Stop::of(&[EXPLORER]).run(&guest);
    assert!(said.last().starts_with("STOP_FAILED The note of the steps' processes"), "{said}");
}

/// The run's own note that goes while it is being ended says no more than one that never was.
#[test]
fn a_note_that_goes_during_the_stop_is_not_taken_as_an_empty_one() {
    if shell().is_none() {
        return;
    }
    let guest = with_a_run(&[(12, 3)]);
    let file = quote(&guest.0.path("runs/work/processes.txt"));
    let ends = format!("{ENDS}; Remove-Item -LiteralPath {file} -ErrorAction SilentlyContinue");
    let said = Stop { ends: &ends, ..Stop::of(&STEPS) }.run(&guest);
    assert_eq!(said.last(), "STOP_FAILED The run left no note of its processes.", "{said}");
}

/// The runner's own note is read once before anything is ended, and has to say the same after.
#[test]
fn a_runners_note_that_goes_or_changes_during_the_stop_is_not_taken_as_stopped() {
    if shell().is_none() {
        return;
    }
    let changed = "STOP_FAILED The run's notes went or changed while it was being stopped.";
    for (what, wanted) in [
        ("Remove-Item -LiteralPath FILE -ErrorAction SilentlyContinue", changed),
        ("Set-Content -LiteralPath FILE -Value 4711 -Encoding ASCII", changed),
        ("Set-Content -LiteralPath FILE -Value $null", changed),
        // One that is there and can't be read.
        (
            "Remove-Item -LiteralPath FILE -Recurse; New-Item -ItemType Directory -Path FILE | Out-Null",
            changed,
        ),
        ("", "STOPPED"),
    ] {
        let guest = with_a_run(&[(12, 3)]);
        let file = quote(&guest.0.path("runs/work/run.pid"));
        let ends = format!("{ENDS}; {}", what.replace("FILE", &file));
        let said = Stop { ends: &ends, ..Stop::of(&STEPS) }.run(&guest);
        assert_eq!(said.last(), wanted, "{what}{said}");
        assert_eq!(ended(&said), [10, 11, 12, 13], "{what}{said}");
    }
}

/// The list of the steps' processes too, up to the last moment: what happens to it here does so after the
/// last look at what runs.
#[test]
fn a_list_that_goes_or_grows_after_the_last_look_is_not_taken_as_stopped() {
    if shell().is_none() {
        return;
    }
    for (what, wanted) in [
        ("Remove-Item -LiteralPath FILE", false),
        ("Add-Content -LiteralPath FILE -Value '14 5' -Encoding ASCII", false),
        ("Add-Content -LiteralPath FILE -Value 'what' -Encoding ASCII", false),
        ("Add-Content -LiteralPath FILE -Value 'step' -Encoding ASCII", true),
    ] {
        let guest = with_a_run(&[(12, 3)]);
        let file = quote(&guest.0.path("runs/work/processes.txt"));
        let reads = format!(
            "function Get-Content {{
                if (\"$args\" -like '*run.pid*' -and ++$global:reads -eq 2) {{ {} }}
                Microsoft.PowerShell.Management\\Get-Content @args
            }}",
            what.replace("FILE", &file)
        );
        let said = Stop { more: &reads, ..Stop::of(&STEPS) }.run(&guest);
        let last = said.last();
        assert!(if wanted { last == "STOPPED" } else { last.starts_with("STOP_FAILED ") }, "{what}{said}");
    }
}

/// The second try finds no runner over what is left, and must not take that for the end of it.
#[test]
fn a_process_of_the_steps_that_survives_is_said_and_known_at_the_next_try() {
    if shell().is_none() {
        return;
    }
    let guest = with_a_run(&[(12, 3)]);
    let left = guest.data().join("recipe").join("stop-left.txt");
    let survives = format!("if ($id -ne 13) {{ {ENDS} }}");
    let said = Stop { ends: &survives, ..Stop::of(&STEPS) }.run(&guest);
    assert_eq!(said.last(), "STILL_RUNNING 13", "{said}");
    assert!(fs::read_to_string(&left).unwrap().contains(&format!("13 {}", began(4))));
    let rest = [STEPS[3], EXPLORER];
    assert_eq!(Stop { ends: "", ..Stop::of(&rest) }.run(&guest).last(), "STILL_RUNNING 13");
    let said = Stop::of(&rest).run(&guest);
    assert!(said.last() == "STOPPED" && ended(&said) == [13], "{said}");
    assert!(!left.exists());
}

#[test]
fn one_whose_parent_is_gone_is_ended_when_the_runner_saw_it() {
    if shell().is_none() {
        return;
    }
    // 12 is gone. 14 was started by 13 since the runner last looked.
    let guest = with_a_run(&[(12, 3), (13, 4)]);
    let orphan = ["13 12 4 1 setup.exe", "14 13 5 1 unpack.exe", EXPLORER];
    for runner in [&[CONHOST, RUNNER][..], &[]] {
        let said = Stop::of(&[runner, &orphan].concat()).run(&guest);
        assert_eq!(said.last(), "STOPPED", "{said}");
        assert_eq!(ended(&said)[runner.len()..], [13, 14], "{said}");
    }
}

/// The parent it names had a number of the steps', but nobody saw whose it was then.
#[test]
fn one_that_only_may_be_of_the_steps_is_said_and_not_ended() {
    if shell().is_none() {
        return;
    }
    let guest = with_a_run(&[(12, 3)]);
    for (process, number) in [("30 12 6 1 what.exe", 30), ("31 11 6 1 what.exe", 31)] {
        let said = Stop::of(&[process, EXPLORER]).run(&guest);
        assert_eq!(said.last(), format!("STILL_RUNNING {number}"), "{said}");
        assert!(ended(&said).is_empty(), "{said}");
    }
}

/// The numbers of the steps' processes are other programs' by now.
#[test]
fn a_number_that_is_another_programs_by_now_ends_neither_it_nor_what_it_started() {
    if shell().is_none() {
        return;
    }
    let guest = with_a_run(&[(12, 3), (13, 4)]);
    let others = [
        "11 1 50 1 notepad.exe RUNNER",
        "12 1 50 1 word.exe",
        "13 1 50 1 excel.exe",
        "40 12 51 1 word-helper.exe",
        "41 40 52 1 word-helper.exe",
        "42 11 51 1 print.exe",
        // Older than the run: it names a parent that had the number before.
        "43 12 1 1 old.exe",
        EXPLORER,
    ];
    let said = Stop::of(&others).run(&guest);
    assert!(said.last() == "STOPPED" && ended(&said).is_empty(), "{said}");

    // A second try, which knows them from the first.
    let left = format!("10 {}\r\n12 {}\r\n13 {}\r\n", began(1), began(3), began(4));
    fs::write(guest.data().join("recipe").join("stop-left.txt"), left).unwrap();
    let said = Stop::of(&others).run(&guest);
    assert!(said.last() == "STOPPED" && ended(&said).is_empty(), "{said}");
}

/// One takes the number of a step's process between the list and its end.
#[test]
fn a_number_that_goes_to_another_program_at_the_last_moment_is_not_ended() {
    if shell().is_none() {
        return;
    }
    let guest = with_a_run(&[(13, 4)]);
    let later = "function Get-Process($Id, $ErrorAction) {
        [pscustomobject]@{ Id = $Id; Handle = 1; StartTime = $global:zero.AddMinutes(60).ToLocalTime() } |
            Add-Member -PassThru ScriptMethod Kill { \"end $($this.Id)\" | Out-Host }
    }";
    let said = Stop { more: later, ..Stop::of(&["13 1 4 1 setup.exe", EXPLORER]) }.run(&guest);
    assert!(said.last() == "STILL_RUNNING 13" && ended(&said).is_empty(), "{said}");
}

/// Windows' list cuts the time a process began short, and by no more than that are the two the same.
#[test]
fn one_that_began_seven_milliseconds_from_what_was_noted_is_another() {
    if shell().is_none() {
        return;
    }
    let guest = with_a_run(&[(13, 4)]);
    let processes = ["13 1 4 1 setup.exe", EXPLORER];
    for (ticks, same) in [
        (0, true),
        (9, true),
        (9_999, true),
        (10_000, false),
        (70_000, false),
        (-70_000, false),
        (100_000, false),
    ] {
        let opens = format!(
            "function Get-Process($Id, $ErrorAction) {{
                $one = @($global:there | Where-Object {{ $_.ProcessId -eq $Id }})[0]
                if (-not $one) {{ throw 'There is none.' }}
                [pscustomobject]@{{ Id = $Id; Handle = 1; StartTime = $one.CreationDate.AddTicks({ticks}) }} |
                    Add-Member -PassThru ScriptMethod Kill {{ \"end $($this.Id)\" | Out-Host; $id = $this.Id; {ENDS} }}
            }}"
        );
        let said = Stop { more: &opens, ..Stop::of(&processes) }.run(&guest);
        let (last, gone) = if same { ("STOPPED", &[13][..]) } else { ("STILL_RUNNING 13", &[][..]) };
        assert!(said.last() == last && ended(&said) == gone, "{ticks}{said}");
    }
    // And one in Windows' list that is as far from the runner's note is not the one it noted.
    let guest = with_a_run(&[]);
    let note = format!("step\r\n13 {}\r\n", began(4) + 70_000);
    fs::write(guest.0.path("runs/work/processes.txt"), note).unwrap();
    let said = Stop::of(&processes).run(&guest);
    assert!(said.last() == "STOPPED" && ended(&said).is_empty(), "{said}");
}

/// Only its own run's folder makes a runner this run's, and the runner's words alone don't.
#[test]
fn a_runner_of_another_run_is_left_alone() {
    if shell().is_none() {
        return;
    }
    let guest = with_a_run(&[]);
    let other = "50 1 5 1 powershell.exe -File \"RUNNER\" -Work \"another\"";
    let said = Stop::of(&[other, "51 50 6 1 winget.exe", EXPLORER]).run(&guest);
    assert!(said.last() == "STOPPED" && ended(&said).is_empty(), "{said}");
}

/// The account can write anything in the runner's file, and SYSTEM reads it.
#[test]
fn a_note_of_the_account_ends_nothing_from_before_the_run_and_no_service() {
    if shell().is_none() {
        return;
    }
    let guest = with_a_run(&[(60, -5), (61, 5)]);
    let said = Stop::of(&["60 1 -5 1 winlogon.exe", "61 1 5 0 svchost.exe", EXPLORER]).run(&guest);
    assert_eq!(said.last(), "STILL_RUNNING 60 61", "{said}");
    assert!(ended(&said).is_empty(), "{said}");
}

/// One that a step's process starts just before it is ended names a parent nobody can find any more.
#[test]
fn one_that_is_started_at_the_last_moment_is_ended_too() {
    if shell().is_none() {
        return;
    }
    let guest = with_a_run(&[(12, 3)]);
    let ends = format!(
        "{ENDS}
        if ($id -eq 12) {{ [void]$global:there.Add([pscustomobject]@{{ ProcessId = [uint32]70; ParentProcessId = [uint32]12
            CommandLine = 'late.exe'; SessionId = [uint32]1; CreationDate = $global:zero.AddMinutes(9).ToLocalTime() }}) }}"
    );
    let said = Stop { ends: &ends, ..Stop::of(&STEPS) }.run(&guest);
    assert!(said.last() == "STOPPED" && ended(&said).contains(&70), "{said}");
}

/// The runner itself, with this system's own processes in place of Windows'.
#[cfg(target_os = "linux")]
mod real {
    use super::*;
    use crate::{guest_script, moved, run};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::thread;
    use std::time::{Duration, Instant};

    /// A process's list, start and end, from `/proc`, with starts counted from the run's own zero.
    const PROC: &str = r#"
    function Read-Stat($Id) {
        $text = try { [IO.File]::ReadAllText("/proc/$Id/stat") } catch { return }
        $words = $text.Substring($text.LastIndexOf(')') + 2) -split ' '
        if ($words[0] -eq 'Z') { return }
        $command = try { [IO.File]::ReadAllText("/proc/$Id/cmdline").Replace([string][char]0, ' ') } catch { '' }
        [pscustomobject]@{ ProcessId = [uint32]$Id; ParentProcessId = [uint32]$words[1]; CommandLine = $command; SessionId = [uint32]1
            CreationDate = $global:zero.AddMilliseconds(10 * [long]$words[19]).ToLocalTime()
            UserModeTime = [uint64](100000 * [long]$words[11]); KernelModeTime = [uint64](100000 * [long]$words[12]) }
    }
    function Get-CimInstance($Class, $Filter, $ErrorAction) {
        if ($Filter) { return Read-Stat ($Filter -replace '\D') }
        [IO.Directory]::GetDirectories('/proc') | ForEach-Object { [IO.Path]::GetFileName($_) } |
            Where-Object { $_ -match '\A[0-9]+\z' } | ForEach-Object { Read-Stat $_ }
    }
    function Get-Process($Id, $ErrorAction) {
        $one = Read-Stat $Id
        if (-not $one) { throw 'There is none.' }
        [pscustomobject]@{ Id = $Id; Handle = 1; StartTime = $one.CreationDate } |
            Add-Member -PassThru ScriptMethod Kill { /bin/kill -9 $this.Id } | Add-Member -PassThru ScriptMethod Dispose { }
    }
    function Get-ScheduledTask($TaskName, $ErrorAction) { [pscustomobject]@{ State = 'Ready' } }
    function Stop-ScheduledTask($TaskName, $ErrorAction) { }
    "#;

    fn within(seconds: u64, what: &str, done: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(seconds);
        while !done() {
            assert!(Instant::now() < end, "{what}: not in {seconds} seconds");
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn runs(pid: &str) -> bool {
        fs::read_to_string(Path::new("/proc").join(pid.trim()).join("stat"))
            .is_ok_and(|stat| stat.rsplit(") ").next().is_some_and(|rest| !rest.starts_with('Z')))
    }

    /// The step starts one that goes its own way and is busy, and what started that ends. The runner says it
    /// is alive for as long, and the host's script then finds and ends it, with the runner there or gone.
    #[test]
    fn one_that_lost_its_parent_counts_as_work_and_is_ended() {
        if shell() != Some("pwsh") {
            return;
        }
        thread::scope(|scope| {
            for runner_is_gone in [false, true] {
                scope.spawn(move || lost_one(runner_is_gone));
            }
        });
    }

    fn lost_one(runner_is_gone: bool) {
        let guest = with_a_run(&[]);
        let work = guest.0.path("runs/work");
        fs::remove_dir_all(&work).unwrap();
        let lost = guest.0.path("lost");
        // The step's PowerShell is a shell here, which skips the mark at the start of the file.
        let step = format!(
            "\nsh -c 'setsid sh -c \"echo \\$\\$ > {0}; while :; do :; done\" & sleep 4' &\nsleep 60\n",
            lost.display()
        );
        let programs = guest.0.path("bin");
        fs::create_dir_all(&programs).unwrap();
        let program = programs.join("powershell.exe");
        fs::write(&program, "#!/bin/sh\nfor last; do :; done\nexec sh \"$last\" 2>/dev/null\n").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let data = guest.0.path("data.json");
        let value = step.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
        let job = format!(
            "{{\"winget_seconds\":1,\"heartbeat_seconds\":2,\"steps\":[{{\"number\":1,\"kind\":\"script\",\"value\":\"{value}\"}}]}}"
        );
        fs::write(&data, job).unwrap();

        let runner = guest.programs().join("recipe-run.ps1");
        let folders = [
            (r"C:\Program Files\Guesthouse", guest.programs()),
            (r"C:\ProgramData\Guesthouse", guest.data()),
        ];
        let folders: Vec<(&str, &Path)> = folders.iter().map(|(from, to)| (*from, to.as_path())).collect();
        let script = moved(&fs::read_to_string(guest_script("recipe-run.ps1")).unwrap(), &folders);
        // The words the host's script knows the runner by are in its command, as in Windows.
        let command = format!(
            "# -File \"{}\" -Work \"{}\"\n$global:zero = {ZERO}\n$env:PATH = {} + ':' + $env:PATH\n{PROC}\n& {{\n{script}\n}} -Work {} -Data {}",
            runner.display(),
            work.display(),
            quote(&programs),
            quote(&work),
            quote(&data)
        );
        let running = thread::spawn(move || run("pwsh", &command));
        let status = work.join("status.txt");
        let says = |file: &Path| fs::read_to_string(file).unwrap_or_default();
        within(30, "it is started", || says(&lost).ends_with('\n'));
        let lost = says(&lost);
        // Its parent has gone after four seconds, and nothing else does anything.
        within(40, "signs of life", || says(&status).contains("alive 1 5"));
        assert!(
            says(&work.join("processes.txt"))
                .lines()
                .any(|line| line.starts_with(&format!("{} ", lost.trim())))
        );
        let pid = says(&work.join("run.pid")).lines().next().unwrap().to_owned();
        if runner_is_gone {
            assert!(std::process::Command::new("kill").args(["-9", &pid]).status().unwrap().success());
        }
        assert!(runs(&lost));
        let said = guest.run(quick_stop(&guest).to_str().unwrap(), &format!("$global:zero = {ZERO}\n{PROC}"));
        assert_eq!(said.last(), "STOPPED", "{said}");
        assert!(!runs(&lost) && !runs(&pid), "{said}");
        running.join().unwrap();
    }
}
