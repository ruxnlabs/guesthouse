//! The agent's way to the users' sessions: its side, session.ps1, with the service stood in, and
//! how the agent and the viewer's helpers show each other they have a helper's key (helper-link.ps1).
//! The service's side is guesthouse-guest.exe's, with tests of its own.

use crate::{Said, Scratch, guest_script, quote, run, shell};
use guesthouse_remote_view_core::ctl_wire::base64_encode;
use std::fs;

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
