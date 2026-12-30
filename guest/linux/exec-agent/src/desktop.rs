//! The desktop session that the guest's user is signed in to, and what a program finds in its environment there.
//!
//! logind says which session it is, and the user's own systemd what the programs of its desktop have. Both are
//! asked by their own tools, which run as that user and in the command's cgroup, so they have no more rights than
//! the command and end with it. Guesthouse's own Ubuntu desktop has no systemd that knows of it, and writes the same
//! down in [`OWN_SESSION`].
//!
//! A user has one systemd for all sessions, and it has what the desktop that started last told it. With a second
//! desktop, as over the network, that can be the display of the other one ([`is_of_another`]). A command then has
//! what the picked session's first process was started with, if that has its display, or isn't started.
//!
//! Only variables in [`NAMES`] and [`PREFIXES`] go on to the command, and what is in one is never said to the host
//! or in the log: a person keeps tokens in that environment too.

use crate::account::Account;
use crate::cgroup::Group;
use crate::child::{Child, Environment, State};
use crate::exec::NotStarted;
use crate::link::Control;
use crate::sys::{self, Kind};
use guesthouse_guest_exec::{ExecError, ExecOpen};
use std::collections::BTreeMap;
use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io::{ErrorKind, PipeReader, Read};
use std::os::fd::AsFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What Guesthouse's own Ubuntu desktop writes into the user's runtime folder, a `NAME=value` a line.
const OWN_SESSION: &str = "nvfwd-session.env";
/// How long logind or systemd has for one answer. They need some milliseconds, or don't answer at all.
const ANSWER_FOR: Duration = Duration::from_secs(5);
/// Far more than an answer has, a big environment too.
const MOST_ANSWER_BYTES: usize = 1024 * 1024;
const MOST_OWN_SESSION_BYTES: u64 = 64 * 1024;
const MOST_LEADER_BYTES: u64 = 1024 * 1024;
/// More than a person has, and each takes a program's start.
const MOST_SESSIONS: usize = 32;

/// What makes a program part of the desktop, looks and speaks as the others there, and draws with the same card.
const NAMES: [&str; 38] = [
    "DBUS_SESSION_BUS_ADDRESS",
    "WAYLAND_DISPLAY",
    "DISPLAY",
    "XAUTHORITY",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_DESKTOP",
    "DESKTOP_SESSION",
    "XDG_SESSION_ID",
    "XDG_SESSION_TYPE",
    "XDG_SESSION_CLASS",
    "XDG_SESSION_PATH",
    "XDG_SEAT",
    "XDG_SEAT_PATH",
    "XDG_VTNR",
    "XDG_MENU_PREFIX",
    "XDG_CONFIG_DIRS",
    "XDG_DATA_DIRS",
    "GNOME_DESKTOP_SESSION_ID",
    "LANG",
    "LANGUAGE",
    "XMODIFIERS",
    "XCURSOR_THEME",
    "XCURSOR_SIZE",
    "GDK_BACKEND",
    "SDL_VIDEODRIVER",
    "SDL_VIDEO_DRIVER",
    "MOZ_ENABLE_WAYLAND",
    "ELECTRON_OZONE_PLATFORM_HINT",
    "GBM_BACKEND",
    "GALLIUM_DRIVER",
    "MESA_LOADER_DRIVER_OVERRIDE",
    "VK_DRIVER_FILES",
    "VK_ICD_FILENAMES",
    "LIBVA_DRIVER_NAME",
    "VDPAU_DRIVER",
    "ZINK_DEBUG",
    "__GLX_VENDOR_LIBRARY_NAME",
    "__EGL_VENDOR_LIBRARY_FILENAMES",
];
const PREFIXES: [&str; 4] = ["LC_", "KDE_", "QT_", "GTK_"];
/// Has KDE's programs move what they start into scopes of the user's systemd, where the command's end wouldn't
/// find it.
const NEVER: &str = "KDE_APPLICATIONS_AS_SCOPE";

/// Where to ask. A test has tools of its own.
#[derive(Debug, Clone)]
pub struct Desktop {
    pub loginctl: String,
    pub systemctl: String,
    /// Has the runtime folder of each user, by its number.
    pub runtime_folders: PathBuf,
    /// Has a folder for each process, by its number.
    pub processes: PathBuf,
    /// How long each of the two tools has.
    pub answer_for: Duration,
}

