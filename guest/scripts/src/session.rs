//! The agent's way to the users' sessions: the service's side of the pipes, session-broker.cs, as far
//! as it goes without Windows (what it takes from the agent, which session that names, and how it
//! reads lines), and the agent's side, session.ps1, with the service stood in.

use crate::{Said, Scratch, guest_script, quote, run, shell};
use std::fs;

/// Runs `command` after compiling the service's sources, with a stand-in for ServiceBase.
fn with_broker(command: &str) -> Option<Said> {
    let shell = shell()?;
    let scratch = Scratch::new();
    let stand = scratch.path("service-base.cs");
    fs::write(
        &stand,
        "namespace System.ServiceProcess { public class ServiceBase { public string ServiceName; public bool CanStop; public bool CanShutdown; \
         protected virtual void OnStart(string[] args) { } protected virtual void OnStop() { } protected virtual void OnShutdown() { } \
         public static void Run(ServiceBase service) { } } }",
    )
    .unwrap();
    let said = run(
        shell,
        &format!(
            "$ErrorActionPreference = 'Stop'
            if ($PSVersionTable.PSEdition -eq 'Desktop') {{
                Add-Type -Path {service}, {broker} -ReferencedAssemblies System.ServiceProcess, System.Core
            }} else {{
                Add-Type -Path {service}, {broker}, {stand}
            }}
            {command}",
            service = quote(&guest_script("agent-service.cs")),
            broker = quote(&guest_script("session-broker.cs")),
            stand = quote(&stand),
        ),
    );
    assert_eq!(said.code, Some(0), "{said}");
    Some(said)
}

/// What the service takes from the agent, and the command each makes for a helper. Anything else,
/// or anything with a word that isn't Base64 where Base64 goes, is turned away.
#[test]
fn the_service_takes_only_the_agents_own_requests() {
    let Some(said) = with_broker(
        "foreach ($line in @(
                'sessions', 'quit', 'run console 5000 QUJD -', 'start 3 clipboard QUJD SEVZ', 'stop clipboard 2000',
                'run console -5 QUJD -', 'run console 5 not*base64 -', 'start console bad;name QUJD -', 'stop clipboard',
                'sessions now', '', 'delete everything', 'run console 5 QUJD')) {
            $request = [Guesthouse.Protocol]::Parse($line)
            if ($request) { \"$($request.Verb)|$($request.Target)|$($request.Command)|$($request.Wait)\" } else { \"refused $line\" }
        }",
    ) else {
        return;
    };
    assert_eq!(
        said.lines(),
        [
            "sessions|||0",
            "quit|||0",
            "run|console|run 5000 QUJD -|5000",
            "start|3|start clipboard QUJD SEVZ|25000",
            "stop||stop clipboard 2000|2000",
            "refused run console -5 QUJD -",
            "refused run console 5 not*base64 -",
            "refused start console bad;name QUJD -",
            "refused stop clipboard",
            "refused sessions now",
            "refused",
            "refused delete everything",
            "refused run console 5 QUJD",
        ],
        "{said}"
    );
}

/// "console" is the session at Windows' console when it has a helper, or else the lowest-numbered
/// session with one that someone is using, as by Remote Desktop, and only then one that was left
/// disconnected. A number names only a session with a helper.
#[test]
fn console_means_the_console_or_the_lowest_session_in_use_with_a_helper() {
    let Some(said) = with_broker(
        "function Choose($Which, [int[]]$Helped, [int[]]$Active, $Console) {
            $list = [System.Collections.Generic.List[int]]::new()
            $Helped | ForEach-Object { $list.Add($_) }
            $using = [System.Collections.Generic.List[int]]::new()
            $Active | ForEach-Object { $using.Add($_) }
            [Guesthouse.Protocol]::Choose($Which, $list, $using, $Console)
        }
        Choose 'console' @(1, 2) @(2) 2
        Choose 'console' @(3, 1) @(1, 3) 5
        Choose 'console' @(1, 3) @(3) 2
        Choose 'console' @(4, 3) @() 2
        Choose 'console' @() @(1) 1
        Choose '3' @(1, 3) @() 1
        Choose '4' @(1) @(1) 1
        Choose 'all' @(1) @(1) 1",
    ) else {
        return;
    };
    assert_eq!(said.lines(), ["2", "1", "3", "3", "-1", "3", "-1", "-1"], "{said}");
}

/// Lines end at a newline, with a carriage return before it dropped; a line past the most, or one
/// the other end never finished, is none.
#[test]
fn a_line_is_read_whole_and_no_longer_than_the_most() {
    let Some(said) = with_broker(
        "function Lines([string]$Text, [int]$Most) {
            $reader = [Guesthouse.LineReader]::new([IO.MemoryStream]::new([Text.Encoding]::UTF8.GetBytes($Text)), $Most)
            while ($null -ne ($line = $reader.ReadLine(1000))) { \"[$line]\" }
            'end'
        }
        Lines \"hello first`r`nrun 1 QUJD -`n`nhalf\" 100
        Lines \"short`n$('x' * 50)`nafter`n\" 20",
    ) else {
        return;
    };
    assert_eq!(said.lines(), ["[hello first]", "[run 1 QUJD -]", "[]", "end", "[short]", "end"], "{said}");
}

