// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Interactive & developer CLI commands for `guesthouse-vm`:
//! `pause`, `continue`, `ssh` / `shell`, `screen`, and `app`.

use crate::agent::lens;
use crate::cli::Problem;
use crate::cli::json_out::Output;
use crate::cli::xpc::AgentLink;
use crate::guest_channel::{self, ExecRequest};
use crate::network::Protocol;
use crate::store::{self, Machine};
use crate::{
    app_windows, local_dns, network, tools,
    vmm::{self, VmmControl},
};
use guesthouse_helper_mac::lens_log::{
    DEFAULT_MAX_FILE_BYTES, LensEvent, LensLog, StampedEvent, monotonic_raw_ms, now_ns,
};
use serde_json::json;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::time::{Duration, Instant};

const PAUSE_WAIT: Duration = Duration::from_secs(30);
const RUN_DIR_LOCK_WAIT: Duration = Duration::from_secs(2);
const SSH_PORT_GUEST: u16 = 22;

struct RunDirLock(std::fs::File);

impl RunDirLock {
    /// Acquires an advisory exclusive lock on `run_dir` with a bounded wait so a stalled sibling
    /// command never blocks detached CLI control indefinitely. Returns `Ok(None)` if busy past
    /// `limit`.
    fn acquire_bounded(run_dir: &Path, limit: Duration) -> io::Result<Option<Self>> {
        let dir = std::fs::File::open(run_dir)?;
        let deadline = Instant::now() + limit;
        let mut backoff = Duration::from_millis(2);
        loop {
            // SAFETY: `dir` stays open for the lifetime of `RunDirLock`.
            if unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Some(Self(dir)));
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Ok(None);
                    }
                    std::thread::sleep(backoff.min(remaining));
                    backoff = (backoff * 2).min(Duration::from_millis(25));
                }
                _ => return Err(err),
            }
        }
    }
}

impl Drop for RunDirLock {
    fn drop(&mut self) {
        // SAFETY: `self.0` stays open until dropped immediately after.
        let _ = unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn fail(msg: impl Into<String>) -> Problem {
    Problem::Failed(msg.into())
}

/// Pauses a running machine (`guesthouse-vm pause MACHINE [--json]`).
pub(super) fn pause(machines: &Path, machine: &Machine, out: &mut Output<'_>) -> Result<(), Problem> {
    let writes = lens::writes_lens_events(&store::run_folder(machines, &machine.id));
    pause_with(machines, machine, out, writes)
}

fn pause_with(
    machines: &Path,
    machine: &Machine,
    out: &mut Output<'_>,
    lens_enabled: bool,
) -> Result<(), Problem> {
    let id = &machine.id;
    let already_paused;
    if let Some(link) = AgentLink::open(machines) {
        let req = json!({ "v": 1, "id": 1, "op": "pause", "machine": id });
        link.send_request(&req, 1)?;
        link.wait_for_state(id, &["paused"], PAUSE_WAIT, out.progress())?;
        already_paused = false;
    } else {
        let run_dir = store::run_folder(machines, id);
        let Some(original_pid) = vmm::live_pid(&run_dir) else {
            return Err(fail(format!("{} is not running.", machine.name)));
        };
        if lens_enabled {
            let _dir_lock = match RunDirLock::acquire_bounded(&run_dir, RUN_DIR_LOCK_WAIT) {
                Ok(Some(lock)) => lock,
                Ok(None) => {
                    return Err(fail(format!(
                        "Timed out waiting for another control command on {}.",
                        machine.name
                    )));
                }
                Err(e) => return Err(fail(format!("Cannot lock {} run directory: {e}", machine.name))),
            };
            // Revalidate exact VMM process identity (PID + start time) after acquiring the lock so a
            // delayed command cannot control or log against a replacement VMM instance.
            if vmm::live_pid(&run_dir).as_ref() != Some(&original_pid) {
                return Err(fail(format!("{} is no longer the same running instance.", machine.name)));
            }
            let ctrl = vmm::NativeControl::new(vmm::control_socket_for_run_dir(&run_dir));
            let running_before = ctrl.is_running().ok().flatten();
            let had_stamp = lens::read_pause_stamp(&run_dir).is_some();
            let (_stop, paused_confirmed) = ctrl
                .stop_with_pause_state()
                .map_err(|e| fail(format!("Cannot pause {}: {e}", machine.name)))?;
            already_paused = !running_before.unwrap_or(true);
            // Trust the VMM's reported running state; fall back to stamp absence only when unavailable.
            if paused_confirmed && running_before.unwrap_or(!had_stamp) {
                let paused_at_ms = monotonic_raw_ms();
                let ts_ns = now_ns();
                record_detached_pause(&run_dir, id, paused_at_ms, ts_ns);
            }
        } else {
            let ctrl = vmm::NativeControl::new(vmm::control_socket_for_run_dir(&run_dir));
            let running_before = ctrl.is_running().ok().flatten();
            already_paused = running_before == Some(false);
            if !already_paused {
                ctrl.stop_with_pause_state()
                    .map_err(|e| fail(format!("Cannot pause {}: {e}", machine.name)))?;
            }
        }
    }
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "state": "paused",
            "already_paused": already_paused,
            "note": serde_json::Value::Null,
        }));
    }
    writeln!(out.stdout(), "Paused {}.", machine.name)?;
    Ok(())
}