impl Default for Desktop {
    fn default() -> Self {
        Self {
            loginctl: "loginctl".to_owned(),
            systemctl: "systemctl".to_owned(),
            runtime_folders: "/run/user".into(),
            processes: "/proc".into(),
            answer_for: ANSWER_FOR,
        }
    }
}

/// For whom it is asked, and what ends the asking. The command and its time limit are the same as before.
struct Asking<'a> {
    desktop: &'a Desktop,
    account: &'a Account,
    /// Nothing is left in it once an answer is here.
    group: &'a Group,
    control: &'a Arc<Control>,
    time_up: Option<Instant>,
}

/// A session as logind tells of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Session {
    id: String,
    kind: String,
    seat: String,
    /// The X server's, which only some of the programs that sign a user in say.
    display: String,
    /// The process that signed the user in, by its number.
    leader: String,
    is_active: bool,
    /// The user has signed out, and something of it still runs.
    is_closing: bool,
}

impl Session {
    /// `None` if it isn't one of the user's own at all: a login screen belongs to another user or says that it is
    /// one, and systemd has a session for the user's services.
    fn read(text: &str, uid: u32) -> Option<Self> {
        let said: BTreeMap<_, _> = text.lines().filter_map(|line| line.split_once('=')).collect();
        let word = |name: &str| said.get(name).copied().unwrap_or_default();
        let is_the_users = word("User") == uid.to_string() && matches!(word("Class"), "user" | "user-early");
        is_the_users.then(|| Self {
            id: word("Id").to_owned(),
            kind: word("Type").to_owned(),
            seat: word("Seat").to_owned(),
            display: word("Display").to_owned(),
            leader: word("Leader").to_owned(),
            is_active: word("State") == "active",
            is_closing: word("State") == "closing",
        })
    }

    fn is_graphical(&self) -> bool {
        matches!(self.kind.as_str(), "wayland" | "x11")
    }

    /// The variable that has its display.
    fn display_name(&self) -> &'static OsStr {
        OsStr::new(if self.kind == "x11" { "DISPLAY" } else { "WAYLAND_DISPLAY" })
    }
}

/// The one that is on the screen, or else one that has no screen of the guest's, as over the network.
fn choose(sessions: &[Session]) -> Option<&Session> {
    let active = || sessions.iter().filter(|session| session.is_active);
    active().find(|session| !session.seat.is_empty()).or_else(|| active().next())
}

/// Whether what systemd has is of another of the user's desktops than the picked one. `leader` is what the picked
/// one's first process has.
///
/// An X server's display says it for sure, where logind or that process knows it. Else what speaks for another
/// session does: its X display, or its name, which some desktops tell systemd and others don't.
fn is_of_another(found: &Environment, session: &Session, leader: &Environment, others: &[&Session]) -> bool {
    let value = |name: &str| found.get(OsStr::new(name)).map(|value| value.as_bytes());
    let display = value("DISPLAY").map(x_server);
    let own = leader.get(session.display_name()).map(|own| own.as_bytes());
    if session.kind == "x11" {
        let known = Some(session.display.as_bytes()).filter(|known| !known.is_empty()).or(own);
        if let (Some(display), Some(known)) = (display, known) {
            return display != x_server(known);
        }
    } else if own.is_some_and(|own| value("WAYLAND_DISPLAY").is_some_and(|display| display != own)) {
        return true;
    }
    others.iter().filter(|other| !other.is_closing).any(|other| {
        let has_display =
            !other.display.is_empty() && display.is_some_and(|it| it == x_server(other.display.as_bytes()));
        has_display || value("XDG_SESSION_ID") == Some(other.id.as_bytes())
    })
}

/// The X server in a display's name, without the screen: `:0`, `:0.0` and `unix:0` are the same one.
fn x_server(display: &[u8]) -> (&[u8], &[u8]) {
    let at = display.iter().rposition(|byte| *byte == b':').unwrap_or(display.len());
    let (host, number) = display.split_at(at);
    let screen = number.iter().position(|byte| *byte == b'.').unwrap_or(number.len());
    (if host == b"unix" { b"" } else { host }, &number[..screen])
}

impl Desktop {
    /// What the command has on top of its account's environment. An error is that nothing was started.
    pub fn environment(
        &self,
        account: &Account,
        group: &Group,
        control: &Arc<Control>,
        time_up: Option<Instant>,
    ) -> Result<Environment, NotStarted> {
        self.look(&Asking { desktop: self, account, group, control, time_up })
    }

