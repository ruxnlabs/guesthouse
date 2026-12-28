// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Lifecycle, snapshot, cloning, guest-channel, and USB operations for `guesthouse-vm`.

use crate::agent::{Agent, Config, InstallConfig, LOOK_AFTER, SECOND_PRESS_AFTER, ending::Found};
use crate::cli::Problem;
use crate::cli::args::UsbAction;
use crate::cli::json_out::Output;
use crate::cli::xpc::AgentLink;
use crate::protocol::{MachineState, Response};
use crate::snapshots::refuse_unless_stopped;
use crate::store::{self, Machine};
use crate::{
    auto_snapshot, carry, duplicate, guest_channel, idle, lean, process, scan_exclusions, snapshots,
    throwaway, usb, vmm,
};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const WAIT_POLL: Duration = Duration::from_millis(200);
const START_WAIT: Duration = Duration::from_secs(40);
const STOP_WAIT: Duration = Duration::from_secs(60);
const AGENT_STOP_WAIT: Duration = Duration::from_secs(75);
const RUNS_ON: &str = "The machine still runs.";
const GOING_WAIT: Duration = Duration::from_secs(3);
const CLEAR_UP_WAIT: Duration = Duration::from_secs(10);
const EARLY_END: Duration = Duration::from_millis(500);
const START_AGAIN_WAIT: Duration = Duration::from_secs(20);

fn fail(msg: impl Into<String>) -> Problem {
    Problem::Failed(msg.into())
}

pub(super) fn agent_socket(machines: &Path) -> Option<PathBuf> {
    store::support_folder().map(|s| s.join("agent.sock")).filter(|p| {
        let _ = machines;
        p.exists()
    })
}

fn sibling_tool(name: &str) -> Option<PathBuf> {
    let exe = std::env::current_exe().and_then(fs::canonicalize).ok()?;
    let sibling = exe.parent()?.join(name);
    sibling.is_file().then_some(sibling)
}

fn cli_agent_config(machines: &Path) -> Config {
    if let Some(mut cfg) = Config::from_env(false) {
        cfg.machines = machines.to_path_buf();
        if cfg.native_vmm.is_none() {
            cfg.native_vmm = sibling_tool(crate::vmm::NATIVE_VMM_BINARY);
        }
        if cfg.pvg_host.is_none() {
            cfg.pvg_host = sibling_tool("guesthouse-pvg-host");
        }
        if cfg.share.is_none() {
            cfg.share = sibling_tool(guesthouse_share_core::SHARE_PROGRAM);
        }
        if cfg.vdec.is_none() {
            cfg.vdec = sibling_tool(crate::tools::Tool::Vdec.file_name());
        }
        if cfg.rmhost.is_none() {
            cfg.rmhost = sibling_tool("rmhost");
        }
        return cfg;
    }
    Config {
        machines: machines.to_path_buf(),
        qemu: None,
        native_vmm: sibling_tool(crate::vmm::NATIVE_VMM_BINARY),
        rmhost: sibling_tool("rmhost"),
        pvg_host: sibling_tool("guesthouse-pvg-host"),
        share: sibling_tool(guesthouse_share_core::SHARE_PROGRAM),
        vdec: sibling_tool(crate::tools::Tool::Vdec.file_name()),
        install: InstallConfig::default(),
        signed: false,
        shutdown_timeout: Duration::from_secs(60),
        second_press_after: SECOND_PRESS_AFTER,
        start_timeout: Duration::from_secs(30),
    }
}

