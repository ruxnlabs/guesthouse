//! guest/windows/handover.ps1, with Windows' tasks, services, processes and network stood in, and
//! Program Files, ProgramData and the folder of a guest from before them in a scratch folder.

use crate::{Said, Scratch, guest_script, quote, run, shell};
use std::fs;
use std::path::PathBuf;

/// What the guest is like when the hand-over starts.
#[derive(Default)]
struct Guest {
    /// An older guest's gpupv-agent task, with the action setup gave it, or this one.
    old_task: Option<String>,
    service_running: bool,
    /// Whether the service's agent ever listens on the network.
    listens: bool,
}

struct Handover {
    scratch: Scratch,
}

impl Handover {
    fn new() -> Self {
        let handover = Self { scratch: Scratch::new() };
        fs::create_dir_all(handover.program()).unwrap();
        fs::create_dir_all(handover.data()).unwrap();
        fs::create_dir_all(handover.old()).unwrap();
        fs::write(handover.old().join("agent.ps1"), "an older agent").unwrap();
        handover
    }

    fn program(&self) -> PathBuf {
        self.scratch.path("pf").join("Guesthouse")
    }

    fn data(&self) -> PathBuf {
        self.scratch.path("data")
    }

    /// C:\gpupv, where an older guest's task runs the agent from.
    fn old(&self) -> PathBuf {
        self.scratch.path("gpupv")
    }

    fn agent(&self) -> String {
        self.old().join("agent.ps1").display().to_string()
    }

    fn log(&self) -> String {
        fs::read_to_string(self.data().join("handover.log")).unwrap_or_default()
    }