    fn look(&self, asking: &Asking<'_>) -> Result<Environment, NotStarted> {
        let (uid, name) = (asking.account.uid(), asking.account.name());
        let sessions = self.sessions(asking, uid)?;
        let own = self.own_session(uid);
        // logind takes that one for a text console, as it was before its desktop started.
        let own_id = own.get(OsStr::new("XDG_SESSION_ID")).cloned();
        let is_own = |session: &Session| own_id.as_ref().is_some_and(|id| id == session.id.as_str());
        let desktops: Vec<_> =
            sessions.into_iter().filter(|session| session.is_graphical() || is_own(session)).collect();
        if desktops.is_empty() {
            return Err(no_session(format!("{name} isn't signed in to a desktop in this guest")));
        }
        let Some(session) = choose(&desktops) else {
            return Err(no_session(format!("{name}'s desktop isn't the one on the guest's screen now")));
        };
        let runtime = self.runtime_folders.join(uid.to_string());
        let mut bus = OsString::from("unix:path=");
        bus.push(runtime.join("bus"));
        let mut found = Environment::from([
            ("XDG_RUNTIME_DIR".into(), runtime.into_os_string()),
            ("DBUS_SESSION_BUS_ADDRESS".into(), bus),
        ]);
        let more = if is_own(session) {
            own
        } else {
            let of_systemd = self.of_systemd(asking, &found)?;
            let others: Vec<_> = desktops.iter().filter(|other| other.id != session.id).collect();
            self.of_session(of_systemd, session, &others).ok_or_else(|| {
                no_session(format!(
                    "{name} is signed in to more than one desktop, and systemd has the display of another one than \
                     the one this would run in: sign out of the others, and in to that one again"
                ))
            })?
        };
        found.extend(more.into_iter().filter(|(name, _)| is_wanted(name)));
        self.finish(found, session, uid).ok_or_else(|| {
            no_session(format!("{name}'s desktop is still starting, or doesn't tell systemd its display"))
        })
    }

    fn sessions(&self, asking: &Asking<'_>, uid: u32) -> Result<Vec<Session>, NotStarted> {
        let user = uid.to_string();
        let nothing = Environment::new();
        // It fails for a user who isn't signed in at all.
        let user = asking.ask(&self.loginctl, &["show-user", &user, "--property=Sessions"], &nothing)?;
        let user = String::from_utf8_lossy(&user);
        let ids = user.lines().find_map(|line| line.strip_prefix("Sessions=")).unwrap_or_default();
        let ids =
            ids.split_ascii_whitespace().filter(|id| id.bytes().all(|byte| byte.is_ascii_alphanumeric()));
        let mut sessions = Vec::new();
        for id in ids.take(MOST_SESSIONS) {
            // One that ended just now says nothing.
            let said = asking.ask(&self.loginctl, &["show-session", id], &nothing)?;
            sessions.extend(Session::read(&String::from_utf8_lossy(&said), uid));
        }
        Ok(sessions)
    }

    /// What the user's systemd starts the desktop's programs with, or nothing if there is none.
    fn of_systemd(&self, asking: &Asking<'_>, way: &Environment) -> Result<Environment, NotStarted> {
        let said = asking.ask(&self.systemctl, &["--user", "show-environment"], way)?;
        Ok(said.split(|byte| *byte == b'\n').filter_map(read_variable).collect())
    }

    /// What systemd has, or what the session's first process has if the other is of another session. `None` if
    /// neither has this one's display.
    fn of_session(
        &self,
        of_systemd: Environment,
        session: &Session,
        others: &[&Session],
    ) -> Option<Environment> {
        if others.is_empty() {
            return Some(of_systemd);
        }
        let leader = self.of_leader(session);
        if !is_of_another(&of_systemd, session, &leader, others) {
            return Some(of_systemd);
        }
        let display = leader.get(session.display_name())?;
        let is_its_own = session.kind != "x11"
            || session.display.is_empty()
            || x_server(display.as_bytes()) == x_server(session.display.as_bytes());
        is_its_own.then_some(leader)
    }