pub(super) fn start(
    machines: &Path,
    machine: &Machine,
    wait: bool,
    out: &mut Output<'_>,
) -> Result<(), Problem> {
    let id = &machine.id;
    let req = json!({
        "v": 1,
        "id": 1,
        "op": "start",
        "machine": id,
        "pvg_host": sibling_tool("guesthouse-pvg-host").and_then(|p| p.to_str().map(str::to_owned)),
        "share_program": sibling_tool(guesthouse_share_core::SHARE_PROGRAM).and_then(|p| p.to_str().map(str::to_owned)),
    });

    if let Some(link) = AgentLink::open(machines) {
        link.send_request(&req, 1)?;
        if wait {
            link.wait_for_state(id, &["running"], START_WAIT, out.progress())?;
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": machine.name,
                    "state": "running",
                    "already_running": false,
                    "waited": true,
                    "warning": Value::Null,
                    "note": Value::Null,
                }));
            }
            writeln!(out.stdout(), "{} is running.", machine.name)?;
        } else {
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": machine.name,
                    "state": "starting",
                    "already_running": false,
                    "waited": false,
                    "warning": Value::Null,
                    "note": Value::Null,
                }));
            }
            writeln!(out.stdout(), "Starting {}.", machine.name)?;
        }
        return Ok(());
    }

    let agent = Agent::for_one_start(cli_agent_config(machines));
    let (tx, rx) = mpsc::channel();
    let _sub = agent.subscribe(tx);
    let reply_line = agent.handle(&req.to_string());
    let resp: Response =
        serde_json::from_str(&reply_line).map_err(|e| fail(format!("Invalid agent reply: {e}")))?;
    if !resp.ok {
        return Err(fail(resp.error.unwrap_or_else(|| "Start failed.".to_owned())));
    }
    let deadline = Instant::now() + START_WAIT;
    let run_dir = store::run_folder(machines, id);
    let mut up_since = None;
    while Instant::now() < deadline {
        if !wait
            && has_its_helpers(&run_dir)
            && up_since.get_or_insert_with(Instant::now).elapsed() >= EARLY_END
        {
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": machine.name,
                    "state": "starting",
                    "already_running": false,
                    "waited": false,
                    "warning": Value::Null,
                    "note": Value::Null,
                }));
            }
            writeln!(out.stdout(), "Starting {} in background.", machine.name)?;
            return Ok(());
        }
        if let Ok(line) = rx.recv_timeout(WAIT_POLL)
            && let Ok(val) = serde_json::from_str::<Value>(&line)
            && val["event"] == "state"
            && val["machine"] == id.as_str()
        {
            let state = val["state"].as_str().unwrap_or("");
            if state == "failed" {
                let reason = val["reason"].as_str().unwrap_or("unknown reason");
                return Err(fail(format!("Could not start {}: {reason}", machine.name)));
            }
            if state == "running" {
                if out.is_json() {
                    return out.write_json(&json!({
                        "id": machine.id,
                        "name": machine.name,
                        "state": "running",
                        "already_running": false,
                        "waited": true,
                        "warning": Value::Null,
                        "note": Value::Null,
                    }));
                }
                writeln!(out.stdout(), "{} is running.", machine.name)?;
                return Ok(());
            }
        }
    }
    Err(fail(format!("Timed out waiting for {} to start.", machine.name)))
}

fn has_its_helpers(run_dir: &Path) -> bool {
    let own = fs::read_to_string(run_dir.join(vmm::NATIVE_PID_FILE)).unwrap_or_default();
    process::read_file(&run_dir.join(crate::agent::PID_FILE))
        .is_some_and(|pid| own.trim() == pid.pid.to_string() && process::is_running(&pid))
}

