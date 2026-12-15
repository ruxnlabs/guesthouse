// SPDX-License-Identifier: GPL-2.0-or-later
//! One bounded post-logon snapshot. The guest supplies no display strings.
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

const CAP: usize = 512;
const TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    #[default]
    Unknown,
    Missing,
    Installed,
    Ready,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tools {
    pub graphics: State,
    pub version: [u16; 4],
    pub clipboard: State,
    pub osmose: State,
    pub decoder: State,
    pub share: State,
    pub ssh: State,
    pub rdp: State,
    pub lean: State,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    ok: bool,
    health: u8,
    tools: Tools,
}

fn parse(line: &[u8]) -> Option<Tools> {
    if line.len() > CAP || !line.ends_with(b"\n") {
        return None;
    }
    let reply: Reply = serde_json::from_slice(line).ok()?;
    (reply.ok && reply.health == 1 && (reply.tools.graphics != State::Ready || reply.tools.version != [0; 4]))
        .then_some(reply.tools)
}

fn exchange(mut port: BufReader<UnixStream>) -> Option<Tools> {
    let deadline = Instant::now() + TIMEOUT;
    port.get_mut().write_all(b"{\"op\":\"tools_health\",\"health\":1}\n").ok()?;
    let mut line = Vec::new();
    while line.len() < CAP {
        let left = deadline.checked_duration_since(Instant::now())?;
        port.get_ref().set_read_timeout(Some(left)).ok()?;
        let buf = port.fill_buf().ok()?;
        if buf.is_empty() {
            break;
        }
        let count = buf.iter().position(|b| *b == b'\n').map_or(buf.len(), |i| i + 1);
        if count > CAP - line.len() {
            return None;
        }
        line.extend_from_slice(&buf[..count]);
        port.consume(count);
        if line.ends_with(b"\n") {
            return parse(&line);
        }
    }
    None
}

pub fn check(socket: &Path) -> Option<Tools> {
    exchange(super::connect(socket, TIMEOUT).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    const GOOD: &str = r#"{"ok":true,"health":1,"tools":{"version":[0,3,242,0],"graphics":"ready","clipboard":"ready","osmose":"installed","decoder":"missing","share":"unknown","ssh":"installed","rdp":"ready","lean":"unknown"}}"#;

    #[test]
    fn only_a_complete_bounded_snapshot_of_known_fields_can_reach_the_app() {
        let line = format!("{GOOD}\n");
        assert_eq!(parse(line.as_bytes()).unwrap().osmose, State::Installed);
        for bad in [
            GOOD.to_owned(),
            line.replace("true", "false"),
            line.replace("1,", "2,"),
            line.replace("242", "65536"),
            line.replace("242", "\"\\ntext\""),
            line.replace("ready", "ready\\nmessage"),
            line.replace("242", "-1"),
            line.replace("\"ok\"", "\"extra\":0,\"ok\""),
            line.replace("\"ok\"", "\"ok\":true,\"ok\""),
            format!("{}{line}", " ".repeat(CAP)),
        ] {
            assert_eq!(parse(bad.as_bytes()), None);
        }
    }

    #[test]
    fn the_existing_channel_carries_one_small_report() {
        let (client, mut server) = UnixStream::pair().unwrap();
        writeln!(server, "{GOOD}").unwrap();
        assert_eq!(exchange(BufReader::new(client)).unwrap().version, [0, 3, 242, 0]);
        let mut request = String::new();
        BufReader::new(server).read_line(&mut request).unwrap();
        assert_eq!(request, "{\"op\":\"tools_health\",\"health\":1}\n");
    }

    #[test]
    fn probes_check_the_active_desktop_and_both_decoder_registrations() {
        let script = super::super::scripts::WIN_AGENT_SCRIPT;
        for check in [
            "'tools_health'",
            "WTSQueryUserToken",
            "WNetGetConnectionW",
            "Registry64",
            "Registry32",
            "Get-Service",
            "fDenyTSConnections",
            "Get-RuxnDriverVersion",
            "ConfigManagerErrorCode",
            "guesthouse-clipboard",
            "GuesthouseOsmose",
            "lean-setup.log",
            "end 0",
        ] {
            assert!(script.contains(check), "{check}");
        }
    }
}
