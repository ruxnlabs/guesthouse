//! The words typed after `guesthouse-vm`, by hand like the other programs here.

use super::backend::OldDiskChange;
use super::{Problem, USAGE};
use crate::host::HostUse;
use std::fmt;

const NO_WAIT: &str = "--no-wait";
const YES: &str = "--yes";
const KEEP_OLD: &str = "--keep-old";
const NAME: &str = "--name";
const THROWAWAY: &str = "--throwaway";
const DELETE_WHEN_STOPPED: &str = "--delete-when-stopped";
const LEASE: &str = "--lease";
/// What `duplicate --lease` takes for one that Guesthouse chooses.
pub(super) const NEW_LEASE: &str = "new";
/// What a program sets of a copy by its lease.
const BY_LEASE: [&str; 3] = ["cores", "ram", "vram"];
/// The options of `new` that take a value.
const NEW_OPTIONS: [&str; 18] = [
    "--iso",
    "--windows-server-index",
    "--kind",
    "--disk",
    "--disk-folder",
    "--cores",
    "--ram",
    "--user",
    "--amd-card",
    "--amd-driver",
    "--intel-driver",
    "--remote-desktop",
    "--ssh",
    "--set-up-for",
    "--lean",
    "--skip-scanning",
    "--play",
    "--backend",
];
const SETUP_OPTIONS: [&str; 2] = ["--driver", "--card"];
const SHA256: &str = "--sha256";
const DISK_FOLDER: &str = "--folder";
const DELETE: &str = "--delete";
const MINUTES: &str = "--minutes";
const JSON: &str = "--json";
const START_MENU: &str = "--start-menu";
const HIDDEN: &str = "--hidden";