pub(super) fn stop(
    machines: &Path,
    machine: &Machine,
    force: bool,
    out: &mut Output<'_>,
) -> Result<(), Problem> {
    if status_state_label(machines, machine).state.eq_ignore_ascii_case("off") {
        if out.is_json() {
            return out.write_json(&json!({
                "id": machine.id,
                "name": machine.name,
                "state": "off",
                "forced": force,
                "already_off": true,
                "note": Value::Null,
            }));
        }
        writeln!(out.stdout(), "{} is already off.", machine.name)?;
        return Ok(());
    }
    let id = &machine.id;
    let mut note: Option<String> = None;
    if let Some(link) = AgentLink::open(machines) {
        let op = if force { "force_off" } else { "shutdown" };
        let req = json!({ "v": 1, "id": 1, "op": op, "machine": id });
        link.send_request(&req, 1)?;
        if link.wait_for_state(id, &["off", "stopping_stalled"], AGENT_STOP_WAIT, out.progress())? != "off" {
            return Err(fail(still_runs(machine)));
        }
        if out.is_json() {
            return out.write_json(&json!({
                "id": machine.id,
                "name": machine.name,
                "state": "off",
                "forced": force,
                "already_off": false,
                "note": Value::Null,
            }));
        }
        writeln!(out.stdout(), "{} stopped.", machine.name)?;
        return Ok(());
    }

    let run_dir = store::run_folder(machines, id);
    let pid_file = run_dir.join(crate::agent::PID_FILE);
    let Some(pid) = vmm::live_pid(&run_dir) else {
        if out.is_json() {
            return out.write_json(&json!({
                "id": machine.id,
                "name": machine.name,
                "state": "off",
                "forced": force,
                "already_off": true,
                "note": Value::Null,
            }));
        }
        writeln!(out.stdout(), "{} is already off.", machine.name)?;
        return Ok(());
    };
    let ctrl = vmm::control_for_run_dir(&run_dir);
    let found = Found::now(&run_dir);
    let still = || process::is_running(&pid);
    let mut try_again = None;
    let mut look_again = None;
    if force {
        let _ = ctrl.quit();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && process::is_running(&pid) {
            std::thread::sleep(WAIT_POLL);
        }
        if process::is_running(&pid) {
            process::terminate(&pid);
        }
    } else {
        let asked = guest_channel::powers_off(machines, id, still);
        if !asked
            && still()
            && let Err(e) = ctrl.powerdown()
            && !gone_within(&pid, GOING_WAIT)
        {
            return Err(fail(format!("Cannot ask {} to shut down: {e}", machine.name)));
        }
        let again_at = Instant::now() + SECOND_PRESS_AFTER;
        try_again = Some((again_at, asked));
        if !asked && machine.kind == crate::launch::WINDOWS {
            look_again = Some(again_at + SECOND_PRESS_AFTER);
            if !gone_within(&pid, LOOK_AFTER) && guest_channel::is_behind_lock_screen(machines, id, still) {
                note = Some(guest_channel::BEHIND_LOCK_SCREEN.to_owned());
                writeln!(out.progress(), "{}", guest_channel::BEHIND_LOCK_SCREEN)?;
            }
        }
    }
    let deadline = Instant::now() + STOP_WAIT;
    while Instant::now() < deadline {
        if !process::is_running(&pid) {
            let again = found.ending(&run_dir).restarts && runs_again(&run_dir, START_AGAIN_WAIT);
            if again || !finish_stopped_cleanup(machines, id, &run_dir, &pid_file, CLEAR_UP_WAIT) {
                return Err(fail(format!("{} stopped, but was started again.", machine.name)));
            }
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": machine.name,
                    "state": "off",
                    "forced": force,
                    "already_off": false,
                    "note": note,
                }));
            }
            writeln!(out.stdout(), "{} stopped.", machine.name)?;
            return Ok(());
        }
        if let Some((_, asked)) = try_again.take_if(|(at, _)| Instant::now() >= *at)
            && (asked || !guest_channel::powers_off(machines, id, still))
            && still()
        {
            let _ = ctrl.powerdown();
        }
        if look_again.take_if(|at| Instant::now() >= *at).is_some()
            && guest_channel::is_behind_lock_screen(machines, id, still)
        {
            return Err(fail(format!("{RUNS_ON} {}", guest_channel::BEHIND_LOCK_SCREEN)));
        }
        std::thread::sleep(WAIT_POLL);
    }
    Err(fail(still_runs(machine)))
}

fn still_runs(machine: &Machine) -> String {
    format!(
        "Timed out waiting for {} to stop. It still runs: the guest may be finishing work or waiting for an answer on its screen. `guesthouse-vm stop {}` asks it again, `guesthouse-vm off {}` turns it off, and what is not saved in it is lost.",
        machine.name, machine.id, machine.id
    )
}

fn gone_within(pid: &process::Pid, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while process::is_running(pid) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(WAIT_POLL);
    }
    true
}

fn runs_again(run_dir: &Path, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if vmm::live_pid(run_dir).is_some() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn finish_stopped_cleanup(
    machines: &Path,
    id: &str,
    run_dir: &Path,
    pid_file: &Path,
    limit: Duration,
) -> bool {
    let deadline = Instant::now() + limit;
    let _held = loop {
        if let Some(held) = snapshots::lock_ended(machines, id) {
            break held;
        }
        if vmm::live_pid(run_dir).is_some() {
            return false;
        }
        if !machines.join(id).exists() || Instant::now() >= deadline {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let _ = fs::remove_file(pid_file);
    let host_pid_file = run_dir.join("host.pid");
    if process::read_file(&host_pid_file).is_none_or(|p| !process::is_running(&p)) {
        let _ = fs::remove_file(&host_pid_file);
    }
    crate::agent::lens::remove_pause_stamp(run_dir);
    throwaway::cleanup_after_stop(machines, id, run_dir, true);
    true
}

pub(super) fn remove(
    machines: &Path,
    machine: &Machine,
    yes: bool,
    out: &mut Output<'_>,
) -> Result<(), Problem> {
    refuse_unless_stopped(machines, machine).map_err(fail)?;
    if !yes {
        let message = format!("Pass --yes to remove `{}` (id: {}) permanently.", machine.name, machine.id);
        let mut fields = Map::new();
        fields.insert("id".into(), json!(machine.id));
        fields.insert("name".into(), json!(machine.name));
        fields.insert("deletes_files".into(), json!(true));
        fields.insert("disk".into(), json!(machine.disk));
        return out.confirm(fields, message);
    }
    let folder = Path::new(&machine.folder);
    fs::remove_dir_all(folder).map_err(|e| fail(format!("Cannot remove {}: {e}", folder.display())))?;
    let run = store::run_folder(machines, &machine.id);
    if run.exists() {
        let _ = fs::remove_dir_all(&run);
    }
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "removed": true,
            "deleted_files": true,
        }));
    }
    writeln!(out.stdout(), "Removed {}.", machine.name)?;
    Ok(())
}

