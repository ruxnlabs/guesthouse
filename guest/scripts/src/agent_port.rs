//! The agent's lines on its serial port, in guest/windows/agent.ps1: the block between its
//! `port requests` markers, run on its own, as the rest of the script starts the agent, and the
//! port's reader, compiled by the shell under test, as Windows PowerShell's compiler takes C# 5 and
//! nothing newer. The host's side of the lines is linux/app-core/src/agent_port.rs.

use crate::{Said, Scratch, guest_script, quote, run, shell};
use std::fs;
use std::path::PathBuf;

const BEGIN: &str = "# port requests: begin";
const END: &str = "# port requests: end";
const ID: &str = "0123456789abcdef";
const TOKEN: &str = "0123456789abcdef0123456789abcdef";
/// The most of an answer the host takes, as `MOST_ANSWER` in the host's agent.rs.
const MOST_ANSWER: usize = 4 << 20;

/// The block, in a file of its own, with what each test runs after it.
struct Block {
    shell: &'static str,
    file: PathBuf,
    _scratch: Scratch,
}

impl Block {
    fn new(shell: &'static str) -> Self {
        let text = fs::read_to_string(guest_script("agent.ps1")).unwrap();
        let start = text.find(BEGIN).expect("the agent marks where its port's block begins");
        let end = text.find(END).expect("and where it ends");
        let scratch = Scratch::new();
        let file = scratch.path("port.ps1");
        fs::write(&file, &text[start..end + END.len()]).unwrap();
        Self { shell, file, _scratch: scratch }
    }

    /// What the agent makes of each line in turn, from one state, as `hello ID`, `refused ID`,
    /// `run ID SCRIPT` or `nothing`.
    fn read(&self, lines: &[&str]) -> Vec<String> {
        let lines: Vec<String> = lines.iter().map(|line| format!("'{}'", line.replace('\'', "''"))).collect();
        let said = self.run(&format!(
            "$state = [pscustomobject]@{{ Hello = $null }}
            foreach ($line in @({})) {{
                $request = Read-PortLine -Line $line -State $state -Token '{TOKEN}'
                if ($null -eq $request) {{ 'nothing' }}
                elseif ($null -ne $request.Say) {{ $request.Say }}
                else {{ \"run $($request.Id) $($request.Script)\" }}
            }}",
            lines.join(", ")
        ));
        said.lines().into_iter().map(str::to_owned).collect()
    }

    fn run(&self, then: &str) -> Said {
        let said =
            run(self.shell, &format!("$ErrorActionPreference = 'Stop'\n. {}\n{then}", quote(&self.file)));
        assert_eq!(said.code, Some(0), "{said}");
        said
    }
}

/// `script` as the host sends it.
fn ask(id: &str, token: &str, script: &str) -> String {
    format!("ask {id} {token} {}", base64(script.as_bytes()))
}

fn base64(data: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let bytes = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let number = (u32::from(bytes[0]) << 16) | (u32::from(bytes[1]) << 8) | u32::from(bytes[2]);
        for at in 0..4 {
            out.push(if at <= chunk.len() {
                char::from(LETTERS[((number >> (18 - 6 * at)) & 63) as usize])
            } else {
                '='
            });
        }
    }
    out
}

#[test]
fn a_request_is_run_only_after_its_hello_and_only_once() {
    let Some(shell) = shell() else { return };
    let block = Block::new(shell);
    let request = ask(ID, TOKEN, "Get-Date");
    let other = ask("1111111111111111", TOKEN, "Get-Date");
    let said = block.read(&[&request, &format!("hello {ID}"), &other, &request, &request]);
    assert_eq!(
        said,
        ["nothing", &format!("hello {ID}"), "nothing", &format!("run {ID} Get-Date"), "nothing"],
        "a request QEMU kept from before the hello, another's, and one sent twice are not run"
    );
}

#[test]
fn a_token_that_is_not_the_machines_is_refused() {
    let Some(shell) = shell() else { return };
    let block = Block::new(shell);
    let hello = format!("hello {ID}");
    let wrong = ask(ID, "ffffffffffffffffffffffffffffffff", "Get-Date");
    let broken = format!("ask {ID} {TOKEN} not-base64!");
    let said = block.read(&[&hello, &wrong, &ask(ID, TOKEN, "Get-Date"), &hello, &broken]);
    assert_eq!(said, [&hello, &format!("refused {ID}"), "nothing", &hello, &format!("refused {ID}")]);
}

#[test]
fn lines_that_are_not_the_hosts_are_dropped() {
    let Some(shell) = shell() else { return };
    let block = Block::new(shell);
    let said = block.read(&[
        "hello",
        "hello 0123",
        "hello 0123456789ABCDEF",
        &format!("hello {ID} more"),
        &format!("answer {ID} eA=="),
        &format!("HELLO {ID}"),
        "",
    ]);
    assert!(said.iter().all(|line| line == "nothing"), "{said:?}");
    assert_eq!(block.read(&[&format!("hello {ID}\r")]), [format!("hello {ID}")], "a Windows line end");
}

#[test]
fn an_answer_is_its_text_in_base64_up_to_the_most_the_host_takes() {
    let Some(shell) = shell() else { return };
    let block = Block::new(shell);
    let said = block.run(&format!(
        "Get-PortAnswer -Id {ID} -Text 'ünï'
        $long = Get-PortAnswer -Id {ID} -Text ('x' * ({MOST_ANSWER} + 10))
        [Convert]::FromBase64String($long.Split(' ')[2]).Length"
    ));
    assert_eq!(said.lines(), [format!("answer {ID} {}", base64("ünï".as_bytes())), MOST_ANSWER.to_string()]);
}

/// A request whose host's end went before it came is not run: the hello it had was another
/// conversation's.
#[test]
fn a_request_after_the_host_left_is_not_run() {
    let Some(shell) = shell() else { return };
    let block = Block::new(shell);
    let said = block.run(&format!(
        "$state = [pscustomobject]@{{ Hello = $null }}
        [void](Read-PortLine -Line 'hello {ID}' -State $state -Token '{TOKEN}')
        $left = Read-PortLine -Line $null -State $state -Token '{TOKEN}'
        \"left: $($null -eq $left) $($null -eq $state.Hello)\"
        $request = Read-PortLine -Line '{}' -State $state -Token '{TOKEN}'
        \"after: $($null -eq $request)\"",
        ask(ID, TOKEN, "Get-Date")
    ));
    assert_eq!(said.lines(), ["left: True True", "after: True"], "{said}");
}

/// The reader's C#, from the agent, in a file of its own.
fn reader_source(scratch: &Scratch) -> PathBuf {
    // A Windows checkout has the script's lines end in CRLF.
    let text = fs::read_to_string(guest_script("agent.ps1")).unwrap().replace("\r\n", "\n");
    let start = text.find("$portSource = @'\n").expect("the agent has its reader's source")
        + "$portSource = @'\n".len();
    let end = start + text[start..].find("\n'@").expect("to its end");
    let file = scratch.path("AgentPort.cs");
    fs::write(&file, &text[start..end]).unwrap();
    file
}

/// The reader is compiled when the agent starts, and an agent whose compiler refuses it still
/// serves the network, but never its port.
#[test]
fn the_ports_reader_compiles_in_the_guests_shell() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let said = run(
        shell,
        &format!(
            "$ErrorActionPreference = 'Stop'
            Add-Type -TypeDefinition ([IO.File]::ReadAllText({}))
            [Guesthouse.AgentPort].GetMethod('Open').ToString()",
            quote(&reader_source(&scratch))
        ),
    );
    assert_eq!(said.last(), "Guesthouse.AgentPort Open(System.String, Int32)", "{said}");
}