    /// What the session's first process was started with, or nothing if the agent may not read that. Its number
    /// can be another process's by now, so it has to say itself that it is of this session.
    fn of_leader(&self, session: &Session) -> Environment {
        let read = || {
            let number: u32 = session.leader.parse().ok()?;
            let file = File::open(self.processes.join(number.to_string()).join("environ")).ok()?;
            let mut text = Vec::new();
            file.take(MOST_LEADER_BYTES).read_to_end(&mut text).ok()?;
            Some(text)
        };
        let text = read().unwrap_or_default();
        let found: Environment = plain_variables(&text, 0).collect();
        let is_its = found.get(OsStr::new("XDG_SESSION_ID")).is_some_and(|id| *id == *session.id);
        if is_its { found } else { Environment::new() }
    }

    /// What Guesthouse's own Ubuntu desktop wrote down, or nothing in any other guest. The user could put anything
    /// at that name, so only a plain file of the user's own counts.
    fn own_session(&self, uid: u32) -> Environment {
        let read = || {
            let folder = sys::open_start(&self.runtime_folders.join(uid.to_string())).ok()?;
            let file = sys::open_file_at(folder.as_fd(), &CString::new(OWN_SESSION).ok()?).ok()?;
            let about = file.metadata().ok().filter(|about| about.is_file() && about.uid() == uid);
            about?;
            let mut text = Vec::new();
            file.take(MOST_OWN_SESSION_BYTES).read_to_end(&mut text).ok()?;
            Some(text)
        };
        let text = read().unwrap_or_default();
        plain_variables(&text, b'\n').collect()
    }

    /// Adds what logind knows for sure, and takes away a display that isn't this session's: a user's systemd can
    /// outlive a session, and still have the one before. `None` as long as the desktop has none.
    fn finish(&self, mut found: Environment, session: &Session, uid: u32) -> Option<Environment> {
        let is_x11 = session.kind == "x11";
        let kind = if is_x11 { "x11" } else { "wayland" };
        for (name, value) in
            [("XDG_SESSION_ID", session.id.as_str()), ("XDG_SEAT", &session.seat), ("XDG_SESSION_TYPE", kind)]
        {
            if value.is_empty() {
                found.remove(OsStr::new(name));
            } else {
                found.insert(name.into(), value.into());
            }
        }
        if is_x11 {
            if !found.contains_key(OsStr::new("DISPLAY")) && !session.display.is_empty() {
                found.insert("DISPLAY".into(), session.display.clone().into());
            }
            found.remove(OsStr::new("WAYLAND_DISPLAY"));
            return found.contains_key(OsStr::new("DISPLAY")).then_some(found);
        }
        let display = found.get(OsStr::new("WAYLAND_DISPLAY"))?;
        self.is_there(display, uid).then_some(found)
    }

    /// Whether a compositor has its socket there. One with a folder in its name isn't looked for, as that can be on
    /// a drive that never answers.
    fn is_there(&self, display: &OsStr, uid: u32) -> bool {
        if display.as_bytes().contains(&b'/') {
            return true;
        }
        let folder = sys::open_start(&self.runtime_folders.join(uid.to_string()));
        folder.is_ok_and(|folder| {
            CString::new(display.as_bytes())
                .is_ok_and(|name| sys::look_at(folder.as_fd(), &name).is_ok_and(|kind| kind == Kind::Special))
        })
    }
}

fn no_session(why: String) -> NotStarted {
    NotStarted { error: ExecError::NoDesktopSession, why }
}

fn is_wanted(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        name != NEVER && (NAMES.contains(&name) || PREFIXES.iter().any(|prefix| name.starts_with(prefix)))
    })
}

fn split(line: &[u8]) -> Option<(OsString, &[u8])> {
    let at = line.iter().position(|byte| *byte == b'=')?;
    Some((OsString::from_vec(line[..at].to_vec()), &line[at + 1..]))
}

/// Variables written as they are, with this between two of them.
fn plain_variables(text: &[u8], between: u8) -> impl Iterator<Item = (OsString, OsString)> {
    text.split(move |byte| *byte == between)
        .filter_map(|line| split(line).map(|(name, value)| (name, OsString::from_vec(value.to_vec()))))
}

/// A line of `systemctl show-environment`, which writes a value for a shell to read.
fn read_variable(line: &[u8]) -> Option<(OsString, OsString)> {
    let (name, value) = split(line)?;
    let value = match value {
        b"\"\"" => Vec::new(),
        [b'$', b'\'', quoted @ .., b'\''] => unquote(quoted)?,
        plain => plain.to_vec(),
    };
    Some((name, OsString::from_vec(value)))
}