pub(super) fn list_snapshots(
    machines: &Path,
    machine: &Machine,
    out: &mut Output<'_>,
) -> Result<(), Problem> {
    let list = snapshots::list(machines, &machine.id).map_err(fail)?;
    if out.is_json() {
        let items: Vec<Value> = list
            .iter()
            .map(|snap| {
                let left_out: Vec<Value> = snap
                    .left_out
                    .iter()
                    .map(|left| json!({ "path": left.path, "why": left_out_words(left.why) }))
                    .collect();
                json!({
                    "id": snap.id,
                    "tag": snap.id.to_string(),
                    "name": snap.name,
                    "taken": snap.taken,
                    "own_bytes": snap.own_bytes,
                    "automatic": snap.name.starts_with("Automatic:"),
                    "running": snap.running.as_ref().map(|r| json!({ "flushed": r.flushed })),
                    "left_out": left_out,
                })
            })
            .collect();
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "snapshots": items,
            "unsupported_reason": Value::Null,
        }));
    }
    if list.is_empty() {
        writeln!(out.stdout(), "{} has no snapshots.", machine.name)?;
        return Ok(());
    }
    for snap in list {
        let size = snap
            .own_bytes
            .map(|b| format!("{:.1} GiB", b as f64 / (1024.0 * 1024.0 * 1024.0)))
            .unwrap_or_else(|| "unknown size".to_owned());
        let how = match snap.running {
            Some(running) if running.flushed => ", taken while running",
            Some(_) => ", taken while running, not flushed by the guest",
            None => "",
        };
        writeln!(out.stdout(), "{:<6} {}  (taken {}, {size}{how})", snap.id, snap.name, snap.taken)?;
        for left in &snap.left_out {
            writeln!(out.stdout(), "       not kept: {} ({})", left.path, left_out_words(left.why))?;
        }
    }
    Ok(())
}

fn left_out_words(why: snapshots::LeftOutWhy) -> &'static str {
    match why {
        snapshots::LeftOutWhy::OtherVolume => "on another volume",
        snapshots::LeftOutWhy::Shared => "another machine has it too",
    }
}

pub(super) fn take_snapshot(
    machines: &Path,
    machine: &Machine,
    name: &str,
    out: &mut Output<'_>,
) -> Result<(), Problem> {
    let id = snapshots::take(machines, &machine.id, name, auto_snapshot::unix_now()).map_err(fail)?;
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "snapshot": name,
            "tag": id.to_string(),
        }));
    }
    writeln!(out.stdout(), "Saved snapshot `{name}` (id: {id}) for {}.", machine.name)?;
    Ok(())
}

pub(super) fn go_back(
    machines: &Path,
    machine: &Machine,
    snapshot: Option<&str>,
    yes: bool,
    out: &mut Output<'_>,
) -> Result<(), Problem> {
    let all = snapshots::list(machines, &machine.id).map_err(fail)?;
    let target = match snapshot {
        Some(key) => resolve_snapshot(&all, key)?,
        None => auto_snapshot::latest(machines, &machine.id)
            .map_err(fail)?
            .ok_or_else(|| fail("No automatic snapshot found for this machine."))?,
    };
    if !yes {
        let mut fields = Map::new();
        fields.insert("id".into(), json!(machine.id));
        fields.insert("name".into(), json!(machine.name));
        fields.insert("snapshot".into(), json!(target.name));
        fields.insert("tag".into(), json!(target.id.to_string()));
        return out.confirm(fields, "Pass --yes to confirm restoring this snapshot.".into());
    }
    snapshots::go_back(machines, &machine.id, target.id).map_err(fail)?;
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "snapshot": target.name,
            "tag": target.id.to_string(),
        }));
    }
    writeln!(out.stdout(), "Restored {} to snapshot `{}` (id: {}).", machine.name, target.name, target.id)?;
    Ok(())
}

