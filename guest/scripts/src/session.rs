//! The agent's way to the users' sessions: the service's side of the pipes, session-broker.cs with
//! session-pipes.cs and session-windows.cs, as far as it goes without Windows (what it takes from the
//! agent, which session that names, and how it reads lines), and the agent's side, session.ps1, with
//! the service stood in, and how the agent and the viewer's helpers show each other they have a
//! helper's key (helper-link.ps1).

use crate::{Said, Scratch, guest_script, quote, run, service_base_stand_in, shell};
use guesthouse_remote_view_core::ctl_wire::base64_encode;
use std::fs;

/// Runs `command` after compiling the service's sources, with a stand-in for ServiceBase.
fn with_broker(command: &str) -> Option<Said> {
    let shell = shell()?;
    let scratch = Scratch::new();
    let stand = service_base_stand_in(&scratch);
    let said = run(
        shell,
        &format!(
            "$ErrorActionPreference = 'Stop'
            if ($PSVersionTable.PSEdition -eq 'Desktop') {{
                Add-Type -Path {service}, {broker}, {pipes}, {windows}, {controller} -ReferencedAssemblies System.ServiceProcess, System.Core
            }} else {{
                Add-Type -Path {service}, {broker}, {pipes}, {windows}, {controller}, {stand}
            }}
            {command}",
            service = quote(&guest_script("agent-service.cs")),
            broker = quote(&guest_script("session-broker.cs")),
            pipes = quote(&guest_script("session-pipes.cs")),
            windows = quote(&guest_script("session-windows.cs")),
            controller = quote(&guest_script("serial-controller.cs")),
            stand = quote(&stand),
        ),
    );
    assert_eq!(said.code, Some(0), "{said}");
    Some(said)
}

/// What the service takes from the agent, and the command each makes for a helper, with how long the
/// agent waits for a run or a start in all. Anything else, or anything with a word that isn't Base64
/// where Base64 goes, or a run or a start without that wait, is turned away.
#[test]
fn the_service_takes_only_the_agents_own_requests() {
    let Some(said) = with_broker(
        "foreach ($line in @(
                'sessions', 'quit', 'run console 5000 QUJD - 70000', 'start 3 clipboard QUJD SEVZ 21000', 'stop clipboard 2000',
                'run console -5 QUJD - 9', 'run console 5 not*base64 - 9', 'start console bad;name QUJD - 9', 'stop clipboard',
                'sessions now', '', 'delete everything', 'run console 5 QUJD', 'run console 5000 QUJD -',
                'start 3 clipboard QUJD SEVZ 0', 'start 3 clipboard QUJD SEVZ soon')) {
            $request = [Guesthouse.Protocol]::Parse($line)
            if ($request) { \"$($request.Verb)|$($request.Target)|$($request.Command)|$($request.Wait)|$($request.Within)\" } else { \"refused $line\" }
        }",
    ) else {
        return;
    };
    assert_eq!(
        said.lines(),
        [
            "sessions|||0|0",
            "quit|||0|0",
            "run|console|run 5000 QUJD -|5000|70000",
            "start|3|start clipboard QUJD SEVZ|25000|21000",
            "stop||stop clipboard 2000|2000|0",
            "refused run console -5 QUJD - 9",
            "refused run console 5 not*base64 - 9",
            "refused start console bad;name QUJD - 9",
            "refused stop clipboard",
            "refused sessions now",
            "refused",
            "refused delete everything",
            "refused run console 5 QUJD",
            "refused run console 5000 QUJD -",
            "refused start 3 clipboard QUJD SEVZ 0",
            "refused start 3 clipboard QUJD SEVZ soon",
        ],
        "{said}"
    );
}

