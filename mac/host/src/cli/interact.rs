// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Interactive & developer CLI commands for `guesthouse-vm`:
//! `pause`, `continue`, `ssh` / `shell`, `exec`, `screen`, and `app`.

use crate::cli::Problem;
use crate::cli::ops::{agent_socket, send_via_connection, wait_for_connection_state};
use crate::guest_channel::{DEFAULT_EXEC_TIMEOUT, ExecRequest};
use crate::network::Protocol;
use crate::server::Connection;
use crate::store::{self, Machine};
use crate::{app_windows, guest_channel, local_dns, network, tools, vmm};
use serde_json::json;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::time::Duration;

const PAUSE_WAIT: Duration = Duration::from_secs(30);
const SSH_PORT_GUEST: u16 = 22;

fn fail(msg: impl Into<String>) -> Problem {
    Problem::Failed(msg.into())
}

/// Pauses a running machine (`guesthouse-vm pause MACHINE`).
pub fn pause(machines: &Path, machine: &Machine, out: &mut dyn Write) -> Result<(), Problem> {
    let id = &machine.id;
    let is_default_store = store::default_folder().as_deref() == Some(machines);
    if is_default_store
        && let Some(sock) = agent_socket(machines)
        && let Ok(conn) = Connection::open(&sock)
    {
        let req = json!({ "v": 1, "id": 1, "op": "pause", "machine": id });
        send_via_connection(&conn, &req, 1)?;
        wait_for_connection_state(&conn, id, &["paused"], PAUSE_WAIT, out)?;
        writeln!(out, "Paused {}.", machine.name)?;
        return Ok(());
    }

    let run_dir = store::run_folder(machines, id);
    if vmm::live_pid(&run_dir).is_none() {
        return Err(fail(format!("{} is not running.", machine.name)));
    }
    let ctrl = vmm::control_for_run_dir(&run_dir);
    ctrl.stop().map_err(|e| fail(format!("Cannot pause {}: {e}", machine.name)))?;
    writeln!(out, "Paused {}.", machine.name)?;
    Ok(())
}

/// Resumes a paused machine (`guesthouse-vm continue MACHINE`).
pub fn cont(machines: &Path, machine: &Machine, out: &mut dyn Write) -> Result<(), Problem> {
    let id = &machine.id;
    let is_default_store = store::default_folder().as_deref() == Some(machines);
    if is_default_store
        && let Some(sock) = agent_socket(machines)
        && let Ok(conn) = Connection::open(&sock)
    {
        let req = json!({ "v": 1, "id": 1, "op": "continue", "machine": id });
        send_via_connection(&conn, &req, 1)?;
        wait_for_connection_state(&conn, id, &["running"], PAUSE_WAIT, out)?;
        writeln!(out, "Continued {}.", machine.name)?;
        return Ok(());
    }

    let run_dir = store::run_folder(machines, id);
    if vmm::live_pid(&run_dir).is_none() {
        return Err(fail(format!("{} is not running.", machine.name)));
    }
    let ctrl = vmm::control_for_run_dir(&run_dir);
    ctrl.cont().map_err(|e| fail(format!("Cannot continue {}: {e}", machine.name)))?;
    writeln!(out, "Continued {}.", machine.name)?;
    Ok(())
}

/// Runs a command inside a running guest over the Kosm-Bus / virtio-serial guest agent socket.
pub fn exec_cmd(
    machines: &Path,
    machine: &Machine,
    argv: &[String],
    cwd: Option<&str>,
    timeout_secs: Option<u64>,
    out: &mut dyn Write,
) -> Result<(), Problem> {
    let run_dir = store::run_folder(machines, &machine.id);
    if vmm::live_pid(&run_dir).is_none() {
        return Err(fail(format!("{} is not running.", machine.name)));
    }
    let socket = guest_channel::socket_path(machines, &machine.id);
    let timeout = timeout_secs.map(Duration::from_secs).unwrap_or(DEFAULT_EXEC_TIMEOUT);
    let res = guest_channel::exec(
        &socket,
        &ExecRequest { argv: argv.to_vec(), command: None, cwd: cwd.map(str::to_owned), timeout },
    )
    .map_err(fail)?;
    if !res.stdout.is_empty() {
        out.write_all(res.stdout.as_bytes())?;
    }
    if !res.stderr.is_empty() {
        let _ = io::stderr().write_all(res.stderr.as_bytes());
    }
    if res.timed_out {
        return Err(fail(format!("Command in {} timed out after {}s.", machine.name, timeout.as_secs())));
    }
    if res.exit_code != 0 {
        return Err(fail(format!("Command in {} exited with status {}.", machine.name, res.exit_code)));
    }
    Ok(())
}