pub(super) fn delete_snapshot(
    machines: &Path,
    machine: &Machine,
    key: &str,
    yes: bool,
    out: &mut Output<'_>,
) -> Result<(), Problem> {
    let all = snapshots::list(machines, &machine.id).map_err(fail)?;
    let target = resolve_snapshot(&all, key)?;
    if !yes {
        let mut fields = Map::new();
        fields.insert("id".into(), json!(machine.id));
        fields.insert("name".into(), json!(machine.name));
        fields.insert("snapshot".into(), json!(target.name));
        fields.insert("tag".into(), json!(target.id.to_string()));
        return out.confirm(fields, "Pass --yes to confirm deleting this snapshot.".into());
    }
    snapshots::delete(machines, &machine.id, target.id).map_err(fail)?;
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "deleted": true,
            "snapshot": target.name,
            "tag": target.id.to_string(),
        }));
    }
    writeln!(out.stdout(), "Deleted snapshot `{}` (id: {}) from {}.", target.name, target.id, machine.name)?;
    Ok(())
}

fn resolve_snapshot(all: &[snapshots::Shown], key: &str) -> Result<snapshots::Shown, Problem> {
    if let Ok(num) = key.parse::<u64>()
        && let Some(found) = all.iter().find(|s| s.id == num)
    {
        return Ok(found.clone());
    }
    all.iter()
        .find(|s| s.name.eq_ignore_ascii_case(key))
        .cloned()
        .ok_or_else(|| fail(format!("No snapshot matching `{key}`.")))
}

pub(super) fn duplicate_machine(
    machines: &Path,
    machine: &Machine,
    name: Option<&str>,
    throwaway_copy: bool,
    delete_when_stopped: bool,
    out: &mut Output<'_>,
) -> Result<(), Problem> {
    let default_name = format!("{} Copy", machine.name);
    let copy_name = name.unwrap_or(&default_name);
    let new_id = duplicate::duplicate(machines, &machine.id, copy_name, throwaway_copy).map_err(fail)?;
    if delete_when_stopped {
        let marker = machines.join(&new_id).join(throwaway::DELETE_WHEN_STOPPED);
        fs::write(&marker, b"").map_err(|e| fail(format!("Cannot mark delete-when-stopped: {e}")))?;
    }
    if out.is_json() {
        return out.write_json(&json!({
            "source_id": machine.id,
            "source_name": machine.name,
            "copy_id": new_id,
            "copy_name": copy_name,
            "throwaway": throwaway_copy,
            "delete_when_stopped": delete_when_stopped,
            "waited": true,
        }));
    }
    writeln!(out.stdout(), "Created copy `{copy_name}` (id: {new_id}).")?;
    Ok(())
}

pub(super) fn export_machine(
    machines: &Path,
    machine: &Machine,
    file: &str,
    out: &mut Output<'_>,
) -> Result<(), Problem> {
    carry::export(machines, &machine.id, Path::new(file)).map_err(fail)?;
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "file": file,
            "waited": true,
        }));
    }
    writeln!(out.stdout(), "Exported {} to {file}.", machine.name)?;
    Ok(())
}

pub(super) fn import_machine(
    machines: &Path,
    file: &str,
    name: Option<&str>,
    out: &mut Output<'_>,
) -> Result<(), Problem> {
    let fw_dir = crate::environment::development("GUESTHOUSE_FIRMWARE_DIR").map(PathBuf::from);
    let id = carry::import(machines, Path::new(file), name, fw_dir.as_deref()).map_err(fail)?;
    let imported_name = store::find(machines, &id).map(|m| m.name).unwrap_or_else(|_| id.clone());
    if out.is_json() {
        return out.write_json(&json!({
            "id": id,
            "name": imported_name,
            "file": file,
            "notes": [],
        }));
    }
    writeln!(out.stdout(), "Imported machine (id: {id}).")?;
    Ok(())
}

