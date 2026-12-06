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
    /// The programs whose agents listen on the network, by what is in them.
    listening: Vec<&'static str>,
    /// Whether the service's own agent, unlike the trial's, doesn't listen with the new program.
    service_refuses_new: bool,
}

struct Handover {
    scratch: Scratch,
}

impl Handover {
    /// With the service's program from before, "service 1", and the new one, "service 2".
    fn new() -> Self {
        let handover = Self { scratch: Scratch::new() };
        fs::create_dir_all(handover.program()).unwrap();
        fs::create_dir_all(handover.data()).unwrap();
        fs::create_dir_all(handover.old()).unwrap();
        fs::write(handover.old().join("agent.ps1"), "an older agent").unwrap();
        fs::write(handover.exe(1), "service 1").unwrap();
        fs::write(handover.exe(2), "service 2").unwrap();
        handover
    }

    fn program(&self) -> PathBuf {
        self.scratch.path("pf").join("Guesthouse")
    }

    fn exe(&self, n: u8) -> PathBuf {
        self.program().join(format!("guesthouse-agent-{n}.exe"))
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

    fn left(&self) -> Vec<String> {
        let mut left: Vec<_> = fs::read_dir(self.program())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        left
    }

    /// Runs the hand-over to the program `to`, with the service running the first.
    fn run(&self, guest: &Guest, to: u8) -> Said {
        let Some(shell) = shell() else { panic!("no shell") };
        let task = match &guest.old_task {
            Some(arguments) => format!(
                "$global:task = [pscustomobject]@{{ Actions = @([pscustomobject]@{{ Arguments = '{}' }}) }}",
                arguments.replace('\'', "''")
            ),
            None => "$global:task = $null".to_owned(),
        };
        let listening: Vec<_> = guest.listening.iter().map(|text| format!("'{text}'")).collect();
        run(
            shell,
            &format!(
                "$env:ProgramFiles = {pf}
                $global:did = [System.Collections.ArrayList]::new()
                function Note([string]$Text) {{ [void]$global:did.Add($Text) }}
                {task}
                $global:services = @{{ GuesthouseAgent = @{{ Running = ${running}; Path = '\"' + {first} + '\" \"data\"'; Id = 500 }} }}
                $global:listening = @({listening})
                $global:refuses = ${refuses}
                # Only a moment, as the waits for an agent go by the clock.
                function Start-Sleep {{ [CmdletBinding()] param($Seconds) [Threading.Thread]::Sleep(20) }}
                function Get-ScheduledTask {{ [CmdletBinding()] param([string]$TaskName) if ($TaskName -eq 'gpupv-agent') {{ $global:task }} }}
                function New-ScheduledTaskAction {{ [CmdletBinding()] param($Execute, $Argument) [pscustomobject]@{{ Execute = $Execute; Arguments = $Argument }} }}
                function Set-ScheduledTask {{ [CmdletBinding()] param($TaskName, $Action) $global:task.Actions = @($Action); Note \"task runs $($Action.Execute) $($Action.Arguments)\" }}
                function Stop-ScheduledTask {{ [CmdletBinding()] param($TaskName) Note \"stop task $TaskName\" }}
                function Start-ScheduledTask {{ [CmdletBinding()] param($TaskName) Note \"start task $TaskName\" }}
                function Unregister-ScheduledTask {{ [CmdletBinding()] param($TaskName, [switch]$Confirm) Note \"unregister $TaskName\" }}
                function Get-Service {{
                    [CmdletBinding()] param($Name)
                    $service = $global:services[$Name]
                    if ($service) {{ [pscustomobject]@{{ Status = $(if ($service.Running) {{ 'Running' }} else {{ 'Stopped' }}) }} }}
                }}
                function Stop-Service {{ [CmdletBinding()] param($Name, [switch]$Force) $global:services[$Name].Running = $false; Note \"stop service $Name\" }}
                function Start-Service {{
                    [CmdletBinding()] param($Name)
                    $global:services[$Name].Running = $true
                    $exe = ($global:services[$Name].Path -split '\"')[1]
                    Note \"start $Name with $([IO.File]::ReadAllText($exe))\"
                }}
                function Set-Service {{ [CmdletBinding()] param($Name, $StartupType) Note \"$Name $StartupType\" }}
                function New-Service {{
                    [CmdletBinding()] param($Name, $BinaryPathName, $DisplayName, $StartupType)
                    $global:services[$Name] = @{{ Running = $false; Path = $BinaryPathName; Id = 501 }}
                    Note \"new service $Name $StartupType\"
                }}
                function sc.exe {{ $global:services.Remove($args[1]); Note \"sc $($args[0]) $($args[1])\" }}
                function Invoke-CimMethod {{
                    [CmdletBinding()] param($InputObject, $MethodName, $Arguments)
                    $global:services[$InputObject.Name].Path = $Arguments.PathName
                    Note \"$MethodName $($InputObject.Name)\"
                    [pscustomobject]@{{ ReturnValue = 0 }}
                }}
                function Stop-Process {{ [CmdletBinding()] param($Id, [switch]$Force) Note \"end process $Id\" }}
                # The agent of a running service whose program is one that works listens, as process 600.
                function Get-Listening {{
                    foreach ($service in $global:services.Values) {{
                        $program = [IO.File]::ReadAllText(($service.Path -split '\"')[1])
                        if ($global:refuses -and $service.Id -eq 500 -and $program -eq 'service 2') {{ continue }}
                        if ($service.Running -and $global:listening -contains $program) {{ return $service }}
                    }}
                }}
                function Get-NetTCPConnection {{ [CmdletBinding()] param($LocalPort, $State) if (Get-Listening) {{ [pscustomobject]@{{ OwningProcess = 600 }} }} }}
                function Get-CimInstance {{
                    [CmdletBinding()] param($ClassName, $Filter)
                    if ($ClassName -eq 'Win32_Service') {{
                        $name = ($Filter -split \"'\")[1]
                        $service = $global:services[$name]
                        if ($service) {{ [pscustomobject]@{{ Name = $name; PathName = $service.Path; ProcessId = $(if ($service.Running) {{ $service.Id }} else {{ 0 }}) }} }}
                        return
                    }}
                    if ($Filter -like '*powershell.exe*') {{
                        [pscustomobject]@{{ ProcessId = 77; CommandLine = 'powershell.exe -NoProfile -File {agent}' }}
                        [pscustomobject]@{{ ProcessId = 78; CommandLine = 'powershell.exe -File C:\\elsewhere.ps1' }}
                        return
                    }}
                    if ($Filter -eq 'ProcessId = 600') {{ [pscustomobject]@{{ ParentProcessId = (Get-Listening).Id }} }}
                }}
                & {script} -Data {data} -Old {old} -Program {to} -AnswerSeconds 0 -UpSeconds 1
                $global:did | ForEach-Object {{ \"did: $_\" }}",
                pf = quote(&self.scratch.path("pf")),
                running = guest.service_running,
                first = quote(&self.exe(1)),
                listening = listening.join(", "),
                refuses = guest.service_refuses_new,
                agent = self.agent(),
                script = quote(&guest_script("handover.ps1")),
                data = quote(&self.data()),
                old = quote(&self.old()),
                to = quote(&self.exe(to)),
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
/// starts with Windows only once its agent listens, with the program it is to run; then the task,
/// the programs from before and the old folder go.
#[test]
fn an_older_guests_agent_goes_to_the_service() {
    if shell().is_none() {
        return;
    }
    let handover = Handover::new();
    let said = handover.run(
        &Guest { old_task: Some(setup_action(&handover)), listening: vec!["service 2"], ..Guest::default() },
        2,
    );
    assert_eq!(
        did(&said),
        [
            guard(&handover).as_str(),
            "stop task gpupv-agent",
            "end process 77",
            "Change GuesthouseAgent",
            "GuesthouseAgent Manual",
            "start GuesthouseAgent with service 2",
            "GuesthouseAgent Automatic",
            "unregister gpupv-agent",
            "unregister guesthouse-handover",
        ],
        "{said}"
    );
    assert!(handover.log().trim_end().ends_with(" handed over"), "{}", handover.log());
    assert_eq!(handover.left(), ["guesthouse-agent-2.exe"]);
    assert!(!handover.old().exists(), "the old folder goes once the service has the agent");
}

/// A hand-over cut short after the task got its guard finds the task's agent in it.
#[test]
fn a_hand_over_cut_short_is_done_again_from_the_guard() {
    if shell().is_none() {
        return;
    }
    let handover = Handover::new();
    let guarded = guard(&handover).trim_start_matches("task runs powershell.exe ").to_owned();
    let said =
        handover.run(&Guest { old_task: Some(guarded), listening: vec!["service 1"], ..Guest::default() }, 1);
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
    let said = handover.run(&Guest { old_task: Some(setup_action(&handover)), ..Guest::default() }, 1);
    assert_eq!(
        did(&said)[3..],
        [
            "GuesthouseAgent Manual",
            "start GuesthouseAgent with service 1",
            "stop service GuesthouseAgent",
            "GuesthouseAgent Disabled",
            "start task gpupv-agent",
            "unregister guesthouse-handover",
        ],
        "{said}"
    );
    assert!(
        handover
            .log()
            .contains("FAILED: the service's agent did not listen within 1 s; the task runs the agent"),
        "{}",
        handover.log()
    );
    assert!(handover.old().join("agent.ps1").exists(), "the task's agent is where it was");
}

/// Once the service starts with Windows it has the agent: what goes wrong after that, here a log
/// that can't be written, gives nothing back to the task.
#[test]
fn nothing_after_the_service_has_the_agent_undoes_it() {
    if shell().is_none() {
        return;
    }
    let handover = Handover::new();
    fs::create_dir_all(handover.data().join("handover.log")).unwrap();
    let said = handover.run(
        &Guest { old_task: Some(setup_action(&handover)), listening: vec!["service 1"], ..Guest::default() },
        1,
    );
    let did = did(&said);
    assert_eq!(
        did[did.len() - 3..],
        ["GuesthouseAgent Automatic", "unregister gpupv-agent", "unregister guesthouse-handover"],
        "{said}"
    );
}

/// A new program is tried under a service of its own while the service keeps the program it has
/// and starts with Windows. Once the new one's agent listens, the service runs it.
#[test]
fn a_new_service_program_goes_in() {
    if shell().is_none() {
        return;
    }
    let handover = Handover::new();
    let said = handover.run(
        &Guest { service_running: true, listening: vec!["service 1", "service 2"], ..Guest::default() },
        2,
    );
    assert_eq!(
        did(&said),
        [
            "stop service GuesthouseAgent",
            "new service GuesthouseAgentTrial Manual",
            "start GuesthouseAgentTrial with service 2",
            "stop service GuesthouseAgentTrial",
            "sc delete GuesthouseAgentTrial",
            "Change GuesthouseAgent",
            "start GuesthouseAgent with service 2",
            "unregister guesthouse-handover"
        ],
        "{said}"
    );
    assert!(handover.log().trim_end().ends_with(" handed over"), "{}", handover.log());
    assert_eq!(handover.left(), ["guesthouse-agent-2.exe"]);
}

/// A new program whose agent never listens goes no further than its trial, and the service runs the
/// program it had.
#[test]
fn a_new_service_program_that_fails_is_only_tried() {
    if shell().is_none() {
        return;
    }
    let handover = Handover::new();
    let said =
        handover.run(&Guest { service_running: true, listening: vec!["service 1"], ..Guest::default() }, 2);
    assert_eq!(
        did(&said),
        [
            "stop service GuesthouseAgent",
            "new service GuesthouseAgentTrial Manual",
            "start GuesthouseAgentTrial with service 2",
            "stop service GuesthouseAgentTrial",
            "sc delete GuesthouseAgentTrial",
            "start GuesthouseAgent with service 1",
            "unregister guesthouse-handover"
        ],
        "{said}"
    );
    assert!(
        handover.log().contains(
            "FAILED: the new program's agent did not listen within 1 s; the service runs the program it had"
        ),
        "{}",
        handover.log()
    );
}

/// A new program the trial's agent listened with, but the service's own doesn't: the service gets
/// the program it had back, and neither program goes.
#[test]
fn a_new_program_the_service_itself_fails_with_is_taken_back() {
    if shell().is_none() {
        return;
    }
    let handover = Handover::new();
    let guest = Guest {
        service_running: true,
        listening: vec!["service 1", "service 2"],
        service_refuses_new: true,
        ..Guest::default()
    };
    let said = handover.run(&guest, 2);
    assert_eq!(
        did(&said)[5..],
        [
            "Change GuesthouseAgent",
            "start GuesthouseAgent with service 2",
            "stop service GuesthouseAgent",
            "Change GuesthouseAgent",
            "start GuesthouseAgent with service 1",
            "unregister guesthouse-handover"
        ],
        "{said}"
    );
    assert!(
        handover.log().contains(
            "FAILED: the service's agent did not listen with the new program within 1 s; the service runs the program it had"
        ),
        "{}",
        handover.log()
    );
    assert_eq!(handover.left(), ["guesthouse-agent-1.exe", "guesthouse-agent-2.exe"]);
}
