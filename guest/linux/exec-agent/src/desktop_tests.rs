//! Commands for a pretend desktop: a logind and a systemd that say what the test wrote down.

use super::*;
use crate::cgroup::tests::{Pretend, can_make_groups};
use crate::exec::Runner;
use crate::test_host::{Host, exec_open};
use guesthouse_guest_exec::{ExecResultPayload, OpenKind};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{chown, symlink};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

const SECRET: &str = "hunter2";
const TOOL: &str = r#"#!/bin/sh
here=${0%/*}
case "$*" in
    "show-user $(id -u) --property=Sessions") exec cat "$here/user" ;;
    "show-session "*) exec cat "$here/session-$2" ;;
    "--user show-environment")
        [ "$XDG_RUNTIME_DIR" = "$here/$(id -u)" ] && [ "$DBUS_SESSION_BUS_ADDRESS" ] && exec cat "$here/environment" ;;
esac
exit 1
"#;
const OF_KDE: &str = "HOME=/other\nTOKEN=hunter2\nWAYLAND_DISPLAY=wayland-7\nDISPLAY=:3\nXAUTHORITY=/run/x\n\
    XDG_CURRENT_DESKTOP=KDE\nXDG_SESSION_ID=old\nKDE_FULL_SESSION=true\nKDE_APPLICATIONS_AS_SCOPE=1\n\
    QT_WAYLAND_RECONNECT=1\nLANG=de_DE.UTF-8\nXDG_DATA_DIRS=$'/a b\\'c:/\\303\\244'\nPATH=/evil\nLD_PRELOAD=/evil.so\n";

struct Pc {
    folder: PathBuf,
    uid: u32,
    _screen: Option<UnixListener>,
}

impl Pc {
    /// Nobody is signed in.
    fn empty() -> Self {
        static NUMBER: AtomicU64 = AtomicU64::new(0);
        let number = NUMBER.fetch_add(1, Ordering::Relaxed);
        let folder = std::env::temp_dir().join(format!("exec-agent-{}-desktop-{number}", std::process::id()));
        let uid = match sys::effective_uid() {
            0 => sys::user_by_name("daemon").unwrap().unwrap().uid,
            uid => uid,
        };
        fs::create_dir_all(folder.join(uid.to_string())).unwrap();
        // Not by this process: another test's child could still have the file open when it is to run.
        let mut writer = Command::new("sh")
            .args(["-c", "cat > \"$0\" && chmod 755 \"$0\"", folder.join("tool").to_str().unwrap()])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        writer.stdin.take().unwrap().write_all(TOOL.as_bytes()).unwrap();
        assert!(writer.wait().unwrap().success());
        Self { folder, uid, _screen: None }
    }

    /// With KDE on Wayland on the screen.
    fn new() -> Self {
        let mut pc = Self::empty();
        pc.session("2", &[]);
        pc.write("user", "Sessions=2\n");
        pc.write("environment", OF_KDE);
        pc._screen = Some(UnixListener::bind(pc.runtime().join("wayland-7")).unwrap());
        pc
    }

    fn runtime(&self) -> PathBuf {
        self.folder.join(self.uid.to_string())
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.folder.join(name), text).unwrap();
    }

    /// A session as logind tells of it, with what is different about it.
    fn session(&self, id: &str, changes: &[(&str, &str)]) {
        let (id_text, uid) = (id.to_owned(), self.uid.to_string());
        let usual = [
            ("Id", id_text.as_str()),
            ("User", &uid),
            ("Seat", "seat0"),
            ("Type", "wayland"),
            ("Class", "user"),
            ("State", "active"),
            ("LockedHint", "no"),
            ("Display", ""),
            ("Leader", ""),
        ];
        let mut text = String::new();
        for (name, value) in usual {
            let changed = changes.iter().find(|(changed, _)| *changed == name);
            text += &format!("{name}={}\n", changed.map_or(value, |(_, value)| value));
        }
        self.write(&format!("session-{id}"), &text);
    }

    /// What the process with this number was started with.
    fn process(&self, number: &str, environment: &str) {
        fs::create_dir_all(self.folder.join("processes").join(number)).unwrap();
        self.write(&format!("processes/{number}/environ"), &environment.replace('\n', "\0"));
    }

    fn desktop(&self) -> Desktop {
        let tool = self.folder.join("tool").to_str().unwrap().to_owned();
        Desktop {
            loginctl: tool.clone(),
            systemctl: tool,
            runtime_folders: self.folder.clone(),
            processes: self.folder.join("processes"),
            answer_for: Duration::from_secs(10),
        }
    }

    fn run_with(&self, desktop: Desktop, open: ExecOpen) -> (String, ExecResultPayload) {
        let group = Pretend::new(false);
        let opener = group.opener();
        let user = (sys::effective_uid() == 0).then(|| "daemon".to_owned());
        let runner = Runner::new(None, user).with_desktop(desktop);
        let mut host = Host::new(4, move |ticket, open| {
            runner.serve_in(Ok(opener()), ticket, &open, Instant::now());
        });
        let stream_id = host.open(&OpenKind::Exec(ExecOpen { desktop: true, ..open }));
        let (said, result) = host.finish_exec(stream_id);
        (String::from_utf8(said.stdout).unwrap(), result)
    }

    fn run(&self, open: ExecOpen) -> (String, ExecResultPayload) {
        self.run_with(self.desktop(), open)
    }

    /// What a command finds in its environment.
    fn environment(&self) -> BTreeMap<String, String> {
        let (said, result) = self.run(exec_open("env", &[]));
        assert_eq!((result.exit_code, result.error), (Some(0), None), "{result:?}");
        said.lines().filter_map(|line| line.split_once('=')).map(|(a, b)| (a.into(), b.into())).collect()
    }

    /// Why nothing ran.
    #[track_caller]
    fn refusal(&self) -> String {
        let (said, result) = self.run(exec_open("echo", &["ran"]));
        assert_eq!((result.exit_code, result.error), (None, Some(ExecError::NoDesktopSession)), "{result:?}");
        let why = result.message.unwrap();
        assert!(said.is_empty() && !why.contains(SECRET), "{said} {why}");
        why
    }
}

impl Drop for Pc {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.folder);
    }
}

#[test]
fn a_command_finds_what_the_desktops_programs_have_and_no_more() {
    let pc = Pc::new();
    let found = pc.environment();
    let runtime = pc.runtime().display().to_string();
    let bus = format!("unix:path={runtime}/bus");
    for (name, value) in [
        ("XDG_RUNTIME_DIR", runtime.as_str()),
        ("DBUS_SESSION_BUS_ADDRESS", &bus),
        ("WAYLAND_DISPLAY", "wayland-7"),
        ("DISPLAY", ":3"),
        ("XAUTHORITY", "/run/x"),
        ("XDG_CURRENT_DESKTOP", "KDE"),
        ("XDG_SESSION_TYPE", "wayland"),
        // logind's word, and not one that is left over from a session before.
        ("XDG_SESSION_ID", "2"),
        ("XDG_SEAT", "seat0"),
        ("KDE_FULL_SESSION", "true"),
        ("QT_WAYLAND_RECONNECT", "1"),
        ("LANG", "de_DE.UTF-8"),
        ("XDG_DATA_DIRS", "/a b'c:/ä"),
    ] {
        assert_eq!(found.get(name).map(String::as_str), Some(value), "{name}");
    }
    for name in ["TOKEN", "LD_PRELOAD", "KDE_APPLICATIONS_AS_SCOPE", "LC_ALL"] {
        assert_eq!(found.get(name), None, "{name}");
    }
    assert_ne!(found["HOME"], "/other");
    assert!(!found["PATH"].contains("evil"));
    // Without the desktop it is as it was.
    let (said, _) = pc.run_with(pc.desktop(), exec_open("env", &[]));
    assert!(said.contains("WAYLAND_DISPLAY"));
}

#[test]
fn what_the_host_sets_counts_before_the_session() {
    let pc = Pc::new();
    let env = vec![("WAYLAND_DISPLAY".to_owned(), "mine".to_owned()), ("LANG".to_owned(), String::new())];
    let script = "echo \"$WAYLAND_DISPLAY|$LANG|$DISPLAY\"";
    let (said, result) = pc.run(ExecOpen { env, ..exec_open("sh", &["-c", script]) });
    assert_eq!((said.as_str(), result.error), ("mine||:3\n", None));
}

#[test]
fn without_a_desktop_of_the_users_own_nothing_runs() {
    assert!(Pc::empty().refusal().contains("isn't signed in"));
    let pc = Pc::new();
    pc.write("user", "Sessions=\n");
    assert!(pc.refusal().contains("isn't signed in"));
    pc.write("user", "Sessions=2\n");
    for changes in [
        [("User", "4294967294")],
        [("Class", "greeter")],
        [("Class", "lock-screen")],
        [("Class", "manager")],
        [("Type", "tty")],
        [("Type", "unspecified")],
    ] {
        pc.session("2", &changes);
        assert!(pc.refusal().contains("isn't signed in"), "{changes:?}");
    }
    for state in ["online", "closing", "opening"] {
        pc.session("2", &[("State", state)]);
        assert!(pc.refusal().contains("isn't the one on the guest's screen"), "{state}");
    }
    // A locked one is there.
    pc.session("2", &[("LockedHint", "yes")]);
    assert_eq!(pc.environment()["XDG_SESSION_ID"], "2");
}

#[test]
fn a_desktop_without_a_display_is_still_starting() {
    let mut pc = Pc::new();
    pc.write("environment", "LANG=C\n");
    assert!(pc.refusal().contains("still starting"));
    // The one of a session that is over, whose compositor is gone.
    pc.write("environment", OF_KDE);
    pc._screen = None;
    fs::remove_file(pc.runtime().join("wayland-7")).unwrap();
    assert!(pc.refusal().contains("still starting"));
    fs::remove_file(pc.folder.join("environment")).unwrap();
    assert!(pc.refusal().contains("still starting"));
}

#[test]
fn an_x11_desktop_has_no_wayland_and_logind_may_know_its_display() {
    let pc = Pc::new();
    pc.session("2", &[("Type", "x11"), ("Display", ":0")]);
    let found = pc.environment();
    assert_eq!((found["DISPLAY"].as_str(), found["XDG_SESSION_TYPE"].as_str()), (":3", "x11"));
    assert_eq!(found.get("WAYLAND_DISPLAY"), None);
    pc.write("environment", "LANG=C\n");
    assert_eq!(pc.environment()["DISPLAY"], ":0");
    pc.session("2", &[("Type", "x11")]);
    assert!(pc.refusal().contains("still starting"));
}

#[test]
fn the_session_on_the_screen_goes_before_one_over_the_network() {
    let pc = Pc::new();
    pc.write("user", "Sessions=9 c3 ../2 2 1\n");
    pc.session("9", &[("Seat", "")]);
    pc.session("1", &[("Class", "manager"), ("Type", "unspecified")]);
    // There is nothing of c3, as it just ended.
    assert_eq!(pc.environment()["XDG_SESSION_ID"], "2");
    pc.session("2", &[("State", "closing")]);
    let found = pc.environment();
    assert_eq!((found["XDG_SESSION_ID"].as_str(), found.get("XDG_SEAT")), ("9", None));
}

/// A user's own X11 desktop on the screen and one over the network, with one systemd for both.
fn two_x11_desktops() -> Pc {
    let pc = Pc::new();
    pc.write("user", "Sessions=2 5\n");
    pc.session("2", &[("Type", "x11"), ("Display", ":0"), ("Leader", "700")]);
    pc.session("5", &[("Type", "x11"), ("Display", ":3"), ("Seat", "")]);
    pc
}

#[test]
fn a_command_never_has_the_display_of_another_session_than_its_own() {
    // The one over the network started last, so systemd has its display, `:3`.
    let pc = two_x11_desktops();
    let why = pc.refusal();
    assert!(why.contains("more than one desktop"), "{why}");
    for value in [":0", ":3", "/run/x", "KDE"] {
        assert!(!why.contains(value), "{why}");
    }
    // Still so while that one is signing out.
    pc.session("5", &[("Type", "x11"), ("Display", ":3"), ("Seat", ""), ("State", "closing")]);
    assert!(pc.refusal().contains("more than one desktop"));

    // Whichever is picked, systemd's counts where it is of that one.
    let pc = two_x11_desktops();
    pc.session("2", &[("Type", "x11"), ("Display", ":0"), ("State", "online")]);
    let found = pc.environment();
    let of = |name: &str| found.get(name).map(String::as_str);
    assert_eq!(
        (of("XDG_SESSION_ID"), of("DISPLAY"), of("XAUTHORITY")),
        (Some("5"), Some(":3"), Some("/run/x"))
    );
    let pc = two_x11_desktops();
    pc.write("environment", &OF_KDE.replace("DISPLAY=:3", "DISPLAY=:0.0"));
    let found = pc.environment();
    assert_eq!((found["XDG_SESSION_ID"].as_str(), found["DISPLAY"].as_str()), ("2", ":0.0"));
}

#[test]
fn the_sessions_first_process_may_know_its_display() {
    let pc = two_x11_desktops();
    let own = "DISPLAY=:0\nXAUTHORITY=/run/own\nXDG_CURRENT_DESKTOP=XFCE\nXDG_SESSION_ID=2\nTOKEN=hunter2\n";
    pc.process("700", own);
    // logind doesn't always know it.
    for display in [":0", ""] {
        pc.session("2", &[("Type", "x11"), ("Display", display), ("Leader", "700")]);
        let found = pc.environment();
        for (name, value) in [
            ("DISPLAY", ":0"),
            ("XAUTHORITY", "/run/own"),
            ("XDG_CURRENT_DESKTOP", "XFCE"),
            ("XDG_SESSION_ID", "2"),
        ] {
            assert_eq!(found.get(name).map(String::as_str), Some(value), "{name}");
        }
        assert_eq!((found.get("KDE_FULL_SESSION"), found.get("TOKEN")), (None, None));
    }
    // Of another session, as when the number is another process's by now, or of no display.
    for other in [own.replace("ID=2", "ID=9"), own.replace("DISPLAY=:0\n", ""), own.replace("Y=:0", "Y=:7")] {
        pc.process("700", &other);
        pc.session("2", &[("Type", "x11"), ("Display", ":0"), ("Leader", "700")]);
        assert!(pc.refusal().contains("more than one desktop"), "{other}");
    }
}

#[test]
fn a_wayland_desktop_beside_another_has_its_own_display_too() {
    let pc = Pc::new();
    pc.write("user", "Sessions=2 5\n");
    let refuses = || pc.refusal().contains("more than one desktop");
    // An X11 one, whose display is beside the Wayland one's in systemd.
    pc.session("5", &[("Type", "x11"), ("Display", ":3"), ("Seat", "")]);
    assert!(refuses());
    pc.session("5", &[("Type", "x11"), ("Display", ":4"), ("Seat", "")]);
    assert_eq!(pc.environment()["WAYLAND_DISPLAY"], "wayland-7");
    // Another on Wayland, of which logind knows no display.
    pc.session("5", &[("Seat", "")]);
    pc.write("environment", &OF_KDE.replace("SESSION_ID=old", "SESSION_ID=5"));
    assert!(refuses());
    // Its display went with it, and only its name is left.
    pc.session("5", &[("Seat", ""), ("State", "closing")]);
    assert_eq!(pc.environment()["XDG_SESSION_ID"], "2");
    pc.session("5", &[("Seat", "")]);
    pc.write("environment", OF_KDE);
    pc.session("2", &[("Leader", "700")]);
    pc.process("700", "XDG_SESSION_ID=2\nWAYLAND_DISPLAY=wayland-7\n");
    assert_eq!(pc.environment()["XDG_CURRENT_DESKTOP"], "KDE");
    pc.process("700", "XDG_SESSION_ID=2\nWAYLAND_DISPLAY=wayland-8\n");
    let _screen = UnixListener::bind(pc.runtime().join("wayland-8")).unwrap();
    let found = pc.environment();
    assert_eq!((found["WAYLAND_DISPLAY"].as_str(), found.get("XDG_CURRENT_DESKTOP")), ("wayland-8", None));
}

#[test]
fn an_x_servers_name_may_have_a_screen_and_a_host() {
    let same = |a: &str, b: &str| x_server(a.as_bytes()) == x_server(b.as_bytes());
    assert!(same(":0", ":0.0") && same("unix:0", ":0.1") && same("a.b:10.0", "a.b:10"));
    assert!(!same(":0", ":10") && !same("a:0", "b:0") && !same("a:0", ":0") && !same("", ":0"));
}

#[test]
fn guesthouses_own_desktop_says_itself_what_its_programs_have() {
    let pc = Pc::new();
    let own = "DBUS_SESSION_BUS_ADDRESS=unix:path=/tmp/dbus-1,guid=2\nXDG_SESSION_ID=2\nWAYLAND_DISPLAY=wayland-7\n\
               GBM_BACKEND=x\nTOKEN=hunter2\n";
    let file = pc.runtime().join(OWN_SESSION);
    let write = |path: &Path, text: &str| {
        fs::write(path, text).unwrap();
        chown(path, Some(pc.uid), None).unwrap();
    };
    write(&file, own);
    pc.session("2", &[("Type", "tty")]);
    let found = pc.environment();
    assert_eq!(found["DBUS_SESSION_BUS_ADDRESS"], "unix:path=/tmp/dbus-1,guid=2");
    assert_eq!((found["XDG_SESSION_TYPE"].as_str(), found["GBM_BACKEND"].as_str()), ("wayland", "x"));
    // What systemd has isn't this desktop's.
    assert_eq!((found.get("DISPLAY"), found.get("TOKEN")), (None, None));

    // Of a session that is over.
    write(&file, &own.replace("ID=2", "ID=1"));
    assert!(pc.refusal().contains("isn't signed in"));
    // The agent may read more than the user, so it follows no link of the user's.
    let elsewhere = pc.folder.join("elsewhere");
    write(&elsewhere, own);
    fs::remove_file(&file).unwrap();
    symlink(&elsewhere, &file).unwrap();
    assert!(pc.refusal().contains("isn't signed in"));
}

/// A tool that takes a second, as one that waits for a service which doesn't come.
fn slow(pc: &Pc) -> Desktop {
    let slow = pc.folder.join("slow");
    let script = "printf '#!/bin/sh\\nexec sleep 1\\n' > \"$0\" && chmod 755 \"$0\"";
    assert!(Command::new("sh").args(["-c", script]).arg(&slow).status().unwrap().success());
    Desktop { loginctl: slow.to_str().unwrap().to_owned(), ..pc.desktop() }
}

#[test]
fn the_commands_own_time_and_the_tools_end_the_looking() {
    let pc = Pc::new();
    let open = |timeout_ms| ExecOpen { timeout_ms, ..exec_open("echo", &["ran"]) };
    let (said, result) = pc.run_with(slow(&pc), open(Some(100)));
    assert_eq!((said.as_str(), result.error, result.exit_code), ("", Some(ExecError::Timeout), None));
    let hurried = Desktop { answer_for: Duration::from_millis(100), ..slow(&pc) };
    let (said, result) = pc.run_with(hurried, open(None));
    assert_eq!((said.as_str(), result.error), ("", Some(ExecError::NoDesktopSession)));
    assert!(result.message.unwrap().contains("doesn't say who is signed in"));
}

#[test]
fn a_guest_without_logind_is_no_guest_that_is_still_starting() {
    let pc = Pc::new();
    let desktop = Desktop { loginctl: "/no/such/loginctl".to_owned(), ..pc.desktop() };
    let (_, result) = pc.run_with(desktop, exec_open("true", &[]));
    assert_eq!(result.error, Some(ExecError::StartFailed));
    assert!(result.message.unwrap().contains("session can't be looked for"));
}

#[test]
fn root_has_no_desktop() {
    let pc = Pc::new();
    let (said, result) = pc.run(ExecOpen { admin: true, ..exec_open("echo", &["ran"]) });
    assert_eq!((said.as_str(), result.error), ("", Some(ExecError::StartFailed)));
    assert!(result.message.unwrap().contains("desktop session"));
}

#[test]
fn a_command_of_the_desktop_ends_with_all_it_started() {
    if !can_make_groups() {
        return;
    }
    let pc = Pc::new();
    let user = (sys::effective_uid() == 0).then(|| "daemon".to_owned());
    let runner = Runner::new(None, user).with_desktop(pc.desktop());
    let mut host = Host::new(4, move |ticket, open| runner.serve(ticket, &open));
    let script = "echo $WAYLAND_DISPLAY; setsid sh -c 'echo $$; exec sleep 600' & sleep 600";
    let open = ExecOpen { desktop: true, timeout_ms: Some(2000), ..exec_open("sh", &["-c", script]) };
    let stream_id = host.open(&OpenKind::Exec(open));
    let (said, result) = host.finish_exec(stream_id);
    assert_eq!((result.error, result.killed_children), (Some(ExecError::Timeout), true), "{result:?}");
    let said = String::from_utf8(said.stdout).unwrap();
    let words: Vec<_> = said.split_ascii_whitespace().collect();
    assert_eq!((words.len(), words[0]), (2, "wayland-7"), "{said}");
    assert!(!Path::new("/proc").join(words[1]).join("exe").exists(), "{said}");
}

#[test]
fn systemds_quotes_are_read() {
    let value = |line: &str| read_variable(line.as_bytes()).map(|(_, value)| value.into_vec());
    for (line, plain) in [
        ("A=plain b", &b"plain b"[..]),
        ("A=", b""),
        ("A=\"\"", b""),
        ("A=x=y", b"x=y"),
        ("A=$'a\\'b\\\\c\\n\\t\\033\\\"'", b"a'b\\c\n\t\x1b\""),
        ("A=$HOME", b"$HOME"),
    ] {
        assert_eq!(value(line).as_deref(), Some(plain), "{line}");
    }
    for line in ["", "no variable", "A=$'\\'", "A=$'\\9'", "A=$'\\08x'", "A=$'\\00'", "A=$'\\000'"] {
        assert_eq!(value(line), None, "{line}");
    }
}