pub(super) fn idle_check(
    machines: &Path,
    machine: &Machine,
    minutes: Option<u64>,
    out: &mut Output<'_>,
) -> Result<(), Problem> {
    let _ = minutes;
    let summary = idle::check_idle(machines, &machine.id, idle::DEFAULT_SAMPLE_WINDOW).map_err(fail)?;
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "state": summary.state,
            "headline": summary.headline,
            "lines": summary.lines,
            "limits": summary.limits,
        }));
    }
    writeln!(out.stdout(), "{}: {}", summary.state, summary.headline)?;
    for line in summary.lines {
        writeln!(out.stdout(), "  {line}")?;
    }
    writeln!(out.stdout(), "{}", summary.limits)?;
    Ok(())
}

pub(super) fn lean_apply(machines: &Path, machine: &Machine, out: &mut Output<'_>) -> Result<(), Problem> {
    let status = lean::apply_now(machines, &machine.id).map_err(fail)?;
    let detail = status.outcome_text.as_deref().unwrap_or(&status.what_it_does);
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "lean": status.lean,
            "detail": detail,
        }));
    }
    writeln!(out.stdout(), "Lean Windows {}: {detail}", if status.lean { "enabled" } else { "off" },)?;
    Ok(())
}

pub(super) fn scan_all(machines: &Path, machine: &Machine, out: &mut Output<'_>) -> Result<(), Problem> {
    let msg = scan_exclusions::set(machines, &machine.id, Vec::new()).map_err(fail)?;
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "message": msg,
        }));
    }
    writeln!(out.stdout(), "{msg}")?;
    Ok(())
}