/// The agent's side, with the service's answers stood in: each request it sent, and what Task
/// Scheduler was asked.
fn client(answers: &str, command: &str) -> Option<Said> {
    let shell = shell()?;
    let said = run(
        shell,
        &format!(
            "$ErrorActionPreference = 'Stop'
            . {client}
            $global:answers = [System.Collections.Queue]::new()
            {answers}
            function Send-SessionRequest([string]$Request) {{ \"asked $Request\" | Write-Host; $global:answers.Dequeue() }}
            function Get-ItemProperty {{ [pscustomobject]@{{ GuesthouseSession = '\"C:\\Program Files\\Guesthouse\\guesthouse-session-0123.exe\"' }} }}
            function New-ScheduledTaskAction($Execute, $Argument) {{ \"$Execute $Argument\" }}
            function New-ScheduledTaskPrincipal($UserId, $LogonType) {{ \"$UserId $LogonType\" }}
            function New-ScheduledTaskSettingsSet {{ 'settings' }}
            function Register-ScheduledTask($TaskName, $Action, $Principal, $Settings, [switch]$Force, $ErrorAction) {{ Write-Host \"register $TaskName runs $Action as $Principal\" }}
            function Start-ScheduledTask($TaskName, $ErrorAction) {{ Write-Host \"start $TaskName\" }}
            function Unregister-ScheduledTask($TaskName, [switch]$Confirm, $ErrorAction) {{ Write-Host \"unregister $TaskName\" }}
            function Start-Sleep {{ }}
            {command}",
            client = quote(&guest_script("session.ps1")),
        ),
    );
    assert_eq!(said.code, Some(0), "{said}");
    Some(said)
}

/// Standard Base64, padded, as .NET writes it.
fn base64(text: &str) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in text.as_bytes().chunks(3) {
        let bits =
            chunk.iter().enumerate().fold(0u32, |all, (at, byte)| all | u32::from(*byte) << (16 - 8 * at));
        for at in 0..4 {
            let letter =
                if at <= chunk.len() { LETTERS[(bits >> (18 - 6 * at) & 63) as usize] } else { b'=' };
            out.push(char::from(letter));
        }
    }
    out
}

/// A script goes to the service with PowerShell's arguments and its input in Base64, and the
/// answer says whose session ran it, how it ended and what it wrote.
#[test]
fn a_script_goes_to_the_service_and_its_answer_comes_back() {
    let answer = format!("ok 2 {} 0 {}", base64("PC\\ana"), base64("screen 1920x1080\r\n"));
    let Some(said) = client(
        &format!("$global:answers.Enqueue('{answer}')"),
        "$r = Invoke-SessionScript -File 'C:\\Program Files\\Guesthouse\\display.ps1' -Seconds 25 -Text 'key'
        \"session $($r.Session) user $($r.User) code $($r.Code) said $($r.Output.Trim())\"",
    ) else {
        return;
    };
    let arguments = base64(
        "-NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"C:\\Program Files\\Guesthouse\\display.ps1\"",
    );
    assert_eq!(
        said.lines(),
        [
            format!("asked run console 25000 {arguments} {}", base64("key")),
            "session 2 user PC\\ana code 0 said screen 1920x1080".to_owned(),
        ],
        "{said}"
    );
}

/// With no session's helper connected, as at the start that installs it, the helper is started as
/// the user of each session that has someone in it and none, with /late, and the request is asked
/// again. The task that started it goes, and the helper goes on.
#[test]
fn a_session_with_nobody_helping_gets_its_helper_started_first() {
    let sessions = "sessions\n1\tactive\tPC\\ana\tconsole\t-\n3\tdisconnected\tPC\\bo\t-\t-\n4\tactive\tPC\\cy\t-\thelper";
    let after = "sessions\n1\tactive\tPC\\ana\tconsole\thelper\n3\tdisconnected\tPC\\bo\t-\thelper";
    let answer = format!("ok 1 {} 0 {}", base64("PC\\ana"), base64("mapped"));
    let Some(said) = client(
        &format!(
            "foreach ($a in 'none', \"{sessions}\", \"{after}\", \"{after}\", '{answer}') {{ $global:answers.Enqueue($a) }}"
        ),
        "$r = Invoke-SessionCommand 'net use' -Seconds 20
        \"user $($r.User) said $($r.Output)\"",
    ) else {
        return;
    };
    let lines = said.lines();
    let program = "C:\\Program Files\\Guesthouse\\guesthouse-session-0123.exe /late";
    assert_eq!(lines[1], "asked sessions", "{said}");
    assert_eq!(
        lines[2..9],
        [
            format!("register guesthouse-session-start runs {program} as PC\\ana Interactive"),
            "start guesthouse-session-start".to_owned(),
            "asked sessions".to_owned(),
            "unregister guesthouse-session-start".to_owned(),
            format!("register guesthouse-session-start runs {program} as PC\\bo Interactive"),
            "start guesthouse-session-start".to_owned(),
            "asked sessions".to_owned(),
        ],
        "{said}"
    );
    assert_eq!(lines[9], "unregister guesthouse-session-start", "{said}");
    assert!(lines[10].starts_with("asked run console 20000 "), "asked again: {said}");
    assert_eq!(lines[11], "user PC\\ana said mapped", "{said}");
}

/// Nobody signed in: nothing to start a helper for, and nothing comes back.
#[test]
fn with_nobody_signed_in_nothing_runs() {
    let Some(said) = client(
        "foreach ($a in 'none', 'sessions') { $global:answers.Enqueue($a) }",
        "$r = Invoke-SessionScript -File 'C:\\Program Files\\Guesthouse\\setmode.ps1'
        \"nothing $($null -eq $r)\"",
    ) else {
        return;
    };
    assert_eq!(said.lines()[1..], ["asked sessions", "nothing True"], "{said}");
}

/// The account a task of the user's is for: the console's, or with nobody there the lowest session's
/// that someone is using, then the lowest left disconnected, whether or not its helper is connected.
#[test]
fn the_session_user_is_the_consoles_or_else_the_lowest_sessions_in_use() {
    let Some(said) = client(
        "$global:answers.Enqueue(\"sessions`n3`tactive`tPC\\bo`t-`thelper`n2`tactive`tPC\\ana`tconsole`t-\")
        $global:answers.Enqueue(\"sessions`n1`tdisconnected`tPC\\cy`t-`t-`n3`tactive`tPC\\bo`t-`thelper\")
        $global:answers.Enqueue(\"sessions`n4`tdisconnected`tPC\\dee`t-`t-`n2`tdisconnected`tPC\\cy`t-`thelper\")
        $global:answers.Enqueue('sessions')",
        "Get-SessionUser; Get-SessionUser; Get-SessionUser; \"nobody $($null -eq (Get-SessionUser))\"",
    ) else {
        return;
    };
    let answers: Vec<_> = said.lines().into_iter().filter(|line| !line.starts_with("asked")).collect();
    assert_eq!(answers, ["PC\\ana", "PC\\bo", "PC\\cy", "nobody True"], "{said}");
}

/// A script that goes on running is started under its name in the console's session, with its key as
/// what it reads first, and is ended by that name in every session, after its grace.
#[test]
fn a_helper_is_started_by_name_with_its_key_and_stopped_by_name() {
    let answer = format!("ok 1 {} 4242 {}", base64("PC\\ana"), base64("started"));
    let Some(said) = client(
        &format!("$global:answers.Enqueue('{answer}'); $global:answers.Enqueue('stopped 1')"),
        "$r = Start-SessionScript -Name clipboard -File 'C:\\Program Files\\Guesthouse\\clipboard.ps1' -Text 'k3y' -Sta
        \"process $($r.Code)\"
        Stop-SessionScript clipboard 2000",
    ) else {
        return;
    };
    let arguments = base64(
        "-NoProfile -NonInteractive -ExecutionPolicy Bypass -STA -File \"C:\\Program Files\\Guesthouse\\clipboard.ps1\"",
    );
    assert_eq!(
        said.lines(),
        [
            format!("asked start console clipboard {arguments} {}", base64("k3y")),
            "process 4242".to_owned(),
            "asked stop clipboard 2000".to_owned(),
            "stopped 1".to_owned(),
        ],
        "{said}"
    );
}

/// PowerShell writes its errors and its progress on a redirected error stream as CLIXML: what a script
/// in a session wrote comes back with the errors' text and without the progress, and other text on the
/// error stream as it came.
#[test]
fn errors_written_as_clixml_come_back_as_text() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let written = scratch.path("errors.txt");
    fs::write(
        &written,
        "#< CLIXML\r\n<Objs Version=\"1.1.0.1\" xmlns=\"http://schemas.microsoft.com/powershell/2004/04\">\
         <Obj S=\"progress\" RefId=\"0\"><TN RefId=\"0\"><T>System.Management.Automation.PSCustomObject</T></TN>\
         <MS><PR N=\"Record\"><AV>Preparing modules for first use.</AV></PR></MS></Obj>\
         <S S=\"Error\">Get-Item : no &lt;such&gt; file &amp; no _x0027_way_x0027__x000D__x000A_</S>\
         <S S=\"Error\">    + at line 1_x000D__x000A_</S></Objs>\r\n",
    )
    .unwrap();
    let said = run(
        shell,
        &format!(
            "$ErrorActionPreference = 'Stop'
            if ($PSVersionTable.PSEdition -eq 'Desktop') {{
                Add-Type -Path {helper} -ReferencedAssemblies System.Core
            }} else {{
                Add-Type -Path {helper}
            }}
            [Guesthouse.Clixml]::Errors((Get-Content -Raw -LiteralPath {written}))
            [Guesthouse.Clixml]::Errors(\"plain`r`n\")",
            helper = quote(&guest_script("session-helper.cs")),
            written = quote(&written),
        ),
    );
    assert_eq!(said.code, Some(0), "{said}");
    assert_eq!(said.lines(), ["Get-Item : no <such> file & no 'way'", "    + at line 1", "plain"], "{said}");
}
