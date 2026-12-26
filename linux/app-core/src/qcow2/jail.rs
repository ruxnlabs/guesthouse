//! QSD gets a private mount and network namespace, then the ordinary QEMU Landlock and seccomp
//! jail. All image names inside are fixed. Bind open files, so links cannot redirect a later open.

use super::Image;
use super::programs::Programs;
use crate::disk_image::header;
use crate::failure::{Failure, Result};
use crate::trusted_program::STORE;
use guesthouse_daemon::handover::{KEPT_ABOVE, leave_open_at};
use guesthouse_jail::{Grant, Plan};
use rustix::io::fcntl_dupfd_cloexec;
use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};

pub(super) const SERVER: &str = "/qemu-storage-daemon";
const LISTENER: i32 = 3;
const EMPTY: i32 = 4;
const FIRST_FILE: i32 = 5;

fn path(index: usize) -> String {
    format!("/image-{index}")
}

fn node(index: usize, format: &str, read_only: bool, backing: Value) -> Value {
    let mut node = json!({
        "driver": format, "read-only": read_only, "cache": {"no-flush": false},
        "file": {"driver": "file", "filename": path(index), "locking": "on", "read-only": read_only}
    });
    if format == "qcow2" {
        node["backing"] = backing;
    }
    if !read_only {
        node["discard"] = "unmap".into();
        node["file"]["discard"] = "unmap".into();
    }
    node
}

fn graph(image: &Image, probe: bool) -> Value {
    let mut backing = Value::Null;
    for (i, file) in image.backing.iter().enumerate().rev() {
        backing = node(i + 1, &file.format, true, backing);
    }
    let mut main = node(0, "qcow2", probe || image.read_only, backing);
    main["node-name"] = "disk".into();
    main
}

pub(super) fn kept(file: impl AsFd) -> io::Result<OwnedFd> {
    Ok(fcntl_dupfd_cloexec(file, KEPT_ABOVE)?)
}

fn open(path: &str, format: &str, read_only: bool) -> Result<OwnedFd> {
    pinned(path, format, read_only).map_err(|why| Failure(format!("{path}: {why}")))
}

fn pinned(path: &str, format: &str, read_only: bool) -> Result<OwnedFd> {
    // Pin it before opening it for I/O. Even a name changed to a device between the
    // machine check and this open cannot open that device for the daemon.
    let flags = rustix::fs::OFlags::PATH | rustix::fs::OFlags::CLOEXEC;
    let found =
        File::from(rustix::fs::open(path, flags, rustix::fs::Mode::empty()).map_err(io::Error::from)?);
    if !found.metadata()?.is_file() {
        return Err(Failure::new("Not a disk image file."));
    }
    let pinned = format!("/proc/self/fd/{}", found.as_raw_fd());
    let file = OpenOptions::new().read(true).write(!read_only).open(&pinned)?;
    match format {
        "qcow2" => header::check_for_storage(&file)?,
        "raw" => {}
        _ => return Err(Failure::new("Unsupported backing file format.")),
    }
    Ok(kept(file)?)
}

pub(super) fn spawn(
    image: &Image,
    jail: &Path,
    probe: bool,
    listener: UnixListener,
    monitor: UnixStream,
) -> Result<Child> {
    let tools = Programs::find()?;
    let mut command = storage_command(&tools.env, &tools.bwrap, probe);
    let files = prepare(&mut command, image, jail, &tools.daemon, probe, listener, monitor)?;
    let placed: Vec<_> = files.iter().map(|(file, number)| (file, *number)).collect();
    leave_open_at(&mut command, &placed);
    if probe {
        command.stderr(Stdio::piped());
    }
    Ok(crate::daemon::detached(&mut command).spawn()?)
}

/// Logout can send TERM and HUP to the whole scope, including bubblewrap and its PID namespace.
/// A blocked signal survives exec even when QSD installs its own TERM handler. Keep
/// INT available to close abandoned images. If the supervisor itself is killed, QSD can
/// survive until the next start checks for a closed client and sends INT, or until
/// the session manager kills the scope. A read-only probe has no VMM to wait for.
fn storage_command(env: &Path, program: &Path, probe: bool) -> Command {
    if probe {
        return Command::new(program);
    }
    let mut command = Command::new(env);
    // A symlink to a multi-call coreutils executable can also supply env.
    command.arg0("env").args(["--block-signal=TERM,HUP", "--default-signal=INT"]).arg(program);
    command
}