pub(super) fn usb_cmd(machines: &Path, action: &UsbAction, out: &mut Output<'_>) -> Result<(), Problem> {
    match action {
        UsbAction::List { machine: None } => {
            let devs = usb::list_host_devices().map_err(fail)?;
            print_usb(&devs, None, out)?;
        }
        UsbAction::List { machine: Some(name) } => {
            let m = crate::cli::find_machine(machines, name)?;
            let devs = usb::list_for_machine(machines, &m.id).map_err(fail)?;
            print_usb(&devs, Some(&m), out)?;
        }
        UsbAction::Attach { machine, device_id } => {
            let m = crate::cli::find_machine(machines, machine)?;
            let devs = usb::list_for_machine(machines, &m.id).map_err(fail)?;
            let dev = devs
                .into_iter()
                .find(|d| d.id == *device_id)
                .ok_or_else(|| fail(format!("No host USB device with id `{device_id}`.")))?;
            usb::attach(machines, &m.id, dev.vendor_id, dev.product_id, &dev.id).map_err(fail)?;
            if out.is_json() {
                return out.write_json(&json!({
                    "id": m.id,
                    "name": m.name,
                    "action": "attach",
                    "device_id": dev.id,
                    "device_name": dev.name,
                    "vendor_id": format!("{:04x}", dev.vendor_id),
                    "product_id": format!("{:04x}", dev.product_id),
                }));
            }
            writeln!(out.stdout(), "Attached {} ({}) to {}.", dev.name, dev.id, m.name)?;
        }
        UsbAction::Detach { machine, device_id } => {
            let m = crate::cli::find_machine(machines, machine)?;
            usb::detach(machines, &m.id, device_id).map_err(fail)?;
            if out.is_json() {
                return out.write_json(&json!({
                    "id": m.id,
                    "name": m.name,
                    "action": "detach",
                    "device_id": device_id,
                }));
            }
            writeln!(out.stdout(), "Detached USB device {device_id} from {}.", m.name)?;
        }
        UsbAction::RuleList { machine } => {
            let m = crate::cli::find_machine(machines, machine)?;
            let rules = crate::usb_rules::list_rules(machines, &m.id).map_err(fail)?;
            if out.is_json() {
                let items: Vec<Value> = rules
                    .iter()
                    .map(|r| {
                        json!({
                            "vendor_id": format!("{:04x}", r.vendor_id),
                            "product_id": format!("{:04x}", r.product_id),
                            "serial": r.serial,
                            "label": r.label,
                            "auto_connect": r.auto_connect,
                        })
                    })
                    .collect();
                return out.write_json(&json!({ "id": m.id, "name": m.name, "rules": items }));
            }
            if rules.is_empty() {
                writeln!(out.stdout(), "No USB auto-connect rules for {}.", m.name)?;
            } else {
                for r in rules {
                    let serial = r.serial.as_deref().unwrap_or("-");
                    let label = r.label.as_deref().unwrap_or("");
                    writeln!(
                        out.stdout(),
                        "{:04x}:{:04x}  serial={serial}  {label}",
                        r.vendor_id,
                        r.product_id
                    )?;
                }
            }
        }
        UsbAction::RuleAdd { machine, vid_pid, serial, label } => {
            let m = crate::cli::find_machine(machines, machine)?;
            let (vendor_id, product_id) = crate::usb_rules::parse_vid_pid(vid_pid).map_err(fail)?;
            crate::usb_rules::add_rule(
                machines,
                &m.id,
                crate::usb_rules::UsbAutoRule {
                    vendor_id,
                    product_id,
                    serial: serial.clone(),
                    label: label.clone(),
                    auto_connect: true,
                },
            )
            .map_err(fail)?;
            if out.is_json() {
                return out.write_json(&json!({
                    "id": m.id,
                    "name": m.name,
                    "action": "rule_add",
                    "vendor_id": format!("{vendor_id:04x}"),
                    "product_id": format!("{product_id:04x}"),
                    "serial": serial,
                    "label": label,
                }));
            }
            writeln!(
                out.stdout(),
                "Added USB auto-connect rule {:04x}:{:04x} for {}.",
                vendor_id,
                product_id,
                m.name
            )?;
        }
        UsbAction::RuleRemove { machine, vid_pid, serial } => {
            let m = crate::cli::find_machine(machines, machine)?;
            let (vendor_id, product_id) = crate::usb_rules::parse_vid_pid(vid_pid).map_err(fail)?;
            crate::usb_rules::remove_rule(machines, &m.id, vendor_id, product_id, serial.as_deref())
                .map_err(fail)?;
            if out.is_json() {
                return out.write_json(&json!({
                    "id": m.id,
                    "name": m.name,
                    "action": "rule_remove",
                    "vendor_id": format!("{vendor_id:04x}"),
                    "product_id": format!("{product_id:04x}"),
                    "serial": serial,
                }));
            }
            writeln!(
                out.stdout(),
                "Removed USB auto-connect rule {:04x}:{:04x} from {}.",
                vendor_id,
                product_id,
                m.name
            )?;
        }
        UsbAction::Disks => {
            let disks = crate::usb_disk::list_usb_block_disks().map_err(fail)?;
            if out.is_json() {
                let items: Vec<Value> = disks
                    .iter()
                    .map(|d| {
                        json!({
                            "device_node": d.device_node,
                            "size_bytes": d.size_bytes,
                            "media_name": d.media_name,
                            "mounted_partitions": d.mounted_partitions,
                        })
                    })
                    .collect();
                return out.write_json(&json!({ "disks": items }));
            }
            if disks.is_empty() {
                writeln!(out.stdout(), "No external USB block disks found.")?;
            } else {
                for d in disks {
                    let state = if d.mounted_partitions.is_empty() {
                        "unmounted".to_owned()
                    } else {
                        format!("mounted ({})", d.mounted_partitions.join(", "))
                    };
                    let gib = d.size_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
                    writeln!(
                        out.stdout(),
                        "{:<12} {:>6.1} GiB  {:<24} {}",
                        d.device_node,
                        gib,
                        d.media_name,
                        state
                    )?;
                }
            }
        }
        UsbAction::AttachDisk { machine, disk, unmount, read_only } => {
            let m = crate::cli::find_machine(machines, machine)?;
            let entry = crate::usb_disk::attach_usb_disk(machines, &m.id, disk, *unmount, *read_only)
                .map_err(fail)?;
            if out.is_json() {
                return out.write_json(&json!({
                    "id": m.id,
                    "name": m.name,
                    "action": "attach_disk",
                    "path": entry.path,
                    "read_only": read_only,
                }));
            }
            writeln!(out.stdout(), "Attached raw USB block disk {} to {}.", entry.path, m.name)?;
        }
    }
    Ok(())
}