/// Resumes a paused machine (`guesthouse-vm continue MACHINE [--json]`).
pub(super) fn cont(machines: &Path, machine: &Machine, out: &mut Output<'_>) -> Result<(), Problem> {
    let writes = lens::writes_lens_events(&store::run_folder(machines, &machine.id));
    cont_with(machines, machine, out, writes)
}

fn cont_with(
    machines: &Path,
    machine: &Machine,
    out: &mut Output<'_>,
    lens_enabled: bool,
) -> Result<(), Problem> {
    let id = &machine.id;
    let already_running;
    if let Some(link) = AgentLink::open(machines) {
        let req = json!({ "v": 1, "id": 1, "op": "continue", "machine": id });
        link.send_request(&req, 1)?;
        link.wait_for_state(id, &["running"], PAUSE_WAIT, out.progress())?;
        already_running = false;
    } else {
        let run_dir = store::run_folder(machines, id);
        let Some(original_pid) = vmm::live_pid(&run_dir) else {
            return Err(fail(format!("{} is not running.", machine.name)));
        };
        if lens_enabled {
            let _dir_lock = match RunDirLock::acquire_bounded(&run_dir, RUN_DIR_LOCK_WAIT) {
                Ok(Some(lock)) => lock,
                Ok(None) => {
                    return Err(fail(format!(
                        "Timed out waiting for another control command on {}.",
                        machine.name
                    )));
                }
                Err(e) => return Err(fail(format!("Cannot lock {} run directory: {e}", machine.name))),
            };
            if vmm::live_pid(&run_dir).as_ref() != Some(&original_pid) {
                return Err(fail(format!("{} is no longer the same running instance.", machine.name)));
            }
            let ctrl = vmm::NativeControl::new(vmm::control_socket_for_run_dir(&run_dir));
            let stamp = lens::read_pause_stamp(&run_dir);
            let running_before = ctrl.is_running().ok().flatten();
            already_running = running_before == Some(true);
            if !already_running {
                ctrl.cont().map_err(|e| fail(format!("Cannot continue {}: {e}", machine.name)))?;
            }
            let resumed_at_ms = monotonic_raw_ms();
            let ts_ns = now_ns();
            lens::remove_pause_stamp(&run_dir);
            let was_paused = match running_before {
                Some(false) => true,
                Some(true) => false,
                None => stamp.is_some(),
            };
            if was_paused {
                let paused_ms = stamp.map(|s| resumed_at_ms.saturating_sub(s));
                record_detached_event(
                    &run_dir,
                    id,
                    StampedEvent { ts_ns, event: LensEvent::VmResumed { paused_ms } },
                );
            }
        } else {
            let ctrl = vmm::NativeControl::new(vmm::control_socket_for_run_dir(&run_dir));
            let running_before = ctrl.is_running().ok().flatten();
            already_running = running_before == Some(true);
            if !already_running {
                ctrl.cont().map_err(|e| fail(format!("Cannot continue {}: {e}", machine.name)))?;
            }
            lens::remove_pause_stamp(&run_dir);
        }
    }
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "state": "running",
            "already_running": already_running,
            "note": serde_json::Value::Null,
        }));
    }
    writeln!(out.stdout(), "Continued {}.", machine.name)?;
    Ok(())
}