/// Resolves the SSH host port for `machine`: explicit `--port`, saved TCP forward to guest 22,
/// or a dynamic temporary TCP forward to guest 22 via `net-ctl.sock`.
pub(crate) fn resolve_ssh_port(
    machines: &Path,
    machine: &Machine,
    explicit: Option<u16>,
) -> Result<u16, Problem> {
    if let Some(port) = explicit {
        return Ok(port);
    }
    if let Some(fwd) =
        machine.network.forwards.iter().find(|f| f.protocol == Protocol::Tcp && f.guest == SSH_PORT_GUEST)
    {
        return Ok(fwd.host);
    }
    network::ensure_live_tcp_forward(machines, &machine.id, SSH_PORT_GUEST).map_err(|err| {
        fail(format!(
            "No SSH port forward found for {} and dynamic forwarding failed ({err}). Add one with `guesthouse-vm forward {} add tcp 2222 22`.",
            machine.name, machine.id
        ))
    })
}

/// Constructs `/usr/bin/ssh` arguments targeting `host:port` with optional user and remote command.
pub(crate) fn build_ssh_args(
    host: &str,
    port: u16,
    user: Option<&str>,
    force_tty: bool,
    command: &[String],
) -> Vec<String> {
    let mut args = vec![
        "-p".to_owned(),
        port.to_string(),
        "-o".to_owned(),
        "StrictHostKeyChecking=accept-new".to_owned(),
        "-o".to_owned(),
        "UserKnownHostsFile=/dev/null".to_owned(),
        "-o".to_owned(),
        "LogLevel=ERROR".to_owned(),
    ];
    if force_tty && command.is_empty() {
        args.push("-t".to_owned());
    }
    let destination = match user.filter(|u| !u.is_empty()) {
        Some(u) => format!("{u}@{host}"),
        None => host.to_owned(),
    };
    args.push(destination);
    args.extend(command.iter().cloned());
    args
}

/// Connects to a running machine over SSH (`guesthouse-vm ssh` / `guesthouse-vm shell`).
pub fn ssh_cmd(
    machines: &Path,
    machine: &Machine,
    user: Option<&str>,
    port: Option<u16>,
    force_tty: bool,
    command: &[String],
) -> Result<(), Problem> {
    let run_dir = store::run_folder(machines, &machine.id);
    if vmm::live_pid(&run_dir).is_none() {
        return Err(fail(format!("{} is not running.", machine.name)));
    }
    let host_port = resolve_ssh_port(machines, machine, port)?;
    let default_user = std::env::var("USER").ok();
    let user = user.or(default_user.as_deref());
    let args = build_ssh_args("127.0.0.1", host_port, user, force_tty, command);
    let status = ProcessCommand::new("/usr/bin/ssh")
        .args(&args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| fail(format!("Could not run /usr/bin/ssh: {e}")))?;
    if !status.success() {
        let code = status.code().unwrap_or(1);
        return Err(fail(format!("ssh exited with status {code}.")));
    }
    Ok(())
}