fn print_usb(
    devs: &[usb::UsbDevice],
    machine: Option<&Machine>,
    out: &mut Output<'_>,
) -> Result<(), Problem> {
    if out.is_json() {
        let items: Vec<Value> = devs
            .iter()
            .map(|d| {
                json!({
                    "id": d.id,
                    "vendor_id": format!("{:04x}", d.vendor_id),
                    "product_id": format!("{:04x}", d.product_id),
                    "name": d.name,
                    "attached": d.attached,
                })
            })
            .collect();
        let mut obj = Map::new();
        if let Some(m) = machine {
            obj.insert("id".into(), json!(m.id));
            obj.insert("name".into(), json!(m.name));
        }
        obj.insert("devices".into(), Value::Array(items));
        return out.write_json(&Value::Object(obj));
    }
    if devs.is_empty() {
        writeln!(out.stdout(), "No host USB devices found.")?;
        return Ok(());
    }
    for d in devs {
        let attached = if d.attached { " [attached]" } else { "" };
        writeln!(
            out.stdout(),
            "{:<26} {:04x}:{:04x}  {}{attached}",
            d.id,
            d.vendor_id,
            d.product_id,
            d.name
        )?;
    }
    Ok(())
}

pub(crate) fn status_state_label(machines: &Path, machine: &Machine) -> MachineState {
    let run_dir = store::run_folder(machines, &machine.id);
    let running = vmm::live_pid(&run_dir).is_some();
    let state = if running {
        match vmm::control_for_run_dir(&run_dir).is_running().ok().flatten() {
            Some(true) => "running",
            Some(false) => "paused",
            None => "unresponsive",
        }
    } else {
        "off"
    };
    MachineState { machine: machine.id.clone(), state: state.to_owned(), ..MachineState::default() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finish_stopped_cleanup_removes_pids_and_delete_when_stopped_throwaway_machine() {
        let root = std::env::temp_dir().join(format!("gh-ops-stop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let machines = root.join("Machines");
        let machine_dir = machines.join("throwaway-vm");
        let run_dir = store::run_folder(&machines, "throwaway-vm");
        fs::create_dir_all(&machine_dir).unwrap();
        fs::create_dir_all(run_dir.join(throwaway::RUN_COPY_DIR)).unwrap();
        fs::write(machine_dir.join(throwaway::DELETE_WHEN_STOPPED), "").unwrap();
        let pid_file = run_dir.join(crate::agent::PID_FILE);
        let host_pid_file = run_dir.join("host.pid");
        fs::write(&pid_file, "999999\n").unwrap();
        fs::write(&host_pid_file, "999999\n").unwrap();

        let finish = |limit| finish_stopped_cleanup(&machines, "throwaway-vm", &run_dir, &pid_file, limit);

        let busy = fs::File::open(&machine_dir).unwrap();
        busy.try_lock().unwrap();
        assert!(finish(Duration::from_millis(100)));
        assert!(machine_dir.exists() && pid_file.exists() && host_pid_file.exists());

        let own = process::identify(std::process::id() as i32).unwrap();
        process::write_file(&pid_file, &own).unwrap();
        assert!(!finish(Duration::from_secs(30)));
        assert!(machine_dir.exists() && pid_file.exists());
        fs::write(&pid_file, "999999\n").unwrap();

        let done = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(busy);
        });
        assert!(finish(Duration::from_secs(30)));
        done.join().unwrap();

        assert!(!machine_dir.exists(), "delete-when-stopped folder should be removed");
        assert!(!run_dir.exists(), "run folder for deleted throwaway copy should be removed");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn finish_stopped_cleanup_removes_stale_pause_stamp_and_keeps_event_log() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let machine_dir = machines.join("normal-vm");
        let run_dir = store::run_folder(&machines, "normal-vm");
        fs::create_dir_all(&machine_dir).unwrap();
        fs::create_dir_all(&run_dir).unwrap();
        let pid_file = run_dir.join(crate::agent::PID_FILE);
        fs::write(&pid_file, "999999\n").unwrap();
        let stamp = run_dir.join(crate::agent::lens::LENS_PAUSE_STAMP_FILE);
        fs::write(&stamp, "12345\n").unwrap();
        let log = run_dir.join(guesthouse_helper_mac::lens_log::LENS_EVENTS_FILE);
        fs::write(&log, "{\"kind\":\"vm.pause\"}\n").unwrap();

        assert!(finish_stopped_cleanup(&machines, "normal-vm", &run_dir, &pid_file, Duration::from_secs(5)));
        assert!(!pid_file.exists());
        assert!(!stamp.exists(), "finish_stopped_cleanup must remove stale lens-pause.ts");
        assert_eq!(fs::read_to_string(&log).unwrap(), "{\"kind\":\"vm.pause\"}\n");
    }
}