/// What `new` was told. Whatever it wasn't told, the New Machine dialog's choice stands.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct NewOptions<'a> {
    pub iso: Option<&'a str>,
    pub windows_server_index: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub disk: Option<&'a str>,
    pub disk_folder: Option<&'a str>,
    pub cores: Option<&'a str>,
    pub ram: Option<&'a str>,
    pub user: Option<&'a str>,
    pub amd_card: Option<&'a str>,
    /// AMD's installer, which the dialog asks for when the card is AMD's and has no driver yet.
    pub amd_driver: Option<&'a str>,
    /// Intel's installer, which the dialog asks for when the card is Intel's.
    pub intel_driver: Option<&'a str>,
    /// On or off, for a Windows machine.
    pub remote_desktop: Option<&'a str>,
    pub ssh: Option<&'a str>,
    /// A recipe, by its key, its file's name or its name.
    pub set_up_for: Option<&'a str>,
    /// On or off, for a Windows machine. Off unless the recipe turns it on.
    pub lean: Option<&'a str>,
    /// Play services through microG, for an Android machine.
    pub play: Option<&'a str>,
    /// On or off: whether Defender leaves out the folders the recipe names. Always off unless said.
    pub skip_scanning: Option<&'a str>,
    /// What runs it, native or qemu, which the machine's disk is made for.
    pub backend: Option<&'a str>,
    /// Goes ahead with a recipe of the user's own, whose steps `new` shows first.
    pub yes: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Forwarding<'a> {
    Add { protocol: &'a str, host: &'a str, guest: &'a str },
    Remove { protocol: &'a str, host: &'a str, guest: &'a str },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum DiskChange<'a> {
    List,
    Add { gib: &'a str, folder: Option<&'a str> },
    Attach { path: &'a str },
    Grow { path: &'a str, gib: &'a str },
    Remove { path: &'a str, delete: bool },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PciChange<'a> {
    List { machine: Option<&'a str> },
    Add { machine: &'a str, bdf: &'a str },
    Remove { machine: &'a str, bdf: &'a str },
    Setup { bdf: &'a str },
}

/// `mcp-folder`: the folders of this PC that `ruxn-mcp` may copy files from or to for a machine.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum McpFolderChange<'a> {
    List,
    Add { folder: &'a str, path: &'a str, mode: &'a str, hidden: bool },
    Remove { folder: &'a str },
}

/// `plugins`: what is on this PC's shelf, and a plugin on a machine. `plugin` is a plugin's id. `yes`
/// on Enable is the SHA-256 of the plugin's folder the user said yes to, which `--yes` goes with.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PluginsChange<'a> {
    List { machine: Option<&'a str> },
    Install { folder: &'a str },
    Enable { machine: &'a str, plugin: &'a str, yes: Option<&'a str> },
    Disable { machine: &'a str, plugin: &'a str },
    Set { machine: &'a str, plugin: &'a str, key: &'a str, value: &'a str },
    Remove { plugin: &'a str, yes: bool },
    Logs { machine: &'a str, plugin: &'a str },
}

/// A parsed command together with whether `--json` was requested. `exec` and `cp` read their own words,
/// and keep it in their request.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Parsed<'a> {
    pub command: Command<'a>,
    pub json: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Command<'a> {
    Help,
    List,
    Share,
    /// What this PC is for, or none to ask.
    HostRam(Option<&'a str>),
    /// Runs one command in a running guest without a shell.
    Exec(super::exec::ExecRequest<'a>),
    /// Copies one file to or from a running guest.
    Cp(super::cp::CpRequest),
    McpScreen(&'a str),
    McpAgent(&'a str),
    McpFolder {
        name: &'a str,
        change: McpFolderChange<'a>,
    },
    McpPair {
        machine: &'a str,
        seconds: Option<u64>,
    },
    Status(&'a str),
    Show(&'a str),
    Start {
        name: &'a str,
        wait: bool,
    },
    Install {
        name: &'a str,
        wait: bool,
    },
    Recipes,
    RunRecipe {
        name: &'a str,
        wait: bool,
    },
    Lean {
        name: &'a str,
        wait: bool,
    },
    ScanAll {
        name: &'a str,
        wait: bool,
    },
    Stop(&'a str),
    /// Only where pause is turned on: see `crate::pause`.
    Pause(&'a str),
    Continue(&'a str),
    RefreshClean(&'a str),
    /// With a lease, only for the copy that still has it, as `Remove` is.
    Off {
        name: &'a str,
        lease: Option<&'a str>,
    },
    Log(&'a str),
    Standalone(&'a str),
    Idle {
        name: &'a str,
        minutes: Option<&'a str>,
    },
    /// The cells of a running Windows guest's app windows. With `--json`, the helper's own layout.
    Windows(&'a str),
    /// Starts a program of the guest, by its path in the guest.
    App {
        name: &'a str,
        program: &'a str,
        start_menu: bool,
    },
    /// The Start menu's programs of a running Windows guest.
    Plugins(PluginsChange<'a>),
    Apps(&'a str),
    /// The launcher entries of a machine. `program` is what `add` and `remove` are given.
    Launcher {
        name: &'a str,
        action: &'a str,
        program: Option<&'a str>,
    },
    New {
        name: &'a str,
        options: Box<NewOptions<'a>>,
    },
    Set {
        name: &'a str,
        key: &'a str,
        value: &'a str,
        /// One of [`BY_LEASE`], only for the copy that still has it, as `Off` is.
        lease: Option<&'a str>,
    },
    Forward {
        name: &'a str,
        change: Forwarding<'a>,
    },
    Disk {
        name: &'a str,
        change: DiskChange<'a>,
    },
    Pci(PciChange<'a>),
    Setup {
        driver: Option<&'a str>,
        card: Option<&'a str>,
    },
    Remove {
        name: &'a str,
        yes: bool,
        lease: Option<&'a str>,
    },
    Snapshots(&'a str),
    /// Back to the named snapshot, or with none to the one taken before a start that failed.
    GoBack {
        name: &'a str,
        snapshot: Option<&'a str>,
        yes: bool,
    },
    TakeSnapshot {
        name: &'a str,
        snapshot: &'a str,
    },
    DeleteSnapshot {
        name: &'a str,
        snapshot: &'a str,
        yes: bool,
    },
    Backend {
        name: &'a str,
        to: Option<&'a str>,
        keep_old: bool,
    },
    /// What a machine keeps from before its last change of backend.
    OldDisk {
        name: &'a str,
        change: OldDiskChange,
        yes: bool,
    },
    Duplicate {
        name: &'a str,
        copy: Option<&'a str>,
        throwaway: bool,
        delete: bool,
        /// A lease for the copy, or [`NEW_LEASE`].
        lease: Option<&'a str>,
        wait: bool,
    },
    Export {
        name: &'a str,
        file: &'a str,
        wait: bool,
    },
    Import {
        file: &'a str,
        name: Option<&'a str>,
    },
}

impl<'a> Command<'a> {
    /// The copy and the lease it is only for, if it is for one.
    pub fn leased(&self) -> Option<(&'a str, &'a str)> {
        match *self {
            Self::Off { name, lease } | Self::Remove { name, lease, .. } | Self::Set { name, lease, .. } => {
                lease.map(|lease| (name, lease))
            }
            _ => None,
        }
    }
}

pub(super) fn mistake(why: impl fmt::Display) -> Problem {
    Problem::Usage(format!("guesthouse-vm: {why}\n\n{USAGE}"))
}

/// The words that aren't options, and the options with what they were given.
struct Split<'a> {
    words: Vec<&'a str>,
    values: Vec<(&'a str, &'a str)>,
    switches: Vec<&'a str>,
}

impl<'a> Split<'a> {
    fn new(
        command: &str,
        rest: &'a [String],
        valued: &[&str],
        switches: &[&str],
    ) -> std::result::Result<Self, Problem> {
        let mut split = Self { words: Vec::new(), values: Vec::new(), switches: Vec::new() };
        let mut rest = rest.iter().map(String::as_str);
        while let Some(word) = rest.next() {
            if valued.contains(&word) {
                let value = rest
                    .next()
                    .filter(|next| !valued.contains(next) && !switches.contains(next))
                    .ok_or_else(|| mistake(format!("{word} needs a value.")))?;
                split.values.push((word, value));
            } else if switches.contains(&word) {
                split.switches.push(word);
            } else if word.starts_with("--") {
                return Err(mistake(format!("{command} has no option {word}.")));
            } else {
                split.words.push(word);
            }
        }
        Ok(split)
    }

    fn value(&self, option: &str) -> Option<&'a str> {
        self.values.iter().find(|(name, _)| *name == option).map(|(_, value)| *value)
    }

    fn has(&self, switch: &str) -> bool {
        self.switches.contains(&switch)
    }

    fn lease(&self) -> std::result::Result<Option<&'a str>, Problem> {
        match self.value(LEASE) {
            Some(lease) if !crate::lease::is_lease(lease) => {
                Err(mistake(format!("{LEASE} takes 32 to 64 digits of 0-9 and a-f.")))
            }
            lease => Ok(lease),
        }
    }

    /// Exactly `count` words, or says what is missing or too much.
    fn exactly(&self, command: &str, what: &str, count: usize) -> std::result::Result<&[&'a str], Problem> {
        match self.words.len() {
            found if found == count => Ok(&self.words),
            found if found < count => Err(mistake(format!("{command} needs {what}."))),
            _ if count == 0 => Err(mistake(format!("{command} takes no words, only options."))),
            _ => Err(mistake(format!("{command} takes only {what}."))),
        }
    }
}

pub(super) fn parse(arguments: &[String]) -> std::result::Result<Parsed<'_>, Problem> {
    let Some((command, rest)) = arguments.split_first() else { return Err(Problem::Usage(USAGE.to_owned())) };
    let command = command.as_str();
    let machine = "a machine";
    let plain = |cmd| Parsed { command: cmd, json: false };
    let with_json = |cmd, split: &Split<'_>| Parsed { command: cmd, json: split.has(JSON) };
    match command {
        "help" | "-h" | "--help" => {
            if rest.iter().any(|word| word == JSON) {
                return Err(mistake(format!("{command} has no option {JSON}.")));
            }
            Ok(plain(Command::Help))
        }
        "list" => {
            let split = Split::new(command, rest, &[], &[JSON])?;
            split.exactly(command, "", 0)?;
            Ok(with_json(Command::List, &split))
        }
        "share" => {
            let split = Split::new(command, rest, &[], &[JSON])?;
            split.exactly(command, "", 0)?;
            Ok(with_json(Command::Share, &split))
        }
        "host-ram" => {
            let split = Split::new(command, rest, &[], &[JSON])?;
            let word = match split.words.as_slice() {
                [] => None,
                [word] if HostUse::from_word(word).is_some() => Some(*word),
                _ => {
                    return Err(mistake(format!(
                        "{command} takes desktop or server, or nothing to say which it is."
                    )));
                }
            };
            Ok(with_json(Command::HostRam(word), &split))
        }
        "exec" => super::exec::parse(rest).map(|request| plain(Command::Exec(request))),
        "cp" => super::cp::parse(rest).map(|request| plain(Command::Cp(request))),
        "mcp-screen" => {
            let split = Split::new(command, rest, &[], &[])?;
            Ok(plain(Command::McpScreen(split.exactly(command, machine, 1)?[0])))
        }
        "mcp-agent" => {
            let split = Split::new(command, rest, &[], &[])?;
            Ok(plain(Command::McpAgent(split.exactly(command, machine, 1)?[0])))
        }
        "mcp-folder" => parse_mcp_folder(rest),
        "mcp-pair" => {
            let split = Split::new(command, rest, &[], &[])?;
            let seconds =
                |word: &str| word.parse().map_err(|_| mistake(format!("{word} is not a number of seconds.")));
            match split.words.as_slice() {
                [machine] => Ok(plain(Command::McpPair { machine, seconds: None })),
                [machine, word] => Ok(plain(Command::McpPair { machine, seconds: Some(seconds(word)?) })),
                _ => Err(mistake(format!(
                    "{command} needs {machine}, and takes the seconds pairing stays open."
                ))),
            }
        }
        "log" | "command" => {
            let split = Split::new(command, rest, &[], &[])?;
            let name = split.exactly(command, machine, 1)?[0];
            Ok(plain(if command == "command" { Command::Standalone(name) } else { Command::Log(name) }))
        }
        "off" => {
            let split = Split::new(command, rest, &[LEASE], &[JSON])?;
            let name = split.exactly(command, machine, 1)?[0];
            Ok(with_json(Command::Off { name, lease: split.lease()? }, &split))
        }
        "status" | "show" | "stop" | "refresh-clean" | "pause" | "continue" => {
            let split = Split::new(command, rest, &[], &[JSON])?;
            let name = split.exactly(command, machine, 1)?[0];
            let cmd = match command {
                "status" => Command::Status(name),
                "show" => Command::Show(name),
                "stop" => Command::Stop(name),
                "pause" => Command::Pause(name),
                "continue" => Command::Continue(name),
                _ => Command::RefreshClean(name),
            };
            Ok(with_json(cmd, &split))
        }
        "recipes" => {
            let split = Split::new(command, rest, &[], &[JSON])?;
            split.exactly(command, "", 0)?;
            Ok(with_json(Command::Recipes, &split))
        }
        "recipe" | "lean" | "scan-all" => {
            let split = Split::new(command, rest, &[], &[NO_WAIT, JSON])?;
            let (name, wait) = (split.exactly(command, machine, 1)?[0], !split.has(NO_WAIT));
            let cmd = match command {
                "recipe" => Command::RunRecipe { name, wait },
                "lean" => Command::Lean { name, wait },
                _ => Command::ScanAll { name, wait },
            };
            Ok(with_json(cmd, &split))
        }
        "idle" => {
            let split = Split::new(command, rest, &[MINUTES], &[JSON])?;
            let name = split.exactly(command, machine, 1)?[0];
            Ok(with_json(Command::Idle { name, minutes: split.value(MINUTES) }, &split))
        }
        "windows" => {
            let split = Split::new(command, rest, &[], &[JSON])?;
            Ok(with_json(Command::Windows(split.exactly(command, machine, 1)?[0]), &split))
        }
        "app" => {
            let split = Split::new(command, rest, &[], &[START_MENU, JSON])?;
            let [name, program] = split.exactly(command, "a machine and a program", 2)? else {
                unreachable!("exactly two words")
            };
            Ok(with_json(Command::App { name, program, start_menu: split.has(START_MENU) }, &split))
        }
        "apps" => {
            let split = Split::new(command, rest, &[], &[JSON])?;
            Ok(with_json(Command::Apps(split.exactly(command, machine, 1)?[0]), &split))
        }
        "launcher" => {
            let split = Split::new(command, rest, &[], &[JSON])?;
            let words = &split.words;
            let (name, action) = match words[..] {
                [name, action] | [name, action, _] => (name, action),
                _ => return Err(mistake("launcher needs a machine and list, add or remove.")),
            };
            let cmd = match (action, words.get(2).copied()) {
                ("list", None) => Command::Launcher { name, action, program: None },
                ("list", Some(_)) => return Err(mistake("launcher list takes no program.")),
                ("add" | "remove", Some(program)) => {
                    Command::Launcher { name, action, program: Some(program) }
                }
                ("add" | "remove", None) => {
                    return Err(mistake(format!("launcher {action} needs a program.")));
                }
                (other, _) => {
                    return Err(mistake(format!(
                        "launcher has no action {other}. It has list, add and remove."
                    )));
                }
            };
            Ok(with_json(cmd, &split))
        }
        "start" | "install" => {
            let split = Split::new(command, rest, &[], &[NO_WAIT, JSON])?;
            let (name, wait) = (split.exactly(command, machine, 1)?[0], !split.has(NO_WAIT));
            let cmd = if command == "start" {
                Command::Start { name, wait }
            } else {
                Command::Install { name, wait }
            };
            Ok(with_json(cmd, &split))
        }
        "snapshots" => {
            let split = Split::new(command, rest, &[], &[JSON])?;
            Ok(with_json(Command::Snapshots(split.exactly(command, machine, 1)?[0]), &split))
        }
        "go-back" => {
            let split = Split::new(command, rest, &[], &[YES, JSON])?;
            let words = match split.words.len() {
                2 => &split.words[..],
                _ => split.exactly(command, machine, 1)?,
            };
            let cmd =
                Command::GoBack { name: words[0], snapshot: words.get(1).copied(), yes: split.has(YES) };
            Ok(with_json(cmd, &split))
        }
        "take-snapshot" => {
            let split = Split::new(command, rest, &[], &[JSON])?;
            let [name, snapshot] = split.exactly(command, "a machine and a name", 2)? else {
                unreachable!("exactly two words")
            };
            Ok(with_json(Command::TakeSnapshot { name, snapshot }, &split))
        }
        "delete-snapshot" => {
            let split = Split::new(command, rest, &[], &[YES, JSON])?;
            let [name, snapshot] = split.exactly(command, "a machine and a snapshot", 2)? else {
                unreachable!("exactly two words")
            };
            Ok(with_json(Command::DeleteSnapshot { name, snapshot, yes: split.has(YES) }, &split))
        }
        "backend" => {
            let split = Split::new(command, rest, &[], &[KEEP_OLD, JSON])?;
            let keep_old = split.has(KEEP_OLD);
            match *split.words.as_slice() {
                [name] if !keep_old => Ok(with_json(Command::Backend { name, to: None, keep_old }, &split)),
                [name, to] => Ok(with_json(Command::Backend { name, to: Some(to), keep_old }, &split)),
                _ => Err(mistake("Use backend MACHINE [native|qemu [--keep-old]].")),
            }
        }
        "old-disk" => {
            let split = Split::new(command, rest, &[], &[YES, JSON])?;
            let (name, change) = match *split.words.as_slice() {
                [name] => (name, OldDiskChange::Show),
                [name, "go-back"] => (name, OldDiskChange::GoBack),
                [name, "forget"] => (name, OldDiskChange::Forget),
                _ => return Err(mistake("old-disk needs a machine, and takes go-back or forget.")),
            };
            Ok(with_json(Command::OldDisk { name, change, yes: split.has(YES) }, &split))
        }
        "remove" => {
            let split = Split::new(command, rest, &[LEASE], &[YES, JSON])?;
            let name = split.exactly(command, machine, 1)?[0];
            Ok(with_json(Command::Remove { name, yes: split.has(YES), lease: split.lease()? }, &split))
        }
        "export" => {
            let split = Split::new(command, rest, &[], &[NO_WAIT, JSON])?;
            let [name, file] = split.exactly(command, "a machine and a file", 2)? else {
                unreachable!("exactly two words")
            };
            Ok(with_json(Command::Export { name, file, wait: !split.has(NO_WAIT) }, &split))
        }
        "import" => {
            let split = Split::new(command, rest, &[NAME], &[JSON])?;
            let file = split.exactly(command, "a file", 1)?[0];
            Ok(with_json(Command::Import { file, name: split.value(NAME) }, &split))
        }
        "duplicate" => {
            let switches = [NO_WAIT, THROWAWAY, DELETE_WHEN_STOPPED, JSON];
            let split = Split::new(command, rest, &[NAME, LEASE], &switches)?;
            let name = split.exactly(command, machine, 1)?[0];
            let (copy, throwaway, wait) = (split.value(NAME), split.has(THROWAWAY), !split.has(NO_WAIT));
            let delete = split.has(DELETE_WHEN_STOPPED);
            if delete && !throwaway {
                return Err(mistake("--delete-when-stopped is for a --throwaway copy."));
            }
            let lease = match split.value(LEASE) {
                Some(_) if !throwaway => return Err(mistake("--lease is for a --throwaway copy.")),
                Some(NEW_LEASE) => Some(NEW_LEASE),
                _ => split.lease()?,
            };
            Ok(with_json(Command::Duplicate { name, copy, throwaway, delete, lease, wait }, &split))
        }
        "new" => {
            let split = Split::new(command, rest, &NEW_OPTIONS, &[YES, JSON])?;
            let windows_server_index = split.value("--windows-server-index");
            if windows_server_index.is_some() {
                for option in ["--windows-server-index", "--iso", "--kind"] {
                    if split.values.iter().filter(|(key, _)| *key == option).count() > 1 {
                        return Err(mistake(format!("Give {option} only once.")));
                    }
                }
            }
            let name = split.exactly(command, "a name for the machine", 1)?[0];
            let options = NewOptions {
                iso: split.value("--iso"),
                windows_server_index,
                kind: split.value("--kind"),
                disk: split.value("--disk"),
                disk_folder: split.value("--disk-folder"),
                cores: split.value("--cores"),
                ram: split.value("--ram"),
                user: split.value("--user"),
                amd_card: split.value("--amd-card"),
                amd_driver: split.value("--amd-driver"),
                intel_driver: split.value("--intel-driver"),
                remote_desktop: split.value("--remote-desktop"),
                ssh: split.value("--ssh"),
                set_up_for: split.value("--set-up-for"),
                lean: split.value("--lean"),
                skip_scanning: split.value("--skip-scanning"),
                play: split.value("--play"),
                backend: split.value("--backend"),
                yes: split.has(YES),
            };
            Ok(with_json(Command::New { name, options: Box::new(options) }, &split))
        }
        "set" => {
            let split = Split::new(command, rest, &[LEASE], &[KEEP_OLD, JSON])?;
            let [name, key, value] = split.exactly(command, "a machine, a setting and a value", 3)? else {
                unreachable!("exactly three words")
            };
            if split.has(KEEP_OLD) {
                if *key != "backend" {
                    return Err(mistake("--keep-old is only for a change of backend."));
                }
                if split.value(LEASE).is_some() {
                    return Err(mistake(format!("{LEASE} is only for {}.", BY_LEASE.join(", "))));
                }
                return Ok(with_json(Command::Backend { name, to: Some(value), keep_old: true }, &split));
            }
            let lease = split.lease()?;
            if lease.is_some() && !BY_LEASE.contains(key) {
                return Err(mistake(format!("{LEASE} is only for {}.", BY_LEASE.join(", "))));
            }
            Ok(with_json(Command::Set { name, key, value, lease }, &split))
        }
        "forward" => {
            let split = Split::new(command, rest, &[], &[JSON])?;
            let [name, what, protocol, host, guest] =
                split.exactly(command, "a machine, add or remove, a protocol, and two ports", 5)?
            else {
                unreachable!("exactly five words")
            };
            let change = match *what {
                "add" => Forwarding::Add { protocol, host, guest },
                "remove" => Forwarding::Remove { protocol, host, guest },
                other => return Err(mistake(format!("forward is add or remove, not {other}."))),
            };
            Ok(with_json(Command::Forward { name, change }, &split))
        }
        "plugins" => parse_plugins(rest),
        "disk" => parse_disk(rest),
        "pci" => parse_pci(rest),
        "setup" => {
            let split = Split::new(command, rest, &SETUP_OPTIONS, &[JSON])?;
            split.exactly(command, "", 0)?;
            Ok(with_json(
                Command::Setup { driver: split.value("--driver"), card: split.value("--card") },
                &split,
            ))
        }
        other => Err(mistake(format!("there is no command called {other}."))),
    }
}

fn parse_plugins(rest: &[String]) -> std::result::Result<Parsed<'_>, Problem> {
    let split = Split::new("plugins", rest, &[SHA256], &[JSON, YES])?;
    let (json, yes, sha256) = (split.has(JSON), split.has(YES), split.value(SHA256));
    if yes != sha256.is_some() && split.words.first() == Some(&"enable") {
        return Err(mistake(
            "plugins enable takes --yes with --sha256 HASH, the SHA-256 it said with what the plugin asks for.",
        ));
    }
    if sha256.is_some() && split.words.first() != Some(&"enable") {
        return Err(mistake("plugins has --sha256 only for enable."));
    }
    let change = match *split.words.as_slice() {
        ["list"] if !yes => PluginsChange::List { machine: None },
        ["list", machine] if !yes => PluginsChange::List { machine: Some(machine) },
        ["install", folder] if !yes => PluginsChange::Install { folder },
        ["enable", machine, plugin] => PluginsChange::Enable { machine, plugin, yes: sha256 },
        ["disable", machine, plugin] if !yes => PluginsChange::Disable { machine, plugin },
        ["set", machine, plugin, key, value] if !yes => PluginsChange::Set { machine, plugin, key, value },
        ["remove", plugin] => PluginsChange::Remove { plugin, yes },
        ["logs", machine, plugin] if !json && !yes => PluginsChange::Logs { machine, plugin },
        ["logs", _, _] if json && !yes => return Err(mistake("plugins logs has no option --json.")),
        _ => {
            return Err(mistake(
                "plugins needs list [MACHINE] [--json], install ZIP_OR_FOLDER, enable MACHINE PLUGIN [--yes --sha256 HASH], disable \
                 MACHINE PLUGIN, set MACHINE PLUGIN KEY VALUE, remove PLUGIN [--yes], or logs MACHINE PLUGIN.",
            ));
        }
    };
    Ok(Parsed { command: Command::Plugins(change), json })
}

fn parse_disk(rest: &[String]) -> std::result::Result<Parsed<'_>, Problem> {
    let split = Split::new("disk", rest, &[DISK_FOLDER], &[DELETE, JSON])?;
    let folder = split.value(DISK_FOLDER);
    let delete = split.has(DELETE);
    let json = split.has(JSON);
    let command = match split.words.as_slice() {
        [name, "list"] if folder.is_none() && !delete => Command::Disk { name, change: DiskChange::List },
        [name, "add", gib] if !delete => Command::Disk { name, change: DiskChange::Add { gib, folder } },
        [name, "attach", path] if folder.is_none() && !delete => {
            Command::Disk { name, change: DiskChange::Attach { path } }
        }
        [name, "grow", path, gib] if folder.is_none() && !delete => {
            Command::Disk { name, change: DiskChange::Grow { path, gib } }
        }
        [name, "remove", path] if folder.is_none() => {
            Command::Disk { name, change: DiskChange::Remove { path, delete } }
        }
        _ => {
            return Err(mistake(
                "disk needs a machine and list, add GIB [--folder PATH], attach PATH, grow PATH GIB, or remove PATH [--delete].",
            ));
        }
    };
    Ok(Parsed { command, json })
}

fn parse_mcp_folder(rest: &[String]) -> std::result::Result<Parsed<'_>, Problem> {
    let split = Split::new("mcp-folder", rest, &[], &[HIDDEN, JSON])?;
    let hidden = split.has(HIDDEN);
    let (name, change) = match *split.words.as_slice() {
        [name, "list"] if !hidden => (name, McpFolderChange::List),
        [name, "add", folder, path, mode] => (name, McpFolderChange::Add { folder, path, mode, hidden }),
        [name, "remove", folder] if !hidden => (name, McpFolderChange::Remove { folder }),
        _ => {
            return Err(mistake(
                "mcp-folder needs a machine and list, add NAME PATH read|write|read-write [--hidden], or remove NAME.",
            ));
        }
    };
    Ok(Parsed { command: Command::McpFolder { name, change }, json: split.has(JSON) })
}

fn parse_pci(rest: &[String]) -> std::result::Result<Parsed<'_>, Problem> {
    let split = Split::new("pci", rest, &[], &[JSON])?;
    let json = split.has(JSON);
    let change = match *split.words.as_slice() {
        ["list"] => PciChange::List { machine: None },
        ["list", machine] => PciChange::List { machine: Some(machine) },
        ["add", machine, bdf] => PciChange::Add { machine, bdf },
        ["remove", machine, bdf] => PciChange::Remove { machine, bdf },
        ["setup", bdf] if !json => PciChange::Setup { bdf },
        ["setup", _] => return Err(mistake("pci setup has no option --json.")),
        _ => {
            return Err(mistake(
                "pci needs list [MACHINE], add MACHINE BDF, remove MACHINE BDF, or setup BDF.",
            ));
        }
    };
    Ok(Parsed { command: Command::Pci(change), json })
}

#[test]
fn server_selection_requires_one_unambiguous_disc_kind_and_index() {
    let args =
        ["new", "vm", "--iso", "a.iso", "--kind", "windows", "--windows-server-index", "4"].map(String::from);
    let Command::New { options, .. } = parse(&args).unwrap().command else { panic!() };
    assert_eq!(options.windows_server_index, Some("4"));
    for (key, value) in [("--windows-server-index", "2"), ("--iso", "b.iso"), ("--kind", "plain")] {
        let mut repeated = args.to_vec();
        repeated.extend([key.to_owned(), value.to_owned()]);
        assert!(parse(&repeated).is_err(), "{key}");
    }
}