/// "console" is the session at Windows' console when someone is signed in to it, or else the
/// lowest-numbered one someone is using, as by Remote Desktop, and only then one that was left
/// disconnected, whether or not a helper is connected in it yet: Windows says which, and the service
/// then starts the helper there if it has none, so after a switch of users the request goes to the
/// user now at the console. A number names only a session someone is signed in to.
#[test]
fn console_means_the_console_or_the_lowest_session_in_use() {
    let Some(said) = with_broker(
        "function Choose($Which, [int[]]$SignedIn, [int[]]$Active, $Console) {
            $list = [System.Collections.Generic.List[int]]::new()
            $SignedIn | ForEach-Object { $list.Add($_) }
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

/// The console's work is due once each time a session comes to the console, in that session: at a
/// sign-in there, with its helper's first hello, and at a switch of user or a session moved there,
/// at once when its helper is there or else at that helper's hello. A session that isn't at the
/// console never has it, nor does a helper that connects again after the service started again, or
/// one started again in a session whose turn was had. A hello and Windows' word of the same arrival
/// give one turn, whichever comes first; a turn whose helper went before the work ran goes to the
/// session's next helper.
#[test]
fn the_consoles_work_is_due_once_each_time_a_session_comes_to_the_console() {
    let Some(said) = with_broker(
        "$turns = [Guesthouse.ConsoleTurns]::new()
        'signed in at the console: ' + $turns.Hello(1, 10, $true, 1)
        'its helper started again: ' + $turns.Hello(1, 10, $true, 1)
        'by Remote Desktop: ' + $turns.Hello(3, 30, $true, 1)
        $turns.Disconnected(1)
        'moved to the console: ' + $turns.Connected(3, $true, 30)
        'its helper started again there: ' + $turns.Hello(3, 30, $true, 3)
        $turns.Disconnected(3)
        'back to the first: ' + $turns.Connected(1, $true, 10)
        $turns.Disconnected(1)
        'a switch to a new sign-in: ' + $turns.Connected(2, $false, 0)
        'its helper: ' + $turns.Hello(2, 20, $true, 2)
        'its helper killed and started: ' + $turns.Hello(2, 20, $true, 2)
        $turns.Disconnected(2)
        'moved there with no helper: ' + $turns.Connected(3, $false, 0)
        'that helper, connecting again: ' + $turns.Hello(3, 30, $false, 3)
        $turns.Clear()
        'after the service started again: ' + $turns.Hello(1, 10, $false, 1)
        'and its helper started again: ' + $turns.Hello(1, 10, $true, 1)
        'a new logon in the same session: ' + $turns.Hello(1, 11, $true, 1)
        $turns.Disconnected(1)
        'a sign-in whose hello came first: ' + $turns.Hello(4, 40, $true, 4)
        'then Windows said it came: ' + $turns.Connected(4, $true, 40)
        'Windows said so twice: ' + $turns.Connected(4, $true, 40)
        $turns.Disconnected(4)
        'away and back: ' + $turns.Connected(4, $true, 40)
        $lost = $turns.Given
        $turns.Missed($lost)
        'its helper went first, the next one: ' + $turns.Hello(4, 40, $false, 4)
        $turns.Missed($lost)
        'a turn lost before that one: ' + $turns.Hello(4, 40, $true, 4)",
    ) else {
        return;
    };
    assert_eq!(
        said.lines(),
        [
            "signed in at the console: True",
            "its helper started again: False",
            "by Remote Desktop: False",
            "moved to the console: True",
            "its helper started again there: False",
            "back to the first: True",
            "a switch to a new sign-in: False",
            "its helper: True",
            "its helper killed and started: False",
            "moved there with no helper: False",
            "that helper, connecting again: True",
            "after the service started again: False",
            "and its helper started again: False",
            "a new logon in the same session: True",
            "a sign-in whose hello came first: True",
            "then Windows said it came: False",
            "Windows said so twice: False",
            "away and back: True",
            "its helper went first, the next one: True",
            "a turn lost before that one: False",
        ],
        "{said}"
    );
}

/// Lines end at a newline, with a carriage return before it dropped; a line past the most, or one
/// the other end never finished, is none.
#[test]
fn a_line_is_read_whole_and_no_longer_than_the_most() {
    let Some(said) = with_broker(
        "function Lines([string]$Text, [int]$Most) {
            $reader = [Guesthouse.LineReader]::new([IO.MemoryStream]::new([Text.Encoding]::UTF8.GetBytes($Text)))
            while ($null -ne ($line = $reader.ReadLine(1000, $Most))) { \"[$line]\" }
            'end'
        }
        Lines \"hello first`r`nrun 1 QUJD -`n`nhalf\" 100
        Lines \"short`n$('x' * 50)`nafter`n\" 20",
    ) else {
        return;
    };
    assert_eq!(said.lines(), ["[hello first]", "[run 1 QUJD -]", "[]", "end", "[short]", "end"], "{said}");
}

/// The agent's side, with the service's answers stood in: each request it sent.
fn client(answers: &str, command: &str) -> Option<Said> {
    let shell = shell()?;
    let said = run(
        shell,
        &format!(
            "$ErrorActionPreference = 'Stop'
            . {client}
            $global:answers = [System.Collections.Queue]::new()
            {answers}
            function Send-SessionRequest([string]$Request, [int]$Milliseconds) {{ \"asked $Request\" | Write-Host; $global:answers.Dequeue() }}
            function Start-Sleep {{ }}
            {command}",
            client = quote(&guest_script("session.ps1")),
        ),
    );
    assert_eq!(said.code, Some(0), "{said}");
    Some(said)
}

fn base64(text: &str) -> String {
    base64_encode(text.as_bytes())
}

/// A script goes to the service with PowerShell's arguments and its input in Base64, and how long the
/// agent waits for it, its own time and the most the service may take to reach the session; the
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
            format!("asked run console 25000 {arguments} {} 90000", base64("key")),
            "session 2 user PC\\ana code 0 said screen 1920x1080".to_owned(),
        ],
        "{said}"
    );
}

/// Nobody signed in: the service says so, nothing runs, and the answer says it was nobody. The agent
/// asks once, as the service itself starts a session's helper where there is none.
#[test]
fn with_nobody_signed_in_nothing_runs() {
    let Some(said) = client(
        "$global:answers.Enqueue('none')",
        "$r = Invoke-SessionScript -File 'C:\\Program Files\\Guesthouse\\setmode.ps1'
        \"nothing $(-not $r.Ran) nobody $($r.Nobody) $($r.Trouble)\"",
    ) else {
        return;
    };
    let lines = said.lines();
    assert_eq!(lines.len(), 2, "{said}");
    assert!(lines[0].starts_with("asked run console 30000 "), "{said}");
    assert_eq!(lines[1], "nothing True nobody True nobody is logged in", "{said}");
}

/// Each of the service's answers but nobody signed in says why nothing ran, and whether the request
/// may have reached the session all the same, as only one that went on and wasn't answered may.
#[test]
fn each_answer_says_why_nothing_ran_and_whether_it_may_have() {
    let Some(said) = client(
        "",
        &format!(
            "foreach ($answer in 'late', 'unreached {}', 'lost', 'refused', '', 'ok 1 {} 5 {}') {{
                $r = ConvertFrom-SessionAnswer $answer
                \"[$answer] ran $($r.Ran) nobody $($r.Nobody) may have run $($r.MayHaveRun): $($r.Trouble)$($r.Output)\"
            }}",
            base64("its helper didn't connect"),
            base64("PC\\ana"),
            base64("done")
        ),
    ) else {
        return;
    };
    let lines = said.lines();
    assert_eq!(lines.len(), 6, "{said}");
    let why: Vec<_> = lines.iter().map(|line| line.split_once("] ").unwrap().1).collect();
    assert_eq!(
        why,
        [
            "ran False nobody False may have run False: its time ran out before it reached the session",
            "ran False nobody False may have run False: the session's helper wasn't there: its helper didn't connect",
            "ran False nobody False may have run True: the session's helper didn't answer",
            "ran False nobody False may have run False: the service refused it",
            "ran False nobody False may have run True: the service didn't answer",
            "ran True nobody False may have run True: done",
        ],
        "{said}"
    );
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
        \"process $((ConvertFrom-SessionAnswer $r).Code)\"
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
            format!("asked start console clipboard {arguments} {} 90000", base64("k3y")),
            "process 4242".to_owned(),
            "asked stop clipboard 2000".to_owned(),
            "stopped 1".to_owned(),
        ],
        "{said}"
    );
}