/// A named pipe stands in for the port, with the test as the host, which reads an answer of many
/// pieces slowly. The port's thread calls off its pending read every second, which would call off
/// a write of the answer under way at the time too, so a whole answer that took seconds to go shows
/// the two never meet. Sending hands the line over and holds up nothing.
#[cfg(windows)]
#[test]
fn a_long_answer_read_slowly_comes_whole_and_sending_holds_up_nothing() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let said = run(
        shell,
        &format!(
            "$ErrorActionPreference = 'Stop'
            Add-Type -TypeDefinition ([IO.File]::ReadAllText({}))
            $name = 'guesthouse-agent-port-' + [guid]::NewGuid()
            $hostEnd = New-Object IO.Pipes.NamedPipeServerStream($name, 'InOut', 1, 'Byte', 'Asynchronous', 4096, 4096)
            $connecting = $hostEnd.WaitForConnectionAsync()
            $port = [Guesthouse.AgentPort]::Open(\"\\\\.\\pipe\\$name\", 1MB)
            if (-not $connecting.Wait(5000)) {{ throw 'the port never opened the pipe' }}
            $writer = New-Object IO.StreamWriter($hostEnd)
            $writer.AutoFlush = $true
            $reader = New-Object IO.StreamReader($hostEnd)
            $writer.Write(\"hello {ID}`n\")
            $line = $null
            $by = (Get-Date).AddSeconds(5)
            while (-not $port.TryTake([ref]$line) -and (Get-Date) -lt $by) {{ Start-Sleep -Milliseconds 10 }}
            \"took: $line\"
            $started = Get-Date
            $port.Send('answer {ID} ' + ('QUFB' * 1MB))
            \"held up: $(((Get-Date) - $started).TotalSeconds -gt 1)\"
            Start-Sleep -Seconds 3
            $reading = $reader.ReadLineAsync()
            if (-not $reading.Wait(30000)) {{ throw 'the answer never came' }}
            \"answer: $($reading.Result.Length)\"
            $port.Send('hello {ID}')
            $reading = $reader.ReadLineAsync()
            if (-not $reading.Wait(5000)) {{ throw 'the next line never came' }}
            \"next: $($reading.Result)\"
            $port.Close()",
            quote(&reader_source(&scratch))
        ),
    );
    assert_eq!(
        said.lines(),
        [
            format!("took: hello {ID}"),
            "held up: False".to_owned(),
            format!("answer: {}", "answer ".len() + ID.len() + 1 + 4 * (1 << 20)),
            format!("next: hello {ID}"),
        ],
        "{said}"
    );
}
