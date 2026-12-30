//! What `recipe-run.ps1` notes of a step's processes, run for real with programs of the test's own as the
//! steps and made-up processes in Windows' list.

use super::Guest;
use super::recipe_stop::{EXPLORER, Stop, ZERO, began, ended, with_a_run};
use crate::{Said, guest_script, moved, quote, run, shell};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Windows' list, one look after another. `$rows` is given the look's number and the step's first process,
/// and says `number parent milliseconds` for each, with the milliseconds from the run's start.
const LOOKS: &str = r"
    $global:look = 0
    function Get-CimInstance($Class, $Filter, $ErrorAction) {
        if ($Filter) { return }
        $global:look++
        foreach ($row in @(& $global:rows $global:look $tracker.Root)) {
            $number, $parent, $milliseconds = $row -split ' '
            [pscustomobject]@{ ProcessId = [uint32]$number; ParentProcessId = [uint32]$parent
                CreationDate = $global:zero.AddMilliseconds([double]$milliseconds).ToLocalTime()
                KernelModeTime = [uint64]0; UserModeTime = [uint64]0 }
        }
    }
    function Get-Process($Id, $ErrorAction) { throw 'There is none.' }
";

struct Runs {
    guest: Guest,
    work: PathBuf,
}

impl Runs {
    fn new() -> Self {
        let guest = Guest::new("");
        let work = guest.0.path("runs/work");
        Self { guest, work }
    }

    /// A program by this name, which `sh` runs.
    fn program(&self, name: &str, text: &str) {
        let program = self.guest.0.path("bin").join(name);
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        fs::write(&program, format!("#!/bin/sh\n{text}\n")).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Runs these steps, as JSON, with a look each second. `rows` is as for [`LOOKS`], and `more` is anything
    /// else in place of Windows' own commands.
    fn run(&self, steps: &str, rows: &str, more: &str) -> Said {
        let data = self.guest.0.path("data.json");
        fs::write(&data, format!("{{\"winget_seconds\":1,\"heartbeat_seconds\":2,\"steps\":[{steps}]}}"))
            .unwrap();
        let folders = [
            (r"C:\Program Files\Guesthouse", self.guest.programs()),
            (r"C:\ProgramData\Guesthouse", self.guest.data()),
        ];
        let folders: Vec<(&str, &Path)> = folders.iter().map(|(from, to)| (*from, to.as_path())).collect();
        let script = moved(&fs::read_to_string(guest_script("recipe-run.ps1")).unwrap(), &folders);
        let said = run(
            "pwsh",
            &format!(
                "$global:zero = {ZERO}\n$env:PATH = {} + ':' + $env:PATH\n{LOOKS}\n$global:rows = {rows}\n{more}\n& {{\n{script}\n}} -Work {} -Data {}",
                quote(&self.guest.0.path("bin")),
                quote(&self.work),
                quote(&data)
            ),
        );
        assert!(said.stderr.is_empty(), "{said}");
        said
    }

    fn says(&self, file: &str) -> String {
        fs::read_to_string(self.work.join(file)).unwrap_or_default()
    }

    /// The numbers from 900 to 999 in the note, which only made-up processes have, in order.
    fn noted(&self) -> Vec<u32> {
        let mut noted: Vec<u32> = self
            .says("processes.txt")
            .lines()
            .filter_map(|line| line.split_once(' ')?.0.parse().ok())
            .filter(|number| (900..1000).contains(number))
            .collect();
        noted.sort_unstable();
        noted
    }
}

const SCRIPT: &str = r#"{"number":1,"kind":"script","value":"x"}"#;

/// 901 and what it started are of a program that had the first process's number before it, and 903 and 904
/// are the step's.
#[test]
fn what_is_older_than_the_step_is_never_its_own_in_whatever_order_windows_names_them() {
    if shell() != Some("pwsh") {
        return;
    }
    let rows = [
        "\"901 $root 59993\"",
        "'902 901 60500'",
        "\"$root 1 60000\"",
        "\"903 $root 60001\"",
        "'904 903 60002'",
    ];
    let mut turned = rows;
    turned.reverse();
    for rows in [rows, turned] {
        let runs = Runs::new();
        runs.program("powershell.exe", "sleep 2");
        runs.run(SCRIPT, &format!("{{ param($look, $root) {} }}", rows.join("; ")), "");
        assert!(runs.says("status.txt").contains("ok 1"), "{}", runs.says("status.txt"));
        assert_eq!(runs.noted(), [903, 904], "{rows:?}");
    }
}

/// The step's own time is asked for, as Windows' list never had it. 901 is from years before.
#[test]
fn a_step_that_ended_before_the_first_look_has_no_older_ones_either() {
    if shell() != Some("pwsh") {
        return;
    }
    let runs = Runs::new();
    runs.program("powershell.exe", "sleep 2");
    let rows = "{ param($look, $root) \"901 $root -400000000000\"; \"903 $root 60001\" }";
    runs.run(SCRIPT, rows, "");
    assert_eq!(runs.noted(), [903]);
}

/// 903 is seen once, and 905 names it as its parent when it is gone. That says something only while 903's
/// number was kept from other programs, which it was if what was opened is what was in the list.
#[test]
fn a_process_is_kept_only_when_it_began_when_the_list_says() {
    if shell() != Some("pwsh") {
        return;
    }
    let rows = "{ param($look, $root) \"$root 1 60000\"
        if ($look -eq 1) { \"903 $root 60001\" } else { '905 903 60002' } }";
    for (ticks, noted) in [(0, &[903, 905][..]), (9_999, &[903, 905]), (70_000, &[903]), (-70_000, &[903])] {
        let runs = Runs::new();
        runs.program("powershell.exe", "sleep 3");
        let opens = format!(
            "function Get-Process($Id, $ErrorAction) {{
                if ($Id -ne 903) {{ throw 'There is none.' }}
                [pscustomobject]@{{ Id = $Id; Handle = 1; StartTime = $global:zero.AddMilliseconds(60001).AddTicks({ticks}).ToLocalTime() }}
            }}"
        );
        runs.run(SCRIPT, rows, &opens);
        assert_eq!(runs.noted(), noted, "{ticks}");
    }
}