/// A viewer's helper is started with a key made in the guest, which goes to it as what it reads
/// first and is kept for the agent, and is told to the host only when asked. The start says
/// "started" only once the very process it started listens on the helper's port, and goes to the
/// service with the time left of the host's wait. One that failed has no key kept, and is ended when
/// it may have reached the session: not when the service didn't pass it on, or the helper refused it.
#[test]
fn a_viewer_helper_starts_with_a_new_key_and_counts_once_it_listens() {
    let scratch = Scratch::new();
    let keys = scratch.path("keys");
    let ok = format!("ok 1 {} 4242 {}", base64("PC\\ana"), base64(""));
    let refused = format!("ok 1 {} 0 {}", base64("PC\\ana"), base64("no such file"));
    let Some(said) = client(
        &format!(
            "foreach ($a in '{ok}', '{ok}', 'none', '{refused}', 'late', 'lost', 'stopped 0', '{ok}', 'stopped 1') {{ \
             $global:answers.Enqueue($a) }}"
        ),
        &format!(
            "$HelperKeys = {keys}
            $env:ProgramFiles = 'PF'
            function New-HelperKeys {{ [void](New-Item -ItemType Directory -Force -Path $HelperKeys) }}
            $global:all = @()
            function Send-SessionRequest([string]$Request, [int]$Milliseconds) {{
                $global:asked = $Request; $global:all += ($Request -split ' ')[0..1] -join ' '; $global:answers.Dequeue()
            }}
            $global:polls = 0
            function Get-NetTCPConnection($State, $LocalPort, $ErrorAction) {{
                $global:polls++
                if ($global:polls -ge 2) {{ [pscustomobject]@{{ OwningProcess = $global:listening; LocalPort = $LocalPort }} }}
            }}
            function Get-Process($Id, $ErrorAction) {{ if ($Id -eq 4242 -and -not $global:gone) {{ 'running' }} }}
            function Sent {{ [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String(($global:asked -split ' ')[-2])) }}
            $global:listening = 4242
            \"clipboard: $(Start-ViewerHelper -Name clipboard -Port 8766 -Deadline (New-HelperDeadline 20) -Sta)\"
            \"asked: $(($global:asked -split ' ')[0..2] -join ' ') within $([int]($global:asked -split ' ')[-1] -in 10000..11000)\"
            $kept = [IO.File]::ReadAllText((Join-Path $HelperKeys 'clipboard.key'))
            \"kept the key it sent: $($kept -eq (Sent) -and $kept -match '^[0-9a-f]{{32}}$')\"
            \"the agent's key: $((Get-ViewerHelperKey clipboard) -eq $kept)\"
            $global:polls = 0
            $told = Start-ViewerHelper -Name files -Port 8767 -Sta -Tell
            $want = 'started ' + (Sent)
            \"files told its key: $($told -eq $want)\"
            \"nobody: $(Start-ViewerHelper -Name window-size -Port 8768)\"
            \"refused: $(Start-ViewerHelper -Name window-size -Port 8768)\"
            \"late: $(Start-ViewerHelper -Name window-size -Port 8768)\"
            \"lost: $(Start-ViewerHelper -Name window-size -Port 8768)\"
            $global:polls = 0
            $global:listening = 7
            $global:gone = $true
            \"another listens: $(Start-ViewerHelper -Name window-size -Port 8768)\"
            \"no key kept: $(-not (Test-Path -LiteralPath (Join-Path $HelperKeys 'window-size.key')))\"
            \"no time: $(Start-ViewerHelper -Name window-size -Port 8768 -Deadline ([pscustomobject]@{{ Clock = [Diagnostics.Stopwatch]::StartNew(); Milliseconds = 4500 }}))\"
            $global:all -join ', '",
            keys = quote(&keys),
        ),
    ) else {
        return;
    };
    let arguments = base64(
        "-NoProfile -NonInteractive -ExecutionPolicy Bypass -STA -File \"PF/Guesthouse\\clipboard.ps1\"",
    );
    let lines = said.lines();
    assert_eq!(
        lines,
        [
            "clipboard: started",
            "asked: start console clipboard within True",
            "kept the key it sent: True",
            "the agent's key: True",
            "files told its key: True",
            "nobody: nobody is logged in",
            "refused: not started: no such file",
            "late: not started: its time ran out before it reached the session",
            "lost: not started: the session's helper didn't answer",
            "another listens: not listening",
            "no key kept: True",
            "no time: not started: no time left",
            "start console, start console, start console, start console, start console, start console, \
             stop window-size, start console, stop window-size",
        ],
        "{said} {arguments}"
    );
}