fn prepare(
    command: &mut Command,
    image: &Image,
    jail: &Path,
    daemon: &Path,
    probe: bool,
    listener: UnixListener,
    monitor: UnixStream,
) -> Result<Vec<(OwnedFd, i32)>> {
    command
        .env_clear()
        .args([
            "--unshare-user",
            "--unshare-net",
            "--unshare-ipc",
            "--unshare-uts",
            "--unshare-pid",
            "--cap-drop",
            "ALL",
            "--disable-userns",
            "--chdir",
            "/",
            "--ro-bind",
        ])
        .arg(daemon)
        .args([SERVER, "--ro-bind"])
        .arg(jail)
        .arg("/jail");
    let mut plan = Plan::default();
    plan.grant(Grant::Run, SERVER);
    // A Nix executable names its loader and libraries by absolute store paths.
    if daemon.starts_with(STORE) || jail.canonicalize().is_ok_and(|path| path.starts_with(STORE)) {
        command.args(["--ro-bind", STORE, STORE]);
        plan.grant(Grant::Run, STORE);
    }
    for lib in ["/usr/lib", "/usr/lib64", "/lib", "/lib64"] {
        if Path::new(lib).is_dir() {
            command.args(["--ro-bind", lib, lib]);
            plan.grant(Grant::Run, lib);
        }
    }
    let cache = "/etc/ld.so.cache";
    command.args(["--ro-bind-try", cache, cache]);
    plan.grant(Grant::Read, cache);
    // QEMU probes OFD locking on /dev/null. An empty file in the jail suffices, without
    // exposing any device and without silently falling back to process-wide locks.
    command.arg("--file").arg(EMPTY.to_string()).arg("/dev/null");
    plan.grant(Grant::Write, "/dev/null");
    let mut files = vec![(kept(listener)?, LISTENER), (kept(File::open("/dev/null")?)?, EMPTY)];
    let chain = image.backing.iter().map(|file| (file.path.as_str(), file.format.as_str()));
    let all = std::iter::once((image.path.as_str(), "qcow2")).chain(chain);
    for (index, (file, format)) in all.enumerate() {
        let read_only = probe || image.read_only || index != 0;
        let fd = FIRST_FILE + index as i32;
        // A probe checks the access a run will need. Even our pinned descriptor to a clean disk
        // must be read-only. Only the VMM gets the writable delta.
        files.push((open(file, format, image.read_only || index != 0)?, fd));
        command
            .arg(if read_only { "--ro-bind-fd" } else { "--bind-fd" })
            .arg(fd.to_string())
            .arg(path(index));
        plan.grant(if read_only { Grant::Read } else { Grant::Write }, path(index));
    }
    command
        .args(["--", "/jail", "--await-storage-owner"])
        .args(plan.words())
        .args(["--no-new-unix-sockets", "--", SERVER, "--blockdev"])
        .arg(graph(image, probe).to_string())
        .arg("--nbd-server")
        .arg(format!("addr.type=fd,addr.str={LISTENER},max-connections=1"))
        .arg("--export")
        .arg(format!(
            "nbd,id=image,node-name=disk,writable={},name=",
            if probe || image.read_only { "off" } else { "on" }
        ))
        .args(["--chardev", "stdio,id=qmp,signal=off", "--monitor", "chardev=qmp,mode=control"])
        .stdin(Stdio::from(OwnedFd::from(monitor.try_clone()?)))
        .stdout(Stdio::from(OwnedFd::from(monitor)));
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk_image::backing::BackingFile;

    #[test]
    fn logout_leaves_storage_running_until_its_owner_asks_it_to_quit() {
        use rustix::process::{Pid, Signal, kill_process_group};
        use std::io::{Read, Write};
        let mut command = storage_command(Path::new("env"), Path::new("/bin/sh"), false);
        command
            .args(["-c", "printf 1; read -r request && test \"$request\" = quit"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut child = crate::daemon::detached(&mut command).spawn().unwrap();
        let mut ready = [0];
        child.stdout.take().unwrap().read_exact(&mut ready).unwrap();
        let group = Pid::from_raw(child.id() as i32).unwrap();
        kill_process_group(group, Signal::TERM).unwrap();
        kill_process_group(group, Signal::HUP).unwrap();
        child.stdin.take().unwrap().write_all(b"quit\n").unwrap();
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn an_open_failure_names_the_image_even_if_it_disappears_after_the_probe() {
        let scratch = crate::testing::Scratch::new();
        let image = scratch.write("lost.qcow2", [0; 128]);
        std::fs::remove_file(&image).unwrap();
        let why = open(image.to_str().unwrap(), "qcow2", false).unwrap_err();
        assert!(why.0.contains("lost.qcow2"), "{why}");
        assert!(why.0.contains("os error"), "{why}");
    }

    fn qcow2_header() -> [u8; 128] {
        let mut bytes = [0; 128];
        bytes[..4].copy_from_slice(&header::QCOW2_MAGIC);
        bytes[7] = 3;
        bytes
    }

    #[test]
    fn even_a_read_only_probe_refuses_an_image_that_cannot_be_used_writable() {
        let scratch = crate::testing::Scratch::new();
        for (byte, value, reason) in [(35, 1, "encrypted"), (79, 2, "marked corrupt")] {
            let mut header = qcow2_header();
            header[byte] = value;
            let file = scratch.write("boot.qcow2", header);
            let why = open(file.to_str().unwrap(), "qcow2", true).unwrap_err();
            assert!(why.0.contains("boot.qcow2") && why.0.contains(reason), "{why}");
        }
        let mut header = qcow2_header();
        header[7] = 2; // The incompatible features field does not exist in v2.
        header[79] = 2;
        let file = scratch.write("old.qcow2", header);
        open(file.to_str().unwrap(), "qcow2", true).unwrap();
    }

    #[test]
    fn a_throwaway_only_reads_both_images_and_an_ordinary_run_can_write_only_the_top() {
        let scratch = crate::testing::Scratch::new();
        let top = scratch.write("top", qcow2_header());
        let base = scratch.write("base", [0; 512]);
        let mut image = Image {
            path: top.display().to_string(),
            backing: vec![BackingFile { path: base.display().to_string(), format: "raw".into() }],
            read_only: false,
        };
        for (probe, clean) in [(false, false), (true, false), (false, true), (true, true)] {
            image.read_only = clean;
            let mut command = Command::new("bwrap");
            let listener = UnixListener::bind(scratch.path(&format!("listen-{probe}-{clean}"))).unwrap();
            let monitor = UnixStream::pair().unwrap().0;
            let daemon = if probe {
                "/nix/store/tools/bin/qemu-storage-daemon"
            } else {
                "/opt/bin/qemu-storage-daemon"
            };
            let files = prepare(
                &mut command,
                &image,
                Path::new("/jail"),
                Path::new(daemon),
                probe,
                listener,
                monitor,
            )
            .unwrap();
            let args: Vec<_> = command.get_args().map(|arg| arg.to_str().unwrap()).collect();
            assert!(args.windows(3).any(|words| words == ["--ro-bind", daemon, SERVER]));
            assert_eq!(args.windows(3).any(|words| words == ["--ro-bind", STORE, STORE]), probe);
            for flag in ["--unshare-net", "--unshare-pid", "--disable-userns", "--no-new-unix-sockets"] {
                assert!(args.contains(&flag));
            }
            assert!(!args.iter().any(|arg| matches!(*arg, "--dev" | "--dev-bind" | "--die-with-parent")));
            let mounts: Vec<_> = args
                .windows(3)
                .filter(|words| matches!(words[0], "--bind-fd" | "--ro-bind-fd"))
                .map(|words| (words[0], words[2]))
                .collect();
            let top = if probe || clean { "--ro-bind-fd" } else { "--bind-fd" };
            assert_eq!(mounts, [(top, "/image-0"), ("--ro-bind-fd", "/image-1")]);
            let (fd, _) = files.iter().find(|(_, number)| *number == FIRST_FILE).unwrap();
            assert_eq!(rustix::fs::fcntl_getfl(fd).unwrap().contains(rustix::fs::OFlags::RDWR), !clean);
            let value = |flag| args.windows(2).find(|pair| pair[0] == flag).unwrap()[1];
            let disk: Value = serde_json::from_str(value("--blockdev")).unwrap();
            assert_eq!(disk["read-only"], probe || clean);
            assert_eq!(disk["file"]["read-only"], probe || clean);
            assert_eq!(disk["backing"]["file"]["read-only"], true);
            assert_eq!(value("--export").contains("writable=off"), probe || clean);
        }
    }

    #[test]
    fn the_pinned_file_is_checked_again_for_an_external_data_file() {
        let scratch = crate::testing::Scratch::new();
        let mut header = qcow2_header();
        header[79] = 4;
        let disk = scratch.write("new.qcow2", header);
        let why = open(disk.to_str().unwrap(), "qcow2", false).unwrap_err();
        assert!(why.0.contains("data in another file"), "{why}");
    }

    #[test]
    fn only_the_image_is_writable_and_no_host_name_or_header_selects_a_driver() {
        let image = Image {
            path: "/file,name=x".into(),
            read_only: false,
            backing: vec![
                BackingFile { path: "/middle".into(), format: "qcow2".into() },
                BackingFile { path: "/base".into(), format: "raw".into() },
            ],
        };
        let node = graph(&image, false);
        assert_eq!(node["driver"], "qcow2");
        assert_eq!(node["file"]["driver"], "file");
        assert_eq!(node["file"]["filename"], "/image-0");
        assert_eq!(node["file"]["locking"], "on");
        assert_eq!(node["discard"], "unmap");
        assert_eq!(node["file"]["discard"], "unmap");
        assert_eq!(node["cache"]["no-flush"], false);
        assert_eq!(node["read-only"], false);
        assert_eq!(node["backing"]["driver"], "qcow2");
        assert_eq!(node["backing"]["file"]["read-only"], true);
        let base = &node["backing"]["backing"];
        assert_eq!(base["driver"], "raw");
        assert_eq!(base["read-only"], true);
        assert_eq!(base["file"]["filename"], "/image-2");
        assert!(base.get("backing").is_none());
        assert_eq!(graph(&image, true)["file"]["read-only"], true);
        let alone = graph(&Image { backing: vec![], ..image }, false);
        assert_eq!(alone.get("backing"), Some(&Value::Null));
    }
}