/// What is between `$'` and `'`.
fn unquote(text: &[u8]) -> Option<Vec<u8>> {
    let (mut plain, mut left) = (Vec::with_capacity(text.len()), text);
    while let Some((&byte, rest)) = left.split_first() {
        left = rest;
        if byte != b'\\' {
            plain.push(byte);
            continue;
        }
        let (&escaped, rest) = left.split_first()?;
        left = rest;
        plain.push(match escaped {
            b'a' => 7,
            b'b' => 8,
            b'f' => 12,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'v' => 11,
            b'\\' | b'\'' | b'"' => escaped,
            b'0'..=b'3' => {
                let (more, rest) = left.split_at_checked(2)?;
                left = rest;
                more.iter().try_fold(escaped - b'0', |number, digit| {
                    matches!(digit, b'0'..=b'7').then(|| number * 8 + (digit - b'0'))
                })?
            }
            _ => return None,
        });
    }
    (!plain.contains(&0)).then_some(plain)
}

impl Asking<'_> {
    /// What the tool says, which is nothing if it fails: whoever it is about isn't there then.
    fn ask(&self, tool: &str, words: &[&str], environment: &Environment) -> Result<Vec<u8>, NotStarted> {
        let open = ExecOpen {
            command: tool.to_owned(),
            args: words.iter().map(|word| (*word).to_owned()).collect(),
            cwd: Some("/".to_owned()),
            env: vec![("LC_ALL".to_owned(), "C".to_owned())],
            admin: false,
            unprivileged: false,
            desktop: false,
            stdin: false,
            timeout_ms: None,
            lens: None,
        };
        let control = self.control.clone();
        let started = Child::start(&open, self.account, environment, self.group, control, self.time_up);
        // Its errors aren't read, as the exit code says enough.
        let (child, _stdin, mut stdout, _stderr) = started?;
        let said = self.listen(&child, &mut stdout);
        let first = child.first_process();
        if said.is_err() || self.group.has_leftovers(first) {
            self.group.end_all(|| child.is_alive());
        }
        said
    }

    fn listen(&self, child: &Child, stdout: &mut PipeReader) -> Result<Vec<u8>, NotStarted> {
        let until = Instant::now() + self.desktop.answer_for;
        let until = self.time_up.map_or(until, |time_up| time_up.min(until));
        let (mut said, mut is_open) = (Vec::new(), true);
        loop {
            // Before the look at what changed, so a change right after it ends the wait below.
            self.control.wake.clear();
            let state = child.state();
            is_open = is_open && read_all(stdout, &mut said)?;
            match state {
                State::Starting | State::Running => {}
                State::Ended { exit_code: 0, .. } => return Ok(said),
                State::Ended { .. } => return Ok(Vec::new()),
                State::Failed(error, why) => {
                    let why = format!("the desktop session can't be looked for: {why}");
                    return Err(NotStarted { error, why });
                }
            }
            if let Some(error) = self.control.has_to_end(self.time_up) {
                let why = "the command was to end before its desktop session was found".to_owned();
                return Err(NotStarted { error, why });
            }
            if Instant::now() >= until {
                return Err(no_session(
                    "the guest's logind or systemd doesn't say who is signed in".to_owned(),
                ));
            }
            let wake = self.control.wake.as_fd();
            if is_open {
                sys::wait(&[wake, stdout.as_fd()], Some(until))
            } else {
                sys::wait(&[wake], Some(until))
            };
        }
    }
}

/// Reads what is there, and says whether there can be more.
fn read_all(stdout: &mut PipeReader, said: &mut Vec<u8>) -> Result<bool, NotStarted> {
    let mut piece = [0; 4096];
    loop {
        match stdout.read(&mut piece) {
            Ok(0) => return Ok(false),
            Ok(read) if said.len() + read > MOST_ANSWER_BYTES => {
                return Err(no_session("the guest's logind or systemd says far too much".to_owned()));
            }
            Ok(read) => said.extend_from_slice(&piece[..read]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(true),
            Err(_) => return Ok(false),
        }
    }
}

#[cfg(test)]
#[path = "desktop_tests.rs"]
mod tests;