    fn run(&self, guest: &Guest) -> Said {
        let Some(shell) = shell() else { panic!("no shell") };
        let task = match &guest.old_task {
            Some(arguments) => format!(
                "$global:task = [pscustomobject]@{{ Actions = @([pscustomobject]@{{ Arguments = '{}' }}) }}",
                arguments.replace('\'', "''")
            ),
            None => "$global:task = $null".to_owned(),
        };
        run(
            shell,
            &format!(
                "$env:ProgramFiles = {pf}
                $global:did = [System.Collections.ArrayList]::new()
                function Note([string]$Text) {{ [void]$global:did.Add($Text) }}
                {task}
                $global:running = ${running}
                $global:listens = ${listens}
                function Start-Sleep {{ [CmdletBinding()] param($Seconds) }}
                function Get-ScheduledTask {{ [CmdletBinding()] param([string]$TaskName) if ($TaskName -eq 'gpupv-agent') {{ $global:task }} }}
                function New-ScheduledTaskAction {{ [CmdletBinding()] param($Execute, $Argument) [pscustomobject]@{{ Execute = $Execute; Arguments = $Argument }} }}
                function Set-ScheduledTask {{ [CmdletBinding()] param($TaskName, $Action) $global:task.Actions = @($Action); Note \"task runs $($Action.Execute) $($Action.Arguments)\" }}
                function Stop-ScheduledTask {{ [CmdletBinding()] param($TaskName) Note \"stop task $TaskName\" }}
                function Start-ScheduledTask {{ [CmdletBinding()] param($TaskName) Note \"start task $TaskName\" }}
                function Unregister-ScheduledTask {{ [CmdletBinding()] param($TaskName, [switch]$Confirm) Note \"unregister $TaskName\" }}
                function Get-Service {{ [CmdletBinding()] param($Name) [pscustomobject]@{{ Status = $(if ($global:running) {{ 'Running' }} else {{ 'Stopped' }}) }} }}
                function Stop-Service {{ [CmdletBinding()] param($Name, [switch]$Force) $global:running = $false; Note 'stop service' }}
                function Start-Service {{ [CmdletBinding()] param($Name) $global:running = $true; Note \"start service with $([IO.File]::ReadAllText((Join-Path {program} 'guesthouse-agent.exe')))\" }}
                function Set-Service {{ [CmdletBinding()] param($Name, $StartupType) Note \"service $StartupType\" }}
                function Stop-Process {{ [CmdletBinding()] param($Id, [switch]$Force) Note \"end process $Id\" }}
                function Get-NetTCPConnection {{ [CmdletBinding()] param($LocalPort, $State) if ($global:running -and $global:listens) {{ [pscustomobject]@{{ OwningProcess = 600 }} }} }}
                function Get-CimInstance {{
                    [CmdletBinding()] param($ClassName, $Filter)
                    if ($ClassName -eq 'Win32_Service') {{ if ($global:running) {{ [pscustomobject]@{{ ProcessId = 500 }} }}; return }}
                    if ($Filter -like '*powershell.exe*') {{
                        [pscustomobject]@{{ ProcessId = 77; CommandLine = 'powershell.exe -NoProfile -File {agent}' }}
                        [pscustomobject]@{{ ProcessId = 78; CommandLine = 'powershell.exe -File C:\\elsewhere.ps1' }}
                        return
                    }}
                    if ($Filter -eq 'ProcessId = 600') {{ [pscustomobject]@{{ ParentProcessId = 500 }} }}
                }}
                & {script} -Data {data} -Old {old} -AnswerSeconds 0 -UpSeconds 3
                $global:did | ForEach-Object {{ \"did: $_\" }}",
                pf = quote(&self.scratch.path("pf")),
                running = guest.service_running,
                listens = guest.listens,
                program = quote(&self.program()),
                agent = self.agent(),
                script = quote(&guest_script("handover.ps1")),
                data = quote(&self.data()),
                old = quote(&self.old()),
            ),
        )
    }
}

fn did(said: &Said) -> Vec<&str> {
    said.lines().into_iter().filter_map(|line| line.strip_prefix("did: ")).collect()
}

/// What setup gave an older guest's task.
fn setup_action(handover: &Handover) -> String {
    format!("-NoProfile -ExecutionPolicy Bypass -File {}", handover.agent())
}

/// The task's action from the moment the hand-over starts: its agent unless the service starts with
/// Windows.
fn guard(handover: &Handover) -> String {
    format!(
        "task runs powershell.exe -NoProfile -ExecutionPolicy Bypass -Command \"if ((Get-Service GuesthouseAgent -ea 0).StartType -eq 'Automatic') {{ exit }}; & '{}'\"",
        handover.agent()
    )
}

/// The task's agent stops only once its task can't start it beside the service, and the service
/// starts with Windows only once its agent listens; then the task goes.
#[test]
fn an_older_guests_agent_goes_to_the_service() {
    if shell().is_none() {
        return;
    }
    let handover = Handover::new();
    fs::write(handover.program().join("guesthouse-agent.exe"), "service 1").unwrap();
    let said =
        handover.run(&Guest { old_task: Some(setup_action(&handover)), listens: true, ..Guest::default() });
    assert_eq!(
        did(&said),
        [
            guard(&handover).as_str(),
            "stop task gpupv-agent",
            "end process 77",
            "service Manual",
            "start service with service 1",
            "service Automatic",
            "unregister gpupv-agent",
            "unregister guesthouse-handover",
        ],
        "{said}"
    );
    assert!(handover.log().trim_end().ends_with(" handed over"), "{}", handover.log());
    assert!(!handover.old().exists(), "the old folder goes once the service has the agent");
}

/// A hand-over cut short after the task got its guard finds the task's agent in it.
#[test]
fn a_hand_over_cut_short_is_done_again_from_the_guard() {
    if shell().is_none() {
        return;
    }
    let handover = Handover::new();
    fs::write(handover.program().join("guesthouse-agent.exe"), "service 1").unwrap();
    let guarded = guard(&handover).trim_start_matches("task runs powershell.exe ").to_owned();
    let said = handover.run(&Guest { old_task: Some(guarded), listens: true, ..Guest::default() });
    assert_eq!(did(&said)[0], guard(&handover), "{said}");
    assert!(did(&said).contains(&"unregister gpupv-agent"), "{said}");
}

/// A service whose agent never listens is stopped and kept from starting, and the task's agent,
/// which its guard now lets run, starts again.
#[test]
fn a_service_that_never_listens_gives_the_task_its_agent_back() {
    if shell().is_none() {
        return;
    }
    let handover = Handover::new();
    fs::write(handover.program().join("guesthouse-agent.exe"), "service 1").unwrap();
    let said = handover.run(&Guest { old_task: Some(setup_action(&handover)), ..Guest::default() });
    let did = did(&said);
    assert_eq!(
        did[3..],
        [
            "service Manual",
            "start service with service 1",
            "stop service",
            "service Disabled",
            "start task gpupv-agent",
            "unregister guesthouse-handover",
        ],
        "{said}"
    );
    assert!(
        handover
            .log()
            .contains("FAILED: the service's agent did not listen within 3 s; the task runs the agent"),
        "{}",
        handover.log()
    );
    assert!(handover.old().join("agent.ps1").exists(), "the task's agent is where it was");
}

/// New source for the service: the service stops, its new program goes in, and once the agent it
/// starts listens the old one goes.
#[test]
fn a_new_service_program_goes_in() {
    if shell().is_none() {
        return;
    }
    let handover = Handover::new();
    let exe = handover.program().join("guesthouse-agent.exe");
    fs::write(&exe, "service 1").unwrap();
    fs::write(handover.program().join("guesthouse-agent.exe.new"), "service 2").unwrap();
    fs::write(handover.program().join("guesthouse-agent.exe.source"), "source 1").unwrap();
    fs::write(handover.program().join("guesthouse-agent.exe.source.new"), "source 2").unwrap();
    let said = handover.run(&Guest { service_running: true, listens: true, ..Guest::default() });
    assert_eq!(
        did(&said),
        [
            "stop service",
            "service Manual",
            "start service with service 2",
            "service Automatic",
            "unregister guesthouse-handover"
        ],
        "{said}"
    );
    assert_eq!(fs::read_to_string(&exe).unwrap(), "service 2");
    let source = handover.program().join("guesthouse-agent.exe.source");
    assert_eq!(fs::read_to_string(source).unwrap(), "source 2", "its source counts as built");
    let mut left: Vec<_> =
        fs::read_dir(handover.program()).unwrap().flatten().map(|entry| entry.file_name()).collect();
    left.sort();
    assert_eq!(left, ["guesthouse-agent.exe", "guesthouse-agent.exe.source"], "{left:?}");
}

/// A new program whose agent never listens is taken out again, and the service runs the one it had.
#[test]
fn a_new_service_program_that_fails_is_taken_out() {
    if shell().is_none() {
        return;
    }
    let handover = Handover::new();
    let exe = handover.program().join("guesthouse-agent.exe");
    fs::write(&exe, "service 1").unwrap();
    fs::write(handover.program().join("guesthouse-agent.exe.new"), "service 2").unwrap();
    fs::write(handover.program().join("guesthouse-agent.exe.source"), "source 1").unwrap();
    fs::write(handover.program().join("guesthouse-agent.exe.source.new"), "source 2").unwrap();
    let said = handover.run(&Guest { service_running: true, ..Guest::default() });
    assert_eq!(
        did(&said)[3..],
        [
            "stop service",
            "service Automatic",
            "start service with service 1",
            "unregister guesthouse-handover"
        ],
        "{said}"
    );
    assert_eq!(fs::read_to_string(&exe).unwrap(), "service 1");
    let source = handover.program().join("guesthouse-agent.exe.source");
    assert_eq!(fs::read_to_string(&source).unwrap(), "source 1", "the next start makes it again");
    assert!(!source.with_extension("source.new").exists());
    assert!(handover.log().contains("; the service runs the program it had"), "{}", handover.log());
}