fn record_detached_pause(run_dir: &Path, id: &str, paused_at_ms: u64, ts_ns: u64) {
    // Write the stamp first so a failure between the two steps cannot leave an unstamped pause
    // that a subsequent pause would duplicate.
    if let Err(error) = lens::write_pause_stamp(run_dir, paused_at_ms) {
        eprintln!("guesthouse-vm: {id}: lens pause stamp {}: {error}", run_dir.display());
    }
    record_detached_event(run_dir, id, StampedEvent { ts_ns, event: LensEvent::VmPaused });
}

fn record_detached_event(run_dir: &Path, id: &str, item: StampedEvent) {
    match LensLog::open(run_dir, id, DEFAULT_MAX_FILE_BYTES) {
        Ok(mut log) => {
            let _ = log.write_event(item);
        }
        Err(error) => {
            eprintln!("guesthouse-vm: {id}: lens event log {}: {error}", run_dir.display());
        }
    }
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

pub fn screen_cmd(machines: &Path, machine: &Machine, out: &mut dyn Write) -> Result<(), Problem> {
    let run_dir = store::run_folder(machines, &machine.id);
    if vmm::live_pid(&run_dir).is_none() {
        return Err(fail(format!("{} is not running.", machine.name)));
    }
    spawn_viewer(machines, machine, None)?;
    writeln!(out, "Opened screen for {}.", machine.name)?;
    Ok(())
}

pub(super) fn app_cmd(
    machines: &Path,
    machine: &Machine,
    program: &str,
    start_menu: bool,
    out: &mut Output<'_>,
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
        if out.is_json() {
            return out.write_json(&json!({
                "id": machine.id,
                "name": machine.name,
                "program": program,
                "start_menu": start_menu,
                "started": true,
            }));
        }
        writeln!(out.stdout(), "Opening `{key}` in {}.", machine.name)?;
        return Ok(());
    }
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
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "program": program,
            "start_menu": start_menu,
            "started": true,
        }));
    }
    writeln!(
        out.stdout(),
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
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Instant;

    const TEST_WAIT: Duration = Duration::from_secs(5);

    fn serve_with_deadline(
        listener: UnixListener,
        done: Arc<AtomicBool>,
        mut handle: impl FnMut(UnixStream) + Send + 'static,
    ) -> thread::JoinHandle<()> {
        listener.set_nonblocking(true).unwrap();
        thread::spawn(move || {
            let deadline = Instant::now() + TEST_WAIT;
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(TEST_WAIT));
                        handle(stream);
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        if done.load(Ordering::Acquire) {
                            return;
                        }
                        assert!(Instant::now() < deadline, "test server timed out waiting for client");
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) => panic!("test server accept failed: {err}"),
                }
            }
        })
    }

    fn setup_dev_vm() -> (tempfile::TempDir, PathBuf, PathBuf, Machine, UnixListener) {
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
        let listener = UnixListener::bind(run.join(vmm::NATIVE_CONTROL_SOCKET)).unwrap();
        let machine = store::find(&machines, "dev").unwrap();
        (dir, machines, run, machine, listener)
    }

    fn pause_plain(
        machines: &Path,
        machine: &Machine,
        out: &mut Vec<u8>,
        lens_enabled: bool,
    ) -> Result<(), Problem> {
        let mut err = Vec::new();
        let mut sink = Output::new(false, out, &mut err);
        pause_with(machines, machine, &mut sink, lens_enabled)
    }

    fn cont_plain(
        machines: &Path,
        machine: &Machine,
        out: &mut Vec<u8>,
        lens_enabled: bool,
    ) -> Result<(), Problem> {
        let mut err = Vec::new();
        let mut sink = Output::new(false, out, &mut err);
        cont_with(machines, machine, &mut sink, lens_enabled)
    }

    fn spawn_stateful_vmm(
        listener: UnixListener,
        initial_running: bool,
        done: Arc<AtomicBool>,
    ) -> (Arc<std::sync::Mutex<Vec<String>>>, thread::JoinHandle<()>) {
        let ops = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&ops);
        let mut running = initial_running;
        let handle = serve_with_deadline(listener, done, move |mut s| {
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            let op = v["op"].as_str().unwrap().to_owned();
            let reply = match op.as_str() {
                "stop" => {
                    running = false;
                    json!({"ok": true})
                }
                "cont" => {
                    running = true;
                    json!({"ok": true})
                }
                "status" => json!({"ok": true, "running": running}),
                _ => json!({"ok": false}),
            };
            recorded.lock().unwrap().push(op);
            writeln!(s, "{reply}").unwrap();
        });
        (ops, handle)
    }

    #[test]
    fn pause_and_continue_talk_to_native_vmm_sock() {
        let (_dir, machines, _run, machine, listener) = setup_dev_vm();
        let done = Arc::new(AtomicBool::new(false));
        let (ops, srv) = spawn_stateful_vmm(listener, true, Arc::clone(&done));

        let mut out = Vec::new();
        pause_plain(&machines, &machine, &mut out, false).unwrap();
        cont_plain(&machines, &machine, &mut out, false).unwrap();
        done.store(true, Ordering::Release);
        srv.join().unwrap();

        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Paused Dev."));
        assert!(text.contains("Continued Dev."));
        assert_eq!(*ops.lock().unwrap(), vec!["status", "stop", "status", "cont"]);
    }

    #[test]
    fn detached_pause_and_continue_record_lens_events_and_clean_stamp() {
        let (_dir, machines, run, machine, listener) = setup_dev_vm();
        let done = Arc::new(AtomicBool::new(false));
        let (ops, srv) = spawn_stateful_vmm(listener, true, Arc::clone(&done));

        let mut out = Vec::new();
        pause_plain(&machines, &machine, &mut out, true).unwrap();
        assert!(run.join(lens::LENS_PAUSE_STAMP_FILE).is_file());
        thread::sleep(Duration::from_millis(10));
        cont_plain(&machines, &machine, &mut out, true).unwrap();
        assert!(!run.join(lens::LENS_PAUSE_STAMP_FILE).exists());

        // `cont` while already running (and with no stamp) emits no orphan resume.
        cont_plain(&machines, &machine, &mut out, true).unwrap();

        // Pause without stamp, then `cont`: emits `paused_ms: null`.
        let mut out2 = Vec::new();
        pause_plain(&machines, &machine, &mut out2, false).unwrap();
        cont_plain(&machines, &machine, &mut out2, true).unwrap();
        done.store(true, Ordering::Release);
        srv.join().unwrap();

        assert_eq!(
            *ops.lock().unwrap(),
            vec!["status", "stop", "status", "cont", "status", "status", "stop", "status", "cont"]
        );

        let text =
            std::fs::read_to_string(run.join(guesthouse_helper_mac::lens_log::LENS_EVENTS_FILE)).unwrap();
        let rows: Vec<serde_json::Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(rows.len(), 3, "{text}");
        let pid = std::process::id();
        assert_eq!(rows[0]["id"], format!("h{pid}-1"));
        assert_eq!(rows[1]["id"], format!("h{pid}-2"));
        assert_eq!(rows[2]["id"], format!("h{pid}-3"));
        assert_eq!(rows[0]["vm"], "dev");
        assert_eq!(rows[0]["data"], json!({"state": "paused"}));
        assert_eq!(rows[1]["data"]["state"], "resumed");
        assert!(rows[1]["data"]["paused_ms"].as_u64().is_some_and(|ms| ms >= 5), "{rows:?}");
        assert_eq!(rows[2]["data"], json!({"state": "resumed", "paused_ms": null}));
    }

    #[test]
    fn cont_with_lens_off_clears_stamp_so_next_pause_resume_excludes_running_gap() {
        let (_dir, machines, run, machine, listener) = setup_dev_vm();
        let done = Arc::new(AtomicBool::new(false));
        let (_ops, srv) = spawn_stateful_vmm(listener, true, Arc::clone(&done));

        let mut out = Vec::new();
        let before_first_pause = monotonic_raw_ms();
        pause_plain(&machines, &machine, &mut out, true).unwrap();
        assert!(run.join(lens::LENS_PAUSE_STAMP_FILE).is_file());
        cont_plain(&machines, &machine, &mut out, false).unwrap();
        assert!(!run.join(lens::LENS_PAUSE_STAMP_FILE).exists());

        thread::sleep(Duration::from_millis(30));

        let before_second_pause = monotonic_raw_ms();
        pause_plain(&machines, &machine, &mut out, true).unwrap();
        cont_plain(&machines, &machine, &mut out, true).unwrap();
        let after_second_cont = monotonic_raw_ms();
        done.store(true, Ordering::Release);
        srv.join().unwrap();

        assert!(!run.join(lens::LENS_PAUSE_STAMP_FILE).exists());
        let text =
            std::fs::read_to_string(run.join(guesthouse_helper_mac::lens_log::LENS_EVENTS_FILE)).unwrap();
        let rows: Vec<serde_json::Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(rows.len(), 3, "{text}");
        assert_eq!(rows[0]["data"], json!({"state": "paused"}));
        assert_eq!(rows[1]["data"], json!({"state": "paused"}));
        assert_eq!(rows[2]["data"]["state"], "resumed");
        let paused_ms = rows[2]["data"]["paused_ms"].as_u64().unwrap();
        let second_window = after_second_cont.saturating_sub(before_second_pause);
        let full_window = after_second_cont.saturating_sub(before_first_pause);
        assert!(
            paused_ms <= second_window + 5 && paused_ms < full_window.saturating_sub(20),
            "paused_ms={paused_ms}, second_window={second_window}, full_window={full_window}"
        );
    }

    #[test]
    fn pausing_already_paused_vm_emits_no_duplicate_and_preserves_existing_stamp() {
        let (_dir, machines, run, machine, listener) = setup_dev_vm();
        let done = Arc::new(AtomicBool::new(false));
        let (_ops, srv) = spawn_stateful_vmm(listener, false, Arc::clone(&done));

        let mut out = Vec::new();
        // Already paused without stamp: no event and no stamp created.
        pause_plain(&machines, &machine, &mut out, true).unwrap();
        assert!(!run.join(lens::LENS_PAUSE_STAMP_FILE).exists());
        assert!(!run.join(guesthouse_helper_mac::lens_log::LENS_EVENTS_FILE).exists());

        // Already paused with existing stamp: stamp is not overwritten and no event is emitted.
        lens::write_pause_stamp(&run, 1_234).unwrap();
        pause_plain(&machines, &machine, &mut out, true).unwrap();
        done.store(true, Ordering::Release);
        srv.join().unwrap();

        assert_eq!(lens::read_pause_stamp(&run), Some(1_234));
        assert!(!run.join(guesthouse_helper_mac::lens_log::LENS_EVENTS_FILE).exists());
    }

    #[test]
    fn redundant_cont_on_running_vm_removes_stale_stamp_and_emits_nothing() {
        let (_dir, machines, run, machine, listener) = setup_dev_vm();
        let done = Arc::new(AtomicBool::new(false));
        let (_ops, srv) = spawn_stateful_vmm(listener, true, Arc::clone(&done));

        lens::write_pause_stamp(&run, 1_000).unwrap();
        let mut out = Vec::new();
        cont_plain(&machines, &machine, &mut out, true).unwrap();
        done.store(true, Ordering::Release);
        srv.join().unwrap();

        assert!(!run.join(lens::LENS_PAUSE_STAMP_FILE).exists());
        assert!(!run.join(guesthouse_helper_mac::lens_log::LENS_EVENTS_FILE).exists());
    }

    #[test]
    fn stale_stamp_after_lost_cont_reply_does_not_suppress_pause_or_inflate_duration() {
        let (_dir, machines, run, machine, listener) = setup_dev_vm();
        let done = Arc::new(AtomicBool::new(false));
        let mut running = true;
        let mut dropped_first_cont = false;
        let srv = serve_with_deadline(listener, Arc::clone(&done), move |mut s| {
            let mut line = String::new();
            if BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap() == 0 {
                return;
            }
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            match v["op"].as_str().unwrap() {
                "status" => writeln!(s, r#"{{"ok":true,"running":{running}}}"#).unwrap(),
                "stop" => {
                    running = false;
                    writeln!(s, r#"{{"ok":true}}"#).unwrap();
                }
                "cont" => {
                    running = true;
                    if !dropped_first_cont {
                        // Simulate a VMM resume whose reply was lost before reaching the CLI.
                        dropped_first_cont = true;
                        return;
                    }
                    writeln!(s, r#"{{"ok":true}}"#).unwrap();
                }
                other => panic!("unexpected op: {other}"),
            }
        });

        let mut out = Vec::new();
        let before_first_pause = monotonic_raw_ms();
        pause_plain(&machines, &machine, &mut out, true).unwrap();
        assert!(run.join(lens::LENS_PAUSE_STAMP_FILE).is_file());
        // First continue resumes the VMM, then loses its reply, leaving the old stamp behind.
        assert!(cont_plain(&machines, &machine, &mut out, true).is_err());
        assert!(run.join(lens::LENS_PAUSE_STAMP_FILE).is_file());

        thread::sleep(Duration::from_millis(30));

        // Second pause sees VMM `running: true` despite the stale stamp, logs `paused`, replaces
        // the stamp, and the following resume measures only the second pause interval.
        let before_second_pause = monotonic_raw_ms();
        pause_plain(&machines, &machine, &mut out, true).unwrap();
        cont_plain(&machines, &machine, &mut out, true).unwrap();
        let after_second_cont = monotonic_raw_ms();
        done.store(true, Ordering::Release);
        srv.join().unwrap();

        assert!(!run.join(lens::LENS_PAUSE_STAMP_FILE).exists());
        let text =
            std::fs::read_to_string(run.join(guesthouse_helper_mac::lens_log::LENS_EVENTS_FILE)).unwrap();
        let rows: Vec<serde_json::Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(rows.len(), 3, "{text}");
        assert_eq!(rows[0]["data"], json!({"state": "paused"}));
        assert_eq!(rows[1]["data"], json!({"state": "paused"}));
        assert_eq!(rows[2]["data"]["state"], "resumed");
        let paused_ms = rows[2]["data"]["paused_ms"].as_u64().unwrap();
        let second_window = after_second_cont.saturating_sub(before_second_pause);
        let full_window = after_second_cont.saturating_sub(before_first_pause);
        assert!(
            paused_ms <= second_window + 5 && paused_ms < full_window.saturating_sub(20),
            "paused_ms={paused_ms}, second_window={second_window}, full_window={full_window}"
        );
    }

    #[test]
    fn detached_pause_refuses_replacement_vmm_identity_and_lock_contention() {
        let (_dir, machines, run, machine, listener) = setup_dev_vm();
        let done = Arc::new(AtomicBool::new(false));
        let (ops, srv) = spawn_stateful_vmm(listener, true, Arc::clone(&done));

        // 1. Holding `run_dir` lock causes a bounded lock-timeout error with zero VMM RPCs/rows.
        let held = RunDirLock::acquire_bounded(&run, Duration::from_secs(1)).unwrap().unwrap();
        let mut out = Vec::new();
        let err = pause_plain(&machines, &machine, &mut out, true).unwrap_err();
        assert!(matches!(err, Problem::Failed(ref msg) if msg.contains("Timed out")), "{err:?}");
        assert!(ops.lock().unwrap().is_empty());
        assert!(!run.join(guesthouse_helper_mac::lens_log::LENS_EVENTS_FILE).exists());

        // 2. While a command waits for the lock, replacing the VMM PID causes identity check to fail.
        let machines_bg = machines.clone();
        let handle = thread::spawn(move || {
            let machine_bg = store::find(&machines_bg, "dev").unwrap();
            let mut buf = Vec::new();
            pause_plain(&machines_bg, &machine_bg, &mut buf, true)
        });
        thread::sleep(Duration::from_millis(25));
        let mut sleeper = ProcessCommand::new("/bin/sleep").arg("10").spawn().unwrap();
        let replacement = crate::process::identify(sleeper.id() as i32).unwrap();
        crate::process::write_file(&run.join(crate::agent::PID_FILE), &replacement).unwrap();
        drop(held);

        let err2 = handle.join().unwrap().unwrap_err();
        let _ = sleeper.kill();
        let _ = sleeper.wait();
        done.store(true, Ordering::Release);
        srv.join().unwrap();

        assert!(matches!(err2, Problem::Failed(ref msg) if msg.contains("no longer the same")), "{err2:?}");
        assert!(ops.lock().unwrap().is_empty());
        assert!(!run.join(guesthouse_helper_mac::lens_log::LENS_EVENTS_FILE).exists());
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
