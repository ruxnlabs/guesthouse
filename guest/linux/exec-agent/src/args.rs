//! The command line.

use crate::account;
use crate::wire::Protocol;
use guesthouse_guest_exec::DEFAULT_MAX_STREAMS;
use std::ffi::OsString;
use std::path::PathBuf;

pub const USAGE: &str = "\
usage: guesthouse-exec-agent [--default-user NAME] [--cgroup-root PATH] [--max-streams N]
                             [--protocol v1|v2] [--port PATH]

Runs commands for the host, which speaks on stdin and stdout, or on a port.

  --default-user NAME   whom a command without admin rights runs as
                        (default: /etc/nvfwd/account.conf, /etc/guesthouse/desktop-user, or desk)
  --cgroup-root PATH    the cgroup v2 folder to make each command's cgroup in
                        (default: the agent's own cgroup)
  --max-streams N       how many commands may run at once (default: 32)
  --protocol v1|v2      the protocol that the host speaks
                        (default: v2 on a port, v1 otherwise)
  --port PATH           the port that the host's broker is at, which is opened
                        again whenever it is gone, until SIGTERM or SIGINT, or
                        until nothing runs after SIGUSR1";

#[derive(Debug, PartialEq, Eq)]
pub struct Args {
    pub default_user: Option<String>,
    pub cgroup_root: Option<PathBuf>,
    pub max_streams: u32,
    pub protocol: Protocol,
    /// Instead of stdin and stdout.
    pub port: Option<PathBuf>,
}

pub fn parse(words: impl IntoIterator<Item = OsString>) -> Result<Args, String> {
    let mut args = Args {
        default_user: None,
        cgroup_root: None,
        max_streams: DEFAULT_MAX_STREAMS,
        protocol: Protocol::V1,
        port: None,
    };
    let mut protocol = None;
    let mut words = words.into_iter();
    while let Some(word) = words.next() {
        let Some(option @ ("--default-user" | "--cgroup-root" | "--max-streams" | "--protocol" | "--port")) =
            word.to_str()
        else {
            return Err(format!("there is no option {}", word.display()));
        };
        let value = words.next().ok_or_else(|| format!("{option} needs a value"))?;
        match option {
            "--default-user" => {
                let name = value.to_str().filter(|name| account::is_user_name(name));
                args.default_user = Some(name.ok_or("--default-user isn't a user's name")?.to_owned());
            }
            "--cgroup-root" => args.cgroup_root = Some(PathBuf::from(value)),
            "--protocol" => {
                protocol = Some(match value.to_str() {
                    Some("v1") => Protocol::V1,
                    Some("v2") => Protocol::V2,
                    _ => return Err("--protocol is v1 or v2".to_owned()),
                });
            }
            "--port" if value.is_empty() => return Err("--port isn't a path".to_owned()),
            "--port" => args.port = Some(PathBuf::from(value)),
            _ => {
                let number = value.to_str().and_then(|value| value.parse::<u32>().ok());
                args.max_streams = number.ok_or("--max-streams isn't a number")?.max(1);
            }
        }
    }
    args.protocol = protocol.unwrap_or(if args.port.is_some() { Protocol::V2 } else { Protocol::V1 });
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_words(words: &[&str]) -> Result<Args, String> {
        parse(words.iter().map(OsString::from))
    }

    #[test]
    fn no_options_mean_the_defaults() {
        let args = parse_words(&[]).unwrap();
        let (default_user, cgroup_root, port) = (None, None, None);
        let protocol = Protocol::V1;
        assert_eq!(args, Args { default_user, cgroup_root, max_streams: 32, protocol, port });
    }

    #[test]
    fn a_port_has_version_2_unless_another_is_asked_for() {
        let port = ["--port", "/dev/virtio-ports/x"];
        let read = |words: &[&str]| parse_words(words).map(|args| (args.protocol, args.port)).unwrap();
        let path = Some(PathBuf::from(port[1]));
        assert_eq!(read(&port), (Protocol::V2, path.clone()));
        assert_eq!(read(&["--protocol", "v1", port[0], port[1]]), (Protocol::V1, path.clone()));
        assert_eq!(read(&[port[0], port[1], "--protocol", "v2"]), (Protocol::V2, path));
        assert_eq!(read(&["--protocol", "v2"]), (Protocol::V2, None));
        assert_eq!(read(&["--protocol", "v1"]), (Protocol::V1, None));
    }

    #[test]
    fn every_option_is_read() {
        let words = ["--max-streams", "7", "--default-user", "ana", "--cgroup-root", "/sys/fs/cgroup/x"];
        let args = parse_words(&words).unwrap();
        assert_eq!(args.default_user.as_deref(), Some("ana"));
        assert_eq!(args.cgroup_root, Some(PathBuf::from("/sys/fs/cgroup/x")));
        assert_eq!(args.max_streams, 7);
    }

    #[test]
    fn there_is_always_room_for_one_stream() {
        assert_eq!(parse_words(&["--max-streams", "0"]).unwrap().max_streams, 1);
    }

    #[test]
    fn what_makes_no_sense_is_refused() {
        let wrong: [&[&str]; 14] = [
            &["--max-streams"],
            &["--max-streams", "-1"],
            &["--max-streams", "many"],
            &["--default-user", "root"],
            &["--default-user", "../ana"],
            &["--protocol"],
            &["--protocol", ""],
            &["--protocol", "2"],
            &["--protocol", "V2"],
            &["--protocol", "v3"],
            &["--port"],
            &["--port", ""],
            &["--shell", "sh"],
            &["ana"],
        ];
        for words in wrong {
            assert!(parse_words(words).is_err(), "{words:?}");
        }
    }
}