const PACKAGES: &str =
    r#"{"number":1,"kind":"package","value":"One.App"},{"number":2,"kind":"package","value":"Two.App"}"#;

/// The first package leaves its app running, which began at minute 4 as number 13. Asked to stop while the
/// next step only looks whether its package is there, the host's script leaves the app alone.
#[test]
fn what_a_step_that_has_ended_left_running_is_not_ended_during_the_next() {
    if shell() != Some("pwsh") {
        return;
    }
    let runs = Runs::new();
    let work = runs.work.display();
    runs.program(
        "winget.exe",
        &format!(
            "[ \"$1\" = list ] || sleep 2\ncp '{work}/processes.txt' '{work}/'\"$1-$3\"\n[ \"$1\" = install ]"
        ),
    );
    runs.run(PACKAGES, "{ param($look, $root) \"$root 1 180000\"; \"13 $root 240000\" }", "");
    assert!(runs.says("status.txt").ends_with("ok 1\nstart 2\nok 2\nend\n"), "{}", runs.says("status.txt"));
    let app = format!("13 {}", began(4));
    assert!(runs.says("install-One.App").contains(&app), "noted while its step runs");
    for (during, wanted) in [("install-One.App", &[13][..]), ("list-Two.App", &[]), ("processes.txt", &[])] {
        let guest = with_a_run(&[]);
        fs::write(guest.0.path("runs/work/processes.txt"), runs.says(during)).unwrap();
        let said = Stop::of(&["13 1 4 1 app.exe", EXPLORER]).run(&guest);
        // The second step sees the app as its own here, as the list says so, and that has ended too.
        assert!(said.last() == "STOPPED" && ended(&said) == wanted, "{during}{said}");
    }
}

/// The next step would run with the note of the one before, and a stop would end what that left.
#[test]
fn a_step_whose_note_cannot_be_cleared_is_the_last() {
    if shell() != Some("pwsh") {
        return;
    }
    let runs = Runs::new();
    let work = runs.work.display();
    runs.program(
        "winget.exe",
        &format!(
            "[ \"$1\" = install ] || exit 1\nsleep 1\nrm '{work}/processes.txt'\nmkdir '{work}/processes.txt'"
        ),
    );
    runs.run(PACKAGES, "{ param($look, $root) \"$root 1 180000\" }", "");
    let status = runs.says("status.txt");
    assert!(
        status.contains("\nfail 1 ") && !status.contains("start 2") && status.ends_with("end\n"),
        "{status}"
    );
}