/// A viewer's helper's key goes, then the helper is ended through the sessions' helpers, and then any
/// PowerShell still running its script from either folder, as one a task of a guest from before
/// started. Others are left.
#[test]
fn a_viewer_helper_is_stopped_wherever_it_runs() {
    let scratch = Scratch::new();
    let keys = scratch.path("keys");
    fs::create_dir_all(&keys).unwrap();
    fs::write(keys.join("clipboard.key"), "k").unwrap();
    fs::write(keys.join("files.key"), "k").unwrap();
    let Some(said) = client(
        "$global:answers.Enqueue('stopped 0')",
        &format!(
            "$HelperKeys = {keys}
            $global:ended = @()
            function Get-CimInstance($ClassName, $Filter, $ErrorAction) {{
                foreach ($p in @(
                        @(11, 'powershell.exe -NoProfile -STA -ExecutionPolicy Bypass -File \"C:\\Program Files\\Guesthouse\\clipboard.ps1\"'),
                        @(12, 'powershell.exe -File C:\\gpupv\\clipboard.ps1'),
                        @(13, 'powershell.exe -File \"C:\\Program Files\\Guesthouse\\clipboard-ask.ps1\"'),
                        @(14, 'powershell.exe -File \"C:\\Program Files\\Guesthouse\\files.ps1\"'),
                        @(15, 'powershell.exe -File \"C:\\Users\\ana\\clipboard.ps1\"'))) {{
                    [pscustomobject]@{{ ProcessId = $p[0]; CommandLine = $p[1] }}
                }}
            }}
            function Stop-Process($Id, [switch]$Force, $ErrorAction) {{ $global:ended += $Id }}
            function Get-Process($Id, $ErrorAction) {{ if ($Id -notin $global:ended) {{ 'running' }} }}
            Stop-ViewerHelper clipboard
            \"ended $($global:ended -join ' ')\"
            \"keys left: $(Get-ViewerHelperKey clipboard)$(Get-ViewerHelperKey files)\"",
            keys = quote(&keys),
        ),
    ) else {
        return;
    };
    assert_eq!(said.lines(), ["asked stop clipboard 0", "ended 11 12", "keys left: k"], "{said}");
}

