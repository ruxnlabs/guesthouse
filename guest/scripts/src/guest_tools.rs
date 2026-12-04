//! guest/windows/guest-tools.ps1, which setup runs and every start sends, with Windows' services,
//! tasks, registry and C# compiler stood in, and Program Files and the guest's folder in a scratch
//! folder. Also the service's C#, compiled by the shell under test.

use crate::{Said, Scratch, guest_script, quote, run, shell};
use std::fs;
use std::path::PathBuf;

/// What the guest has before a run: its tasks and its service.
#[derive(Default)]
struct Guest {
    /// The gpupv-agent task an older guest has, which runs the agent in the guest's folder.
    old_task: bool,
    service: bool,
    hand_over_running: bool,
    compiler_refuses: bool,
}

struct Tools {
    scratch: Scratch,
}

impl Tools {
    fn new() -> Self {
        let tools = Self { scratch: Scratch::new() };
        fs::create_dir_all(tools.data()).unwrap();
        tools
    }

    fn program(&self) -> PathBuf {
        self.scratch.path("pf").join("Guesthouse")
    }

    fn data(&self) -> PathBuf {
        self.scratch.path("data")
    }

    /// Runs the script as a start sends it, with these files, and says what it said and did.
    fn run(&self, guest: &Guest, files: &[(&str, &str)]) -> Said {
        let Some(shell) = shell() else { panic!("no shell") };
        let text = fs::read_to_string(guest_script("guest-tools.ps1")).unwrap();
        let text = text.replace("'C:\\gpupv'", &quote(&self.data())).replace(
            "'HKLM:\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\GuesthouseGuestTools'",
            &quote(&self.scratch.path("key")),
        );
        let script = self.scratch.path("guest-tools.ps1");
        fs::write(&script, text).unwrap();
        let agent = self.data().join("agent.ps1");
        let files: String = files
            .iter()
            .map(|(name, text)| format!("'{name}' = [Text.Encoding]::UTF8.GetBytes('{text}'); "))
            .collect();
        run(
            shell,
            &format!(
                "$env:ProgramFiles = {pf}
                $global:did = [System.Collections.ArrayList]::new()
                function Note([string]$Text) {{ [void]$global:did.Add($Text) }}
                $global:tasks = @{{}}
                if (${old_task}) {{
                    $global:tasks['gpupv-agent'] = [pscustomobject]@{{ State = 'Ready'; Actions = @([pscustomobject]@{{ Arguments = '-NoProfile -ExecutionPolicy Bypass -File {agent}' }}) }}
                }}
                if (${hand_over_running}) {{ $global:tasks['guesthouse-handover'] = [pscustomobject]@{{ State = 'Running' }} }}
                function Get-ScheduledTask {{ [CmdletBinding()] param([string]$TaskName) $global:tasks[$TaskName] }}
                function Unregister-ScheduledTask {{ [CmdletBinding()] param([string]$TaskName, [switch]$Confirm) Note \"unregister $TaskName\" }}
                function New-ScheduledTaskAction {{ [CmdletBinding()] param($Execute, $Argument) [pscustomobject]@{{ Execute = $Execute; Arguments = $Argument }} }}
                function New-ScheduledTaskSettingsSet {{ 'settings' }}
                function Register-ScheduledTask {{ [CmdletBinding()] param($TaskName, $Action, $User, $RunLevel, $Settings, [switch]$Force) Note \"register $TaskName $($Action.Execute) $($Action.Arguments)\" }}
                function Start-ScheduledTask {{ [CmdletBinding()] param($TaskName) Note \"start $TaskName\" }}
                function Get-Service {{ [CmdletBinding()] param($Name) if (${service}) {{ [pscustomobject]@{{ Name = $Name; Status = 'Running' }} }} }}
                function New-Service {{ [CmdletBinding()] param($Name, $BinaryPathName, $DisplayName, $Description, $StartupType) Note \"new service $Name $StartupType $BinaryPathName\" }}
                function sc.exe {{ Note \"sc $args\" }}
                function New-ItemProperty {{ [CmdletBinding()] param($Path, $Name, $Value, $PropertyType, [switch]$Force) Note \"entry $Name=$Value\" }}
                function Add-Type {{
                    [CmdletBinding()] param($TypeDefinition, $ReferencedAssemblies, $OutputAssembly, $OutputType, [switch]$IgnoreWarnings)
                    if (${compiler_refuses}) {{ throw 'the compiler said no' }}
                    [IO.File]::WriteAllText($OutputAssembly, $TypeDefinition)
                    Note \"compiled $(Split-Path -Leaf $OutputAssembly) as $OutputType with $ReferencedAssemblies\"
                }}
                $files = @{{ {files}}}
                $version = '9.9.9'
                . {script}
                $global:did | ForEach-Object {{ \"did: $_\" }}",
                pf = quote(&self.scratch.path("pf")),
                old_task = guest.old_task,
                agent = agent.display(),
                hand_over_running = guest.hand_over_running,
                service = guest.service,
                compiler_refuses = guest.compiler_refuses,
                script = quote(&script),
            ),
        )
    }
}

fn did(said: &Said) -> Vec<&str> {
    said.lines().into_iter().filter_map(|line| line.strip_prefix("did: ")).collect()
}

/// What a start sends, the first time.
const FIRST: [(&str, &str); 4] = [
    ("agent.ps1", "agent 1"),
    ("agent-service.cs", "service 1"),
    ("handover.ps1", "hand over"),
    ("uninstall.ps1", "take it out"),
];

/// The first line the script says, which comes before what the stand-ins noted.
fn answer(said: &Said) -> &str {
    said.lines().into_iter().find(|line| !line.starts_with("did: ")).unwrap_or("")
}

/// A guest from before the service: the files go in, the service is made to start by hand, the task's
/// own agent is brought up to date as the one that serves until the hand-over, and the hand-over is
/// started in a task of its own.
#[test]
fn an_older_guest_gets_the_service_and_a_hand_over() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    fs::write(tools.data().join("agent.ps1"), "an older agent").unwrap();
    let said = tools.run(&Guest { old_task: true, ..Guest::default() }, &FIRST);
    assert!(answer(&said).starts_with("handing over (agent "), "{said}");
    for (name, text) in FIRST {
        assert_eq!(fs::read_to_string(tools.program().join(name)).unwrap(), text, "{name}");
    }
    assert_eq!(fs::read_to_string(tools.data().join("agent.ps1")).unwrap(), "agent 1", "the task's agent");
    let exe = tools.program().join("guesthouse-agent.exe");
    assert_eq!(fs::read_to_string(&exe).unwrap(), "service 1");
    let did = did(&said);
    assert_eq!(did[0], "compiled guesthouse-agent.exe as ConsoleApplication with System.ServiceProcess");
    assert_eq!(
        did[1],
        format!("new service GuesthouseAgent Manual \"{}\" \"{}\"", exe.display(), tools.data().display())
    );
    assert_eq!(
        did[2],
        "sc failure GuesthouseAgent reset= 86400 actions= restart/5000/restart/10000/restart/30000"
    );
    let uninstall = format!(
        "powershell.exe -NoProfile -ExecutionPolicy Bypass -File \"{}\"",
        tools.program().join("uninstall.ps1").display()
    );
    for entry in [
        "entry DisplayName=Guesthouse guest tools".to_owned(),
        "entry DisplayVersion=9.9.9".to_owned(),
        format!("entry UninstallString={uninstall}"),
        format!("entry QuietUninstallString={uninstall} -Quiet"),
        "entry NoModify=1".to_owned(),
    ] {
        assert!(did.contains(&entry.as_str()), "{entry}: {said}");
    }
    let hand_over = format!(
        "register guesthouse-handover powershell.exe -NoProfile -ExecutionPolicy Bypass -File \"{}\" -Data \"{}\"",
        tools.program().join("handover.ps1").display(),
        tools.data().display()
    );
    assert_eq!(did[did.len() - 2..], [hand_over.as_str(), "start guesthouse-handover"], "{said}");
}

/// A new guest's setup makes the service to start with Windows, and starts nothing itself. The next
/// start finds everything as it was sent and changes nothing.
#[test]
fn a_new_guest_gets_the_service_and_the_next_start_changes_nothing() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let said = tools.run(&Guest::default(), &FIRST);
    assert!(answer(&said).starts_with("tools installed (agent "), "{said}");
    let did = did(&said);
    assert!(did[1].starts_with("new service GuesthouseAgent Automatic "), "{said}");
    assert!(!did.iter().any(|line| line.contains("guesthouse-handover")), "{said}");
    let said = tools.run(&Guest { service: true, ..Guest::default() }, &FIRST);
    assert!(answer(&said).starts_with("tools current (agent "), "{said}");
    assert!(
        !did_any(&said, "compiled") && !did_any(&said, "new service") && !did_any(&said, "start "),
        "{said}"
    );
}

fn did_any(said: &Said, start: &str) -> bool {
    did(said).iter().any(|line| line.starts_with(start))
}

/// A new agent alone is left for the service's agent to take, which it does by ending itself.
#[test]
fn a_new_agent_alone_needs_no_hand_over() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    tools.run(&Guest::default(), &FIRST);
    let mut files = FIRST;
    files[0].1 = "agent 2";
    let said = tools.run(&Guest { service: true, ..Guest::default() }, &files);
    assert!(answer(&said).starts_with("agent updated (agent "), "{said}");
    assert_eq!(fs::read_to_string(tools.program().join("agent.ps1")).unwrap(), "agent 2");
    assert!(!did_any(&said, "compiled") && !did_any(&said, "register"), "{said}");
}

/// New source for the service is compiled beside the program the service runs, which the hand-over
/// then puts in its place.
#[test]
fn new_service_source_is_made_beside_and_handed_over() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    tools.run(&Guest::default(), &FIRST);
    let mut files = FIRST;
    files[1].1 = "service 2";
    let said = tools.run(&Guest { service: true, ..Guest::default() }, &files);
    assert!(answer(&said).starts_with("handing over (agent "), "{said}");
    assert_eq!(fs::read_to_string(tools.program().join("guesthouse-agent.exe")).unwrap(), "service 1");
    assert_eq!(fs::read_to_string(tools.program().join("guesthouse-agent.exe.new")).unwrap(), "service 2");
    assert!(!did_any(&said, "new service"), "{said}");
    // Once it is in, the same source is current.
    fs::rename(
        tools.program().join("guesthouse-agent.exe.new"),
        tools.program().join("guesthouse-agent.exe"),
    )
    .unwrap();
    let said = tools.run(&Guest { service: true, ..Guest::default() }, &files);
    assert!(answer(&said).starts_with("tools current"), "{said}");
}

/// A program that couldn't be made leaves no service, and the agent that serves goes on: the next
/// start tries again.
#[test]
fn a_compiler_that_refuses_makes_no_service() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let said = tools.run(&Guest { old_task: true, compiler_refuses: true, ..Guest::default() }, &FIRST);
    assert!(answer(&said).starts_with("FAILED: the compiler said no (agent "), "{said}");
    assert!(!did_any(&said, "new service") && !did_any(&said, "register"), "{said}");
    let said = tools.run(&Guest { old_task: true, ..Guest::default() }, &FIRST);
    assert!(did_any(&said, "compiled guesthouse-agent.exe as"), "{said}");
}

/// A hand-over still under way is left to finish.
#[test]
fn a_running_hand_over_is_left_alone() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let said = tools
        .run(&Guest { old_task: true, service: true, hand_over_running: true, ..Guest::default() }, &FIRST);
    assert!(answer(&said).starts_with("handover running (agent "), "{said}");
    assert!(!did_any(&said, "register") && !did_any(&said, "unregister"), "{said}");
}

/// Windows PowerShell compiles the service with .NET Framework's C# 5 compiler, which this checks
/// under that shell. pwsh has no ServiceBase, so there a stand-in for it checks the rest compiles.
#[test]
fn the_service_compiles_in_the_guests_shell() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let said = run(
        shell,
        &format!(
            "$ErrorActionPreference = 'Stop'
            $source = [IO.File]::ReadAllText({source})
            if ($PSVersionTable.PSEdition -eq 'Desktop') {{
                Add-Type -TypeDefinition $source -ReferencedAssemblies System.ServiceProcess -OutputAssembly {exe} -OutputType ConsoleApplication
                $type = [Reflection.Assembly]::LoadFile({exe}).GetType('Guesthouse.AgentService')
            }} else {{
                $stand = 'namespace System.ServiceProcess {{ public class ServiceBase {{ public string ServiceName; public bool CanStop; public bool CanShutdown; ' +
                    'protected virtual void OnStart(string[] args) {{ }} protected virtual void OnStop() {{ }} protected virtual void OnShutdown() {{ }} ' +
                    'public static void Run(ServiceBase service) {{ }} }} }}'
                Add-Type -TypeDefinition ($source + [Environment]::NewLine + $stand)
                $type = [Guesthouse.AgentService]
            }}
            $type.GetMethod('Main').ToString()",
            source = quote(&guest_script("agent-service.cs")),
            exe = quote(&scratch.path("guesthouse-agent.exe")),
        ),
    );
    assert_eq!(said.last(), "Void Main(System.String[])", "{said}");
}