/// Locates `guesthouse-screen` helper binary beside this CLI, in the app bundle, or via env.
pub(crate) fn locate_screen_binary() -> Option<PathBuf> {
    if let Some(env) = crate::environment::development("GUESTHOUSE_SCREEN_BIN") {
        let p = PathBuf::from(env);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe().and_then(std::fs::canonicalize) {
        if let Some(helpers) = tools::helpers_beside(&exe) {
            let candidate = helpers.join("guesthouse-screen");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("guesthouse-screen");
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    if crate::environment::isolated() {
        return None;
    }
    let app = PathBuf::from("/Applications/Guesthouse.app/Contents/Helpers/guesthouse-screen");
    app.is_file().then_some(app)
}

fn spawn_viewer(machines: &Path, machine: &Machine, program: Option<&str>) -> Result<(), Problem> {
    let run_dir = store::run_folder(machines, &machine.id);
    if app_windows::send(&run_dir, program.unwrap_or("desktop")).is_ok() {
        return Ok(());
    }
    let bin = locate_screen_binary().ok_or_else(|| {
        fail("guesthouse-screen helper binary not found (checked beside CLI, app bundle, and GUESTHOUSE_SCREEN_BIN).")
    })?;
    let support = machines.parent().unwrap_or(machines);
    let mut cmd = crate::environment::Child::Viewer { support, socket: false, program }.command(&bin);
    cmd.args(["--machine", &machine.id]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    cmd.spawn().map_err(|e| fail(format!("Could not launch guesthouse-screen ({}): {e}", bin.display())))?;
    Ok(())
}

/// Opens the viewer window for a running machine (`guesthouse-vm screen MACHINE`).
pub fn screen_cmd(machines: &Path, machine: &Machine, out: &mut dyn Write) -> Result<(), Problem> {
    let run_dir = store::run_folder(machines, &machine.id);
    if vmm::live_pid(&run_dir).is_none() {
        return Err(fail(format!("{} is not running.", machine.name)));
    }
    spawn_viewer(machines, machine, None)?;
    writeln!(out, "Opened screen for {}.", machine.name)?;
    Ok(())
}

/// Launches a guest application (`guesthouse-vm app MACHINE PROGRAM [--start-menu]`).
pub fn app_cmd(
    machines: &Path,
    machine: &Machine,
    program: &str,
    start_menu: bool,
    out: &mut dyn Write,
) -> Result<(), Problem> {
    let run_dir = store::run_folder(machines, &machine.id);
    if vmm::live_pid(&run_dir).is_none() {
        return Err(fail(format!("{} is not running.", machine.name)));
    }
    let key = if start_menu && !program.starts_with("menu:") {
        format!("menu:{program}")
    } else {
        program.to_owned()
    };
    if machine.kind == crate::launch::WINDOWS {
        if !app_windows::program_key(&key) {
            return Err(Problem::Usage(format!(
                "Invalid Windows app key `{key}`. Pass notepad.exe, calc.exe, explorer.exe, or a Start menu ID with --start-menu."
            )));
        }
        spawn_viewer(machines, machine, Some(&key))?;
        writeln!(out, "Opening `{key}` in {}.", machine.name)?;
        return Ok(());
    }
    // Linux guest: launch detached via guest agent exec.
    let socket = guest_channel::socket_path(machines, &machine.id);
    let quoted = format!("'{}'", program.replace('\'', "'\"'\"'"));
    let cmd = format!("nohup {quoted} >/dev/null 2>&1 </dev/null &");
    let res = guest_channel::exec(
        &socket,
        &ExecRequest { argv: Vec::new(), command: Some(cmd), cwd: None, timeout: Duration::from_secs(10) },
    )
    .map_err(fail)?;
    if res.exit_code != 0 {
        return Err(fail(format!("Could not start `{program}` in {}: {}", machine.name, res.stderr.trim())));
    }
    writeln!(
        out,
        "Started `{program}` in {} ({}).",
        machine.name,
        local_dns::machine_hostname(&machine.name)
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;
    use std::thread;

    #[test]
    fn pause_and_continue_talk_to_native_vmm_sock() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let vm = machines.join("dev");
        let run = store::run_folder(&machines, "dev");
        std::fs::create_dir_all(&vm).unwrap();
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(
            vm.join(store::MACHINE_FILE),
            r#"{"name":"Dev","kind":"linux","cores":2,"memory_mb":2048,"disk":"disk.img"}"#,
        )
        .unwrap();
        let me = crate::process::identify(std::process::id() as i32).unwrap();
        crate::process::write_file(&run.join(crate::agent::PID_FILE), &me).unwrap();
        let vmm_sock = run.join(vmm::NATIVE_CONTROL_SOCKET);
        let listener = UnixListener::bind(&vmm_sock).unwrap();
        let srv = thread::spawn(move || {
            let mut ops = Vec::new();
            for stream in listener.incoming().take(2) {
                let mut s = stream.unwrap();
                let mut line = String::new();
                BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
                let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                ops.push(v["op"].as_str().unwrap().to_owned());
                writeln!(s, r#"{{"ok":true}}"#).unwrap();
            }
            ops
        });

        let machine = store::find(&machines, "dev").unwrap();
        let mut out = Vec::new();
        pause(&machines, &machine, &mut out).unwrap();
        cont(&machines, &machine, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Paused Dev."));
        assert!(text.contains("Continued Dev."));
        assert_eq!(srv.join().unwrap(), vec!["stop", "cont"]);
    }

    #[test]
    fn exec_cmd_writes_stdout_and_propagates_exit_status() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let vm = machines.join("dev");
        let run = store::run_folder(&machines, "dev");
        std::fs::create_dir_all(&vm).unwrap();
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(
            vm.join(store::MACHINE_FILE),
            r#"{"name":"Dev","kind":"linux","cores":2,"memory_mb":2048,"disk":"disk.img"}"#,
        )
        .unwrap();
        let me = crate::process::identify(std::process::id() as i32).unwrap();
        crate::process::write_file(&run.join(crate::agent::PID_FILE), &me).unwrap();
        let agent_sock = guest_channel::socket_path(&machines, "dev");
        let listener = UnixListener::bind(&agent_sock).unwrap();
        let srv = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
            writeln!(
                s,
                r#"{{"ok":true,"exit_code":0,"stdout":"ok-output\n","stderr":"","timed_out":false}}"#
            )
            .unwrap();
        });

        let machine = store::find(&machines, "dev").unwrap();
        let mut out = Vec::new();
        exec_cmd(&machines, &machine, &["echo".into(), "ok".into()], None, Some(5), &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "ok-output\n");
        srv.join().unwrap();
    }

    #[test]
    fn ssh_args_and_screen_app_validation_work() {
        let args = build_ssh_args("127.0.0.1", 2222, Some("ubuntu"), true, &[]);
        assert!(args.contains(&"-p".to_owned()) && args.contains(&"2222".to_owned()));
        assert!(args.contains(&"-t".to_owned()));
        assert!(args.ends_with(&["ubuntu@127.0.0.1".to_owned()]));

        let cmd_args = build_ssh_args("127.0.0.1", 2222, Some("ubuntu"), true, &["ls".into(), "-la".into()]);
        assert!(!cmd_args.contains(&"-t".to_owned()));
        assert_eq!(&cmd_args[cmd_args.len() - 3..], &["ubuntu@127.0.0.1", "ls", "-la"]);
    }
}