/// Each end of a connection to a viewer's helper shows the other it has the key without sending it,
/// with HMAC-SHA256 as RFC 4231 has it, the same as the app's and the C# helpers'. A caller with
/// another key gets nothing said to it, and a program that took the port, not having the key, can't
/// answer for the helper, so the caller says nothing more to it; nor can it hold the caller up past
/// its deadline or fill it up, by a line that never ends, whether it comes slowly or all at once, or
/// a line or an answer over the most, however it comes.
#[test]
fn a_caller_and_a_helper_each_show_they_have_the_key() {
    let Some(shell) = shell() else { return };
    let said = run(
        shell,
        &format!(
            "$ErrorActionPreference = 'Stop'
            $link = {link}
            . $link
            Get-HelperProof 'Jefe' 'what do ya want for nothing?'
            \"same: $(Test-HelperProof 'k' 'text' (Get-HelperProof 'k' 'text')) other: $(Test-HelperProof 'k' 'text' (Get-HelperProof 'k2' 'text'))\"
            function Serve([string]$Script, [string]$Key) {{
                $listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
                $listener.Start()
                $global:ps = [powershell]::Create()
                [void]$global:ps.AddScript($Script).AddArgument($listener).AddArgument($Key).AddArgument($link)
                $global:job = $global:ps.BeginInvoke()
                $listener.LocalEndpoint.Port
            }}
            function Served {{ $global:ps.EndInvoke($global:job); $global:ps.Dispose() }}
            $helper = 'param($listener, $key, $link)
                . $link
                $link = New-HelperLink $listener.AcceptTcpClient() 5000
                if (Confirm-HelperCaller $link $key) {{
                    [void](Send-HelperText $link \"got $(Read-HelperLine $link)`n\")
                    \"helper: let in\"
                }} else {{
                    \"helper: refused\"
                }}
                $link.Client.Dispose()
                $listener.Stop()'
            $squatter = 'param($listener, $key, $link)
                . $link
                $link = New-HelperLink $listener.AcceptTcpClient() 5000
                [void](Send-HelperText $link \"0123456789abcdef0123456789abcdef`n\")
                \"squatter heard $(@((Read-HelperLine $link).Split(\" \")).Count) words\"
                [void](Send-HelperText $link \"$(\"a\" * 64)`n\")
                \"squatter heard next: $($null -eq (Read-HelperLine $link))\"
                $link.Client.Dispose()
                $listener.Stop()'
            $flood = 'param($listener, $key, $link)
                $client = $listener.AcceptTcpClient()
                $stream = $client.GetStream()
                $chunk = [byte[]]::new(65536)
                try {{ for ($i = 0; $i -lt 64; $i++) {{ $stream.Write($chunk, 0, $chunk.Length) }} }} catch {{ }}
                $client.Dispose()
                $listener.Stop()'
            $long = 'param($listener, $key, $link)
                $client = $listener.AcceptTcpClient()
                $stream = $client.GetStream()
                $line = [Text.Encoding]::ASCII.GetBytes((\"0\" * 5000) + \"`n\")
                try {{ $stream.Write($line, 0, $line.Length); Start-Sleep -Milliseconds 1500 }} catch {{ }}
                $client.Dispose()
                $listener.Stop()'
            $closing = 'param($listener, $key, $link)
                $client = $listener.AcceptTcpClient()
                $stream = $client.GetStream()
                $text = [Text.Encoding]::ASCII.GetBytes(\"short`n\" + (\"0\" * 5000) + \"`n\" + (\"b\" * 5000))
                $stream.Write($text, 0, $text.Length)
                $client.Dispose()
                $listener.Stop()'
            $trickle = 'param($listener, $key, $link)
                $client = $listener.AcceptTcpClient()
                $stream = $client.GetStream()
                try {{ for ($i = 0; $i -lt 30; $i++) {{ $stream.WriteByte(97); Start-Sleep -Milliseconds 100 }} }} catch {{ }}
                $client.Dispose()
                $listener.Stop()'
            $port = Serve $helper 'k1'
            $got = Connect-ViewerHelper $port 'k1'
            [void](Send-HelperText $got \"get`n\")
            \"caller: $(Read-HelperLine $got)\"
            $got.Client.Dispose()
            Served
            $port = Serve $helper 'k1'
            \"another key: $($null -eq (Connect-ViewerHelper $port 'k2'))\"
            Served
            $port = Serve $squatter ''
            \"squatter: $($null -eq (Connect-ViewerHelper $port 'k1'))\"
            Served
            foreach ($name in 'flood', 'long', 'trickle') {{
                $port = Serve (Get-Variable $name -ValueOnly) ''
                $clock = [Diagnostics.Stopwatch]::StartNew()
                $none = $null -eq (Connect-ViewerHelper $port 'k1' 1000)
                \"${{name}}: $none in time: $($clock.ElapsedMilliseconds -lt 2000)\"
                Served
            }}
            # All of it there before the first read, so what follows the first line is read with it.
            foreach ($case in 'a line of 256', 'the rest of 256', 'the rest of 10007') {{
                $port = Serve $closing ''
                $client = [Net.Sockets.TcpClient]::new()
                $client.Connect('127.0.0.1', $port)
                Start-Sleep -Milliseconds 300
                $read = New-HelperLink $client 2000
                $first = Read-HelperLine $read
                $most = [int]($case -split ' ')[-1]
                $then = if ($case -like 'a line*') {{ Read-HelperLine $read $most }} else {{ Read-HelperRest $read $most }}
                \"after $first, $case`: $(\"$then\".Length)\"
                $client.Dispose()
                Served
            }}",
            link = quote(&guest_script("helper-link.ps1")),
        ),
    );
    assert_eq!(said.code, Some(0), "{said}");
    assert_eq!(
        said.lines(),
        [
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
            "same: True other: False",
            "caller: got get",
            "helper: let in",
            "another key: True",
            "helper: refused",
            "squatter: True",
            "squatter heard 2 words",
            "squatter heard next: True",
            "flood: True in time: True",
            "long: True in time: True",
            "trickle: True in time: True",
            "after short, a line of 256: 0",
            "after short, the rest of 256: 0",
            "after short, the rest of 10007: 10001",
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
                Add-Type -Path {helper}, {controller} -ReferencedAssemblies System.Core
            }} else {{
                Add-Type -Path {helper}, {controller}
            }}
            [Guesthouse.Clixml]::Errors((Get-Content -Raw -LiteralPath {written}))
            [Guesthouse.Clixml]::Errors(\"plain`r`n\")",
            helper = quote(&guest_script("session-helper.cs")),
            controller = quote(&guest_script("serial-controller.cs")),
            written = quote(&written),
        ),
    );
    assert_eq!(said.code, Some(0), "{said}");
    assert_eq!(said.lines(), ["Get-Item : no <such> file & no 'way'", "    + at line 1", "plain"], "{said}");
}
