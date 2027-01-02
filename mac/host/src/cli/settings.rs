// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Settings, port forwarding, virtual disk, recipe, and machine creation handlers for `guesthouse-vm`.

use crate::cli::Problem;
use crate::cli::args::{DiskAction, ForwardAction, NewOptions};
use crate::cli::json_out::{Output, non_empty};
use crate::cli::mcp_folder;
use crate::clipboard::{self, Switch, ToGuest};
use crate::launch::DiskFlush;
use crate::network::{self, NetworkMode, PortForward};
use crate::snapshots::refuse_unless_stopped;
use crate::store::{self, MACHINE_FILE, MAX_MCP_CP_MAX_MIB, Machine};
use crate::{auto_snapshot, create, extra_disks, guest_manage, security, sound, startup, throwaway};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};

fn fail(msg: impl Into<String>) -> Problem {
    Problem::Failed(msg.into())
}

fn parse_bool(value: &str, key: &str) -> Result<bool, Problem> {
    match value.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Ok(true),
        "off" | "false" | "no" | "0" => Ok(false),
        _ => Err(Problem::Usage(format!("Setting `{key}` expects on or off, got `{value}`."))),
    }
}

fn parse_mcp_cp_max_mib(value: &str) -> Result<Option<u32>, Problem> {
    if value.eq_ignore_ascii_case("default") {
        return Ok(None);
    }
    let digits = !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit());
    match value.parse::<u32>().ok().filter(|_| digits) {
        Some(mib) if (1..=MAX_MCP_CP_MAX_MIB).contains(&mib) => Ok(Some(mib)),
        _ => Err(Problem::Usage(format!(
            "mcp-cp-max-mib expects default or a whole number of MiB from 1 to {MAX_MCP_CP_MAX_MIB}."
        ))),
    }
}

pub(crate) fn host_cpu_and_memory_mb() -> (u32, u64) {
    let cores = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(8);
    let mut mem_bytes: u64 = 0;
    let mut size = std::mem::size_of::<u64>();
    let mut mib = [libc::CTL_HW, libc::HW_MEMSIZE];
    // SAFETY: reads read-only hw.memsize sysctl into a stack u64.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&mut mem_bytes as *mut u64).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    let mem_mb = if rc == 0 && mem_bytes > 0 { mem_bytes / (1024 * 1024) } else { 16 * 1024 };
    (cores, mem_mb)
}

pub(super) fn show(machine: &Machine, out: &mut Output<'_>) -> Result<(), Problem> {
    let policy = clipboard::policy(&Path::new(&machine.folder).join(MACHINE_FILE));
    let folder = Path::new(&machine.folder);
    let recipe_summary = crate::recipes::read_chosen(folder).map(|chosen| {
        let outcome = crate::recipes::read_outcome(folder);
        crate::recipes::summary(&chosen, &outcome, machine.throwaway)
    });
    if out.is_json() {
        let forwards: Vec<Value> = machine
            .network
            .forwards
            .iter()
            .map(|f| json!({ "protocol": f.protocol.name(), "host": f.host, "guest": f.guest }))
            .collect();
        let mcp_folders: Vec<Value> = machine
            .mcp_folders
            .iter()
            .map(|f| json!({ "name": f.name, "mode": f.mode, "path": f.path, "hidden": f.hidden }))
            .collect();
        let mut body = Map::new();
        body.insert("id".into(), json!(machine.id));
        body.insert("name".into(), json!(machine.name));
        body.insert("kind".into(), json!(machine.kind));
        body.insert("folder".into(), json!(machine.folder));
        body.insert("vmm".into(), json!(machine.vmm.name()));
        body.insert("cores".into(), json!(machine.cores));
        body.insert("ram_mib".into(), json!(machine.memory_mb));
        body.insert("disk".into(), json!(machine.disk));
        body.insert("disk_folder".into(), json!(machine.disk_folder));
        body.insert("disk_flush".into(), json!(machine.disk_flush.name()));
        body.insert("tso".into(), json!(machine.tso_choice));
        body.insert("nested".into(), json!(machine.nested));
        body.insert("system_disk_virtio".into(), json!(machine.system_disk_virtio));
        body.insert("network".into(), json!(machine.network.mode.name()));
        body.insert("local_dns".into(), json!(crate::local_dns::machine_hostname(&machine.name)));
        body.insert("mac".into(), json!(machine.network.mac));
        body.insert("bridge".into(), json!(machine.network.bridge_interface));
        body.insert("only_through".into(), json!(machine.network.only_through));
        body.insert("only_through_dns".into(), json!(machine.network.only_through_dns));
        body.insert("only_through_ipv6".into(), json!(machine.network.only_through_ipv6));
        body.insert("forwards".into(), json!(forwards));
        body.insert("clipboard_to_guest".into(), json!(policy.clipboard_to_guest.name()));
        body.insert("sound".into(), json!(machine.sound));
        body.insert("start_with_pc".into(), json!(machine.start_with_pc));
        body.insert("on_close".into(), json!(machine.on_close.name()));
        body.insert("pause_on_sleep".into(), json!(machine.pause_on_sleep));
        body.insert("lens_events".into(), json!(machine.lens_events));
        body.insert("idle_action".into(), json!(machine.idle_action.name()));
        body.insert("idle_minutes".into(), json!(machine.idle_minutes));
        body.insert("travel_mode".into(), json!(machine.travel_mode));
        body.insert("travel_idle_minutes".into(), json!(machine.travel_idle_minutes));
        body.insert("allow_mcp".into(), json!(machine.allow_mcp));
        body.insert("allow_mcp_exec".into(), json!(machine.allow_mcp_exec));
        body.insert("allow_mcp_admin".into(), json!(machine.allow_mcp_admin));
        body.insert("mcp_cp_max_mib".into(), json!(machine.effective_mcp_cp_max_mib()));
        body.insert("mcp_cp_max_mib_default".into(), json!(machine.mcp_cp_max_mib.is_none()));
        body.insert("mcp_folders".into(), json!(mcp_folders));
        body.insert("auto_snapshot".into(), json!(machine.auto_snapshot));
        body.insert("throwaway".into(), json!(machine.throwaway));
        body.insert("tpm".into(), json!(machine.tpm));
        body.insert("secure_boot".into(), json!(machine.secure_boot));
        body.insert("share".into(), json!(machine.shared_folder));
        body.insert("share_read_only".into(), json!(machine.shared_folder_read_only));
        body.insert("share_virtiofs".into(), json!(machine.shared_folder_virtiofs));
        body.insert("share_project_files".into(), json!(machine.shared_folder_project_files));
        body.insert("share_cache_ms".into(), json!(machine.shared_folder_virtiofs_cache_ms));
        body.insert("remote_desktop".into(), json!(machine.remote_desktop));
        body.insert("ssh".into(), json!(machine.ssh));
        body.insert("recipe".into(), json!(recipe_summary));
        body.insert("extra_disks".into(), json!(machine.extra_disks.len()));
        return out.write_json(&Value::Object(body));
    }
    writeln!(out.stdout(), "Name:            {}", machine.name)?;
    writeln!(out.stdout(), "ID:              {}", machine.id)?;
    writeln!(out.stdout(), "Kind:            {}", machine.kind)?;
    writeln!(out.stdout(), "VMM:             {}", machine.vmm.name())?;
    writeln!(out.stdout(), "Cores:           {}", machine.cores)?;
    writeln!(out.stdout(), "RAM:             {} MiB", machine.memory_mb)?;
    writeln!(out.stdout(), "Disk flush:      {}", machine.disk_flush.name())?;
    if matches!(machine.kind.as_str(), crate::launch::LINUX | crate::launch::WINDOWS) {
        writeln!(out.stdout(), "TSO:             {}", machine.tso_choice.map_or("auto (off)", on_off))?;
    }
    if machine.kind == crate::launch::LINUX {
        if machine.nested {
            writeln!(out.stdout(), "Nested:          on")?;
        }
        writeln!(
            out.stdout(),
            "System disk:     {}",
            if machine.system_disk_virtio { "virtio-blk-iothread" } else { "nvme" }
        )?;
    }
    writeln!(out.stdout(), "Network mode:    {}", machine.network.mode.name())?;
    writeln!(out.stdout(), "Local DNS:       {}", crate::local_dns::machine_hostname(&machine.name))?;
    if let Some(mac) = &machine.network.mac {
        writeln!(out.stdout(), "MAC:             {mac}")?;
    }
    if let Some(iface) = &machine.network.bridge_interface {
        writeln!(out.stdout(), "Bridge iface:    {iface}")?;
    }
    if let Some(iface) = &machine.network.only_through {
        writeln!(out.stdout(), "Only through:    {iface}")?;
    }
    if let Some(dns) = &machine.network.only_through_dns {
        writeln!(out.stdout(), "VPN DNS:         {dns}")?;
    }
    if machine.network.only_through.is_some() {
        writeln!(out.stdout(), "VPN IPv6:        {}", on_off(machine.network.only_through_ipv6))?;
    }
    for fwd in &machine.network.forwards {
        writeln!(
            out.stdout(),
            "Forward:         {} 127.0.0.1:{} -> {}",
            fwd.protocol.name(),
            fwd.host,
            fwd.guest
        )?;
    }
    writeln!(out.stdout(), "clipboard-to-guest: {}", policy.clipboard_to_guest.name())?;
    for switch in Switch::ALL {
        writeln!(out.stdout(), "{}: {}", switch.key().replace('_', "-"), on_off(switch.on(policy)))?;
    }
    writeln!(out.stdout(), "Sound:           {}", on_off(machine.sound))?;
    writeln!(out.stdout(), "Start with Mac:  {}", on_off(machine.start_with_pc))?;
    writeln!(out.stdout(), "On close:        {}", machine.on_close.name())?;
    writeln!(out.stdout(), "Pause on sleep:  {}", on_off(machine.pause_on_sleep))?;
    writeln!(out.stdout(), "Lens events:     {}", on_off(machine.lens_events))?;
    writeln!(out.stdout(), "Idle action:     {}", machine.idle_action.name())?;
    writeln!(out.stdout(), "Idle minutes:    {}", machine.idle_minutes)?;
    writeln!(out.stdout(), "Travel mode:     {}", on_off(machine.travel_mode))?;
    if machine.travel_mode {
        writeln!(out.stdout(), "Travel idle min: {}", machine.travel_idle_minutes)?;
    }
    writeln!(out.stdout(), "Allow MCP:       {}", on_off(machine.allow_mcp))?;
    writeln!(out.stdout(), "Allow MCP exec:  {}", on_off(machine.allow_mcp_exec))?;
    writeln!(out.stdout(), "Allow MCP admin: {}", on_off(machine.allow_mcp_admin))?;
    let default_note = if machine.mcp_cp_max_mib.is_none() { " (default)" } else { "" };
    writeln!(out.stdout(), "MCP copy limit:  {} MiB{default_note}", machine.effective_mcp_cp_max_mib())?;
    writeln!(out.stdout(), "MCP folders:     {}", mcp_folder::summary(machine))?;
    writeln!(out.stdout(), "Auto-snapshot:   {}", on_off(machine.auto_snapshot))?;
    writeln!(out.stdout(), "Throwaway:       {}", on_off(machine.throwaway))?;
    writeln!(out.stdout(), "vTPM 2.0:        {}", on_off(machine.tpm))?;
    writeln!(out.stdout(), "Secure Boot:     {}", on_off(machine.secure_boot))?;
    writeln!(out.stdout(), "Shared folder:   {}", machine.shared_folder.as_deref().unwrap_or("none"))?;
    writeln!(out.stdout(), "Share read-only: {}", on_off(machine.shared_folder_read_only))?;
    if machine.kind == crate::launch::LINUX {
        writeln!(out.stdout(), "Share VirtIO-FS: {}", on_off(machine.shared_folder_virtiofs))?;
        if machine.shared_folder_virtiofs {
            writeln!(out.stdout(), "Share project files: {}", on_off(machine.shared_folder_project_files))?;
            writeln!(out.stdout(), "Share cache lifetime: {} ms", machine.shared_folder_virtiofs_cache_ms)?;
        }
    }
    if let Some(rdp) = machine.remote_desktop {
        writeln!(out.stdout(), "Remote Desktop:  {}", on_off(rdp))?;
    }
    if let Some(ssh) = machine.ssh {
        writeln!(out.stdout(), "SSH:             {}", on_off(ssh))?;
    }
    if let Some(df) = &machine.disk_folder {
        writeln!(out.stdout(), "Disk folder:     {df}")?;
    }
    if let Some(summary) = recipe_summary {
        writeln!(out.stdout(), "Recipe:          {summary}")?;
    }
    writeln!(out.stdout(), "Extra disks:     {}", machine.extra_disks.len())?;
    Ok(())
}

fn on_off(v: bool) -> &'static str {
    if v { "on" } else { "off" }
}

pub(super) fn set(
    machines: &Path,
    machine: &Machine,
    key: &str,
    value: &str,
    out: &mut Output<'_>,
) -> Result<(), Problem> {
    let (host_cores, host_mem_mb) = host_cpu_and_memory_mb();
    let id = &machine.id;
    let mut note: Option<String> = None;
    match key {
        "clipboard-to-guest" => {
            let mode = serde_json::from_value::<ToGuest>(value.into()).map_err(|_| {
                Problem::Usage("clipboard-to-guest expects off, command or automatic.".into())
            })?;
            clipboard::set_to_guest(machines, id, mode).map_err(fail)?;
        }
        key if key == "clipboard" || key.starts_with("clipboard-") => {
            let switch = Switch::ALL
                .into_iter()
                .find(|s| s.key().replace('_', "-") == key)
                .ok_or_else(|| Problem::Usage(format!("Unknown setting `{key}`.")))?;
            clipboard::set_switch(machines, id, switch, parse_bool(value, key)?).map_err(fail)?;
        }
        "disk-flush" => {
            let mode = serde_json::from_value::<DiskFlush>(value.into())
                .map_err(|_| Problem::Usage("disk-flush expects full, fsync, or none.".into()))?;
            refuse_unless_stopped(machines, machine).map_err(fail)?;
            store::update_settings_json(machines, id, |settings| {
                settings["disk_flush"] = mode.name().into();
                Ok(())
            })
            .map_err(fail)?;
            if mode == DiskFlush::None {
                let warn = "Warning: guest flushes are ignored. A crash can corrupt the disk.";
                note = Some(warn.to_owned());
                writeln!(out.progress(), "{warn}")?;
            }
        }
        "cores" => {
            refuse_unless_stopped(machines, machine).map_err(fail)?;
            let cores: u32 =
                value.parse().map_err(|_| Problem::Usage(format!("Invalid cores `{value}`.")))?;
            create::set_hardware(machines, id, cores, machine.memory_mb, host_cores, host_mem_mb)
                .map_err(|errs| fail(errs.join("\n")))?;
        }
        "ram" => {
            refuse_unless_stopped(machines, machine).map_err(fail)?;
            let gib: u64 =
                value.parse().map_err(|_| Problem::Usage(format!("Invalid RAM GiB `{value}`.")))?;
            let mem_mb = gib.saturating_mul(1024);
            create::set_hardware(machines, id, machine.cores, mem_mb, host_cores, host_mem_mb)
                .map_err(|errs| fail(errs.join("\n")))?;
        }
        "network" => {
            let mut next = machine.network.clone();
            next.mode = match value {
                "nat" => NetworkMode::Nat,
                "none" | "off" => NetworkMode::None,
                "bridged" => NetworkMode::Bridged,
                _ => return Err(Problem::Usage("network expects nat, none, off, or bridged.".into())),
            };
            network::set_network(machines, id, next).map_err(|errs| fail(errs.join("\n")))?;
        }
        "bridge" => {
            let mut next = machine.network.clone();
            next.bridge_interface =
                if value == "auto" || value == "none" { None } else { Some(value.to_owned()) };
            network::set_network(machines, id, next).map_err(|errs| fail(errs.join("\n")))?;
        }
        "mac" => {
            let mut next = machine.network.clone();
            next.mac = if value == "auto" || value == "none" { None } else { Some(value.to_owned()) };
            network::set_network(machines, id, next).map_err(|errs| fail(errs.join("\n")))?;
        }
        "only-through" => {
            let mut next = machine.network.clone();
            if value == "none" || value == "off" {
                next.only_through = None;
                next.only_through_ipv6 = false;
            } else {
                next.only_through = Some(value.to_owned());
            }
            network::set_network(machines, id, next).map_err(|errs| fail(errs.join("\n")))?;
        }
        "only-through-dns" => {
            let mut next = machine.network.clone();
            next.only_through_dns =
                if value == "none" || value == "off" { None } else { Some(value.to_owned()) };
            network::set_network(machines, id, next).map_err(|errs| fail(errs.join("\n")))?;
        }
        "only-through-ipv6" => {
            let mut next = machine.network.clone();
            next.only_through_ipv6 = parse_bool(value, key)?;
            network::set_network(machines, id, next).map_err(|errs| fail(errs.join("\n")))?;
        }
        "sound" => sound::set_enabled(machines, id, parse_bool(value, key)?).map_err(fail)?,
        "start-with-pc" => startup::set_start_with_pc(machines, id, parse_bool(value, key)?).map_err(fail)?,
        "on-close" => {
            let action = store::OnClose::ALL
                .into_iter()
                .find(|action| action.name() == value)
                .ok_or_else(|| Problem::Usage("on-close expects default, keep, pause or shutdown.".into()))?;
            store::set_on_close(machines, id, action).map_err(fail)?;
        }
        "pause-on-sleep" => store::set_pause_on_sleep(machines, id, parse_bool(value, key)?).map_err(fail)?,
        "lens-events" => store::set_lens_events(machines, id, parse_bool(value, key)?).map_err(fail)?,
        "idle-action" => {
            let action = store::IdleAction::parse(value).map_err(Problem::Usage)?;
            store::set_idle_action(machines, id, action).map_err(fail)?;
        }
        "idle-minutes" => {
            let minutes: u32 = value.parse().map_err(|_| {
                Problem::Usage(format!(
                    "idle-minutes expects a whole number from {} to {}.",
                    store::MIN_IDLE_MINUTES,
                    store::MAX_IDLE_MINUTES
                ))
            })?;
            store::set_idle_minutes(machines, id, minutes).map_err(fail)?;
        }
        "travel-mode" | "battery-mode" => {
            store::set_travel_mode(machines, id, parse_bool(value, key)?).map_err(fail)?;
        }
        "travel-idle-minutes" => {
            let minutes: u32 = value.parse().map_err(|_| {
                Problem::Usage(format!(
                    "travel-idle-minutes expects a whole number from {} to {}.",
                    store::MIN_IDLE_MINUTES,
                    store::MAX_IDLE_MINUTES
                ))
            })?;
            store::set_travel_idle_minutes(machines, id, minutes).map_err(fail)?;
        }
        "allow-mcp" => store::set_allow_mcp(machines, id, parse_bool(value, key)?).map_err(fail)?,
        "allow-mcp-exec" => store::set_allow_mcp_exec(machines, id, parse_bool(value, key)?).map_err(fail)?,
        "allow-mcp-admin" => {
            store::set_allow_mcp_admin(machines, id, parse_bool(value, key)?).map_err(fail)?
        }
        "mcp-cp-max-mib" => {
            store::set_mcp_cp_max_mib(machines, id, parse_mcp_cp_max_mib(value)?).map_err(fail)?
        }
        "auto-snapshot" => auto_snapshot::set_enabled(machines, id, parse_bool(value, key)?).map_err(fail)?,
        "throwaway" => throwaway::set_enabled(machines, id, parse_bool(value, key)?).map_err(fail)?,
        "share" => {
            let folder = if value == "none" { None } else { Some(value) };
            store::set_shared_folder(machines, id, folder, machine.shared_folder_read_only).map_err(fail)?;
        }
        "share-virtiofs" => {
            store::set_share_virtiofs(machines, id, parse_bool(value, key)?).map_err(fail)?;
        }
        "share-project-files" => {
            store::set_share_project_files(machines, machine, parse_bool(value, key)?).map_err(fail)?;
        }
        "share-cache-ms" => {
            let ms = value.parse::<u32>().map_err(|_| {
                Problem::Usage(format!(
                    "Setting `{key}` expects a whole number from 0 to {}.",
                    store::MAX_VIRTIOFS_CACHE_MS
                ))
            })?;
            store::set_share_cache_ms(machines, machine, ms).map_err(fail)?;
        }
        "vmm" => {
            let pref = crate::vmm::VmmPreference::parse(value)
                .ok_or_else(|| Problem::Usage("vmm expects auto or guesthouse-vmm.".into()))?;
            refuse_unless_stopped(machines, machine).map_err(fail)?;
            store::set_vmm(machines, id, pref).map_err(fail)?;
        }
        "tso" => {
            let choice = if value.eq_ignore_ascii_case("auto") {
                None
            } else {
                let on = parse_bool(value, key);
                Some(on.map_err(|_| Problem::Usage("tso expects on, off, or auto.".into()))?)
            };
            store::set_tso(machines, id, choice).map_err(fail)?;
        }
        "nested" => {
            let choice = if value.eq_ignore_ascii_case("default") {
                None
            } else {
                let on = parse_bool(value, key);
                Some(on.map_err(|_| Problem::Usage("nested expects on, off, or default.".into()))?)
            };
            store::set_nested(machines, id, choice).map_err(fail)?;
        }
        "system-disk-virtio" => {
            store::set_system_disk_virtio(machines, id, parse_bool(value, key)?).map_err(fail)?;
        }
        "share-read-only" => {
            let ro = parse_bool(value, key)?;
            store::set_share_read_only(machines, machine, ro).map_err(fail)?;
        }
        "tpm" => {
            security::set_security(machines, id, parse_bool(value, key)?, machine.secure_boot)
                .map_err(fail)?;
        }
        "secure-boot" => {
            security::set_security(machines, id, machine.tpm, parse_bool(value, key)?).map_err(fail)?;
        }
        "remote-desktop" => {
            let msg = guest_manage::set_remote_access(machines, id, Some(parse_bool(value, key)?), None)
                .map_err(fail)?;
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": machine.name,
                    "setting": key,
                    "value": value,
                    "note": non_empty(&msg),
                }));
            }
            writeln!(out.stdout(), "{msg}")?;
            return Ok(());
        }
        "ssh" => {
            let msg = guest_manage::set_remote_access(machines, id, None, Some(parse_bool(value, key)?))
                .map_err(fail)?;
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": machine.name,
                    "setting": key,
                    "value": value,
                    "note": non_empty(&msg),
                }));
            }
            writeln!(out.stdout(), "{msg}")?;
            return Ok(());
        }
        other => return Err(Problem::Usage(format!("Unknown setting `{other}`."))),
    }
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "setting": key,
            "value": value,
            "note": note,
        }));
    }
    writeln!(out.stdout(), "Updated `{key}` for {}.", machine.name)?;
    Ok(())
}

pub(super) fn forward(
    machines: &Path,
    machine: &Machine,
    action: &ForwardAction,
    out: &mut Output<'_>,
) -> Result<(), Problem> {
    let host_name = crate::local_dns::machine_hostname(&machine.name);
    match action {
        ForwardAction::List => {
            let auto = network::list_auto_forwards(machines, &machine.id);
            if out.is_json() {
                let saved: Vec<Value> = machine
                    .network
                    .forwards
                    .iter()
                    .map(|f| json!({ "protocol": f.protocol.name(), "host": f.host, "guest": f.guest, "auto": false }))
                    .collect();
                let auto_items: Vec<Value> = auto
                    .iter()
                    .map(|f| json!({ "protocol": f.protocol.name(), "host": f.host, "guest": f.guest, "auto": true }))
                    .collect();
                let mut all = saved;
                all.extend(auto_items);
                return out.write_json(&json!({ "id": machine.id, "name": machine.name, "forwards": all }));
            }
            if machine.network.forwards.is_empty() && auto.is_empty() {
                writeln!(out.stdout(), "No port forwards configured for {}.", machine.name)?;
                return Ok(());
            }
            for fwd in &machine.network.forwards {
                writeln!(
                    out.stdout(),
                    "{} 127.0.0.1:{} ({}:{}) -> {}",
                    fwd.protocol.name(),
                    fwd.host,
                    host_name,
                    fwd.host,
                    fwd.guest
                )?;
            }
            for fwd in &auto {
                writeln!(
                    out.stdout(),
                    "{} 127.0.0.1:{} ({}:{}) -> {} [auto]",
                    fwd.protocol.name(),
                    fwd.host,
                    host_name,
                    fwd.host,
                    fwd.guest
                )?;
            }
        }
        ForwardAction::Auto => {
            let synced = network::sync_guest_auto_forwards(machines, &machine.id).map_err(fail)?;
            if out.is_json() {
                let items: Vec<Value> = synced
                    .iter()
                    .map(|f| json!({ "protocol": f.protocol.name(), "host": f.host, "guest": f.guest }))
                    .collect();
                return out.write_json(
                    &json!({ "id": machine.id, "name": machine.name, "action": "auto", "forwards": items }),
                );
            }
            if synced.is_empty() {
                writeln!(out.stdout(), "No additional listening guest ports found for {}.", machine.name)?;
            } else {
                for fwd in &synced {
                    writeln!(
                        out.stdout(),
                        "Auto-forwarded {} 127.0.0.1:{} ({}:{}) -> {}",
                        fwd.protocol.name(),
                        fwd.host,
                        host_name,
                        fwd.host,
                        fwd.guest
                    )?;
                }
            }
        }
        ForwardAction::Add { protocol, host, guest } => {
            let rule = PortForward { protocol: *protocol, host: *host, guest: *guest };
            network::add_forward(machines, &machine.id, rule).map_err(|errs| fail(errs.join("\n")))?;
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": machine.name,
                    "action": "add",
                    "protocol": protocol.name(),
                    "host": host,
                    "guest": guest,
                }));
            }
            writeln!(
                out.stdout(),
                "Added {} port forward 127.0.0.1:{host} ({host_name}:{host}) -> {guest}.",
                protocol.name()
            )?;
        }
        ForwardAction::Remove { protocol, host, guest } => {
            let rule = PortForward { protocol: *protocol, host: *host, guest: *guest };
            network::remove_forward(machines, &machine.id, rule).map_err(|errs| fail(errs.join("\n")))?;
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": machine.name,
                    "action": "remove",
                    "protocol": protocol.name(),
                    "host": host,
                    "guest": guest,
                }));
            }
            writeln!(out.stdout(), "Removed {} port forward {host} -> {guest}.", protocol.name())?;
        }
    }
    Ok(())
}

pub(super) fn disk(
    machines: &Path,
    machine: &Machine,
    action: &DiskAction,
    out: &mut Output<'_>,
) -> Result<(), Problem> {
    let id = &machine.id;
    match action {
        DiskAction::List => {
            if out.is_json() {
                let extras: Vec<Value> = machine
                    .extra_disks
                    .iter()
                    .enumerate()
                    .map(|(idx, extra)| {
                        json!({
                            "index": idx + 1,
                            "path": extra.path,
                            "read_only": extra.read_only,
                            "label": extra.label,
                            "controller": extra.controller.name(),
                        })
                    })
                    .collect();
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": machine.name,
                    "main_disk": machine.disk,
                    "disks": extras,
                }));
            }
            writeln!(out.stdout(), "Main disk: {}", machine.disk)?;
            if machine.extra_disks.is_empty() {
                writeln!(out.stdout(), "No extra disks attached.")?;
            } else {
                for (idx, extra) in machine.extra_disks.iter().enumerate() {
                    let ro = if extra.read_only { " (read-only)" } else { "" };
                    let lbl = extra.label.as_deref().map(|l| format!(" [{l}]")).unwrap_or_default();
                    writeln!(
                        out.stdout(),
                        "  {}. {}{ro}{lbl} ({})",
                        idx + 1,
                        extra.path,
                        extra.controller.name()
                    )?;
                }
            }
        }
        DiskAction::Controller { index, controller } => {
            extra_disks::set_controller(machines, machine, *index, *controller).map_err(fail)?;
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": machine.name,
                    "action": "controller",
                    "index": index + 1,
                    "controller": controller.name(),
                }));
            }
            writeln!(
                out.stdout(),
                "Extra disk #{} will use {} on next start.",
                index + 1,
                controller.name()
            )?;
        }
        DiskAction::Add { size_gb, folder, label } => {
            let created = extra_disks::create_disk(
                machines,
                id,
                *size_gb,
                folder.as_deref().map(Path::new),
                label.as_deref(),
            )
            .map_err(fail)?;
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": machine.name,
                    "action": "add",
                    "path": created.path,
                    "size_gib": size_gb,
                }));
            }
            writeln!(out.stdout(), "Created and attached extra disk: {}", created.path)?;
        }
        DiskAction::Attach { path, read_only, label } => {
            let attached =
                extra_disks::attach_disk(machines, id, Path::new(path), *read_only, label.as_deref())
                    .map_err(fail)?;
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": machine.name,
                    "action": "attach",
                    "path": attached.path,
                    "read_only": read_only,
                }));
            }
            writeln!(out.stdout(), "Attached extra disk: {}", attached.path)?;
        }
        DiskAction::Grow { size_gb } => {
            let bytes = create::grow_disk(machines, id, *size_gb).map_err(fail)?;
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": machine.name,
                    "action": "grow",
                    "path": machine.disk,
                    "size_gib": size_gb,
                    "bytes": bytes,
                }));
            }
            writeln!(out.stdout(), "Grew main disk to {} GiB ({bytes} bytes).", size_gb)?;
        }
        DiskAction::Remove { index, delete_file } => {
            extra_disks::detach_disk(machines, id, *index, *delete_file).map_err(fail)?;
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": machine.name,
                    "action": "remove",
                    "index": index + 1,
                    "deleted": delete_file,
                }));
            }
            writeln!(out.stdout(), "Removed extra disk #{}.", index + 1)?;
        }
    }
    Ok(())
}

pub(super) fn list_recipes(machines: &Path, out: &mut Output<'_>) -> Result<(), Problem> {
    let listing = crate::recipes::list_all(machines);
    if out.is_json() {
        let recipes: Vec<Value> = listing
            .entries
            .iter()
            .map(|entry| {
                json!({
                    "key": entry.key,
                    "name": entry.recipe.name,
                    "description": entry.recipe.description,
                    "guest": entry.recipe.guest.name().to_ascii_lowercase(),
                    "source": format!("{:?}", entry.source).to_ascii_lowercase(),
                    "file": entry.file.display().to_string(),
                    "lean": entry.recipe.lean,
                    "scan_exclusions": entry.recipe.scan_exclusions,
                })
            })
            .collect();
        return out.write_json(&json!({ "recipes": recipes, "problems": listing.problems }));
    }
    if listing.entries.is_empty() {
        writeln!(out.stdout(), "No recipes found.")?;
    } else {
        for entry in &listing.entries {
            writeln!(
                out.stdout(),
                "{:<24} {:<10} {:<16} {}",
                entry.key,
                entry.recipe.guest.name(),
                entry.recipe.name,
                entry.recipe.description
            )?;
        }
    }
    for problem in &listing.problems {
        writeln!(out.stdout(), "Skipped {problem}")?;
    }
    Ok(())
}

pub(super) fn run_recipe(machines: &Path, machine: &Machine, out: &mut Output<'_>) -> Result<(), Problem> {
    let outcome = crate::recipes::run_for_machine(machines, machine).map_err(fail)?;
    match outcome {
        crate::recipes::Outcome::Done => {
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": machine.name,
                    "ran": true,
                    "waited": true,
                }));
            }
            writeln!(out.stdout(), "Recipe finished for {}.", machine.name)?;
            Ok(())
        }
        crate::recipes::Outcome::Pending => {
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": machine.name,
                    "ran": false,
                    "waited": true,
                }));
            }
            writeln!(out.stdout(), "Recipe for {} is still pending.", machine.name)?;
            Ok(())
        }
        crate::recipes::Outcome::Failed { step, why } => {
            Err(fail(format!("Recipe failed at \"{step}\": {why}")))
        }
    }
}

pub(super) fn new_machine(
    machines: &Path,
    name: &str,
    opts: &NewOptions,
    out: &mut Output<'_>,
) -> Result<(), Problem> {
    if opts.disk_path.is_none() && opts.iso.is_some() {
        return Err(fail(
            "Creating a fresh OS install from --iso requires the Guesthouse app; pass --disk-image, --code, and --vars to register an existing image from the CLI.",
        ));
    }
    let disk = opts
        .disk_path
        .as_deref()
        .map(PathBuf::from)
        .ok_or_else(|| Problem::Usage("Missing --disk-image PATH.".into()))?;
    let code = opts
        .code
        .as_deref()
        .map(PathBuf::from)
        .ok_or_else(|| Problem::Usage("Missing --code PATH (edk2-aarch64-code.fd).".into()))?;
    let vars = opts
        .vars
        .as_deref()
        .map(PathBuf::from)
        .ok_or_else(|| Problem::Usage("Missing --vars PATH (edk2-arm-vars.fd).".into()))?;

    let (host_cores, host_memory_mb) = host_cpu_and_memory_mb();
    let kind = opts.kind.as_deref().unwrap_or("linux");
    let recipe_entry = match opts.set_up_for.as_deref() {
        Some(wanted) => {
            let guest = crate::recipes::recipe_guest_for_kind(kind)
                .ok_or_else(|| fail(format!("Recipes are not supported for kind `{kind}`.")))?;
            let entry = crate::recipes::find_for_guest(machines, guest, wanted).map_err(fail)?;
            if entry.source == crate::recipes::Source::Yours && !opts.yes {
                writeln!(
                    out.progress(),
                    "{}",
                    crate::recipes::what_it_will_run(
                        &entry.recipe,
                        entry.source,
                        &entry.file.display().to_string()
                    )
                )?;
                let message = "Pass --yes to confirm creating a machine with your own recipe.";
                if out.is_json() {
                    let mut fields = Map::new();
                    fields.insert("recipe".into(), json!(entry.key));
                    return out.confirm(fields, message.into());
                }
                return Err(Problem::Usage(message.into()));
            }
            Some(entry)
        }
        None => None,
    };

    let mut notes = Vec::new();
    let (default_cores, default_mem_mb) = if let Some(entry) = &recipe_entry {
        let is_win = kind == crate::launch::WINDOWS;
        let max_ram = ((host_memory_mb / 1024).saturating_sub(2) as u32).max(2);
        let fitted = crate::recipes::fit(
            &entry.recipe.settings,
            crate::recipes::Usual {
                cores: host_cores.clamp(1, 4),
                ram_gib: if is_win { 8 } else { 4 },
                disk_gib: if is_win { 64 } else { 32 },
            },
            crate::recipes::Limits {
                least_cores: if is_win { 2 } else { 1 },
                most_cores: host_cores.max(2),
                least_ram_gib: if is_win { 4 } else { 2 },
                most_ram_gib: max_ram,
                least_disk_gib: if is_win { 64 } else { 16 },
                most_disk_gib: 1024,
                most_vram_gib: 0,
            },
        );
        for note in &fitted.notes {
            notes.push(note.clone());
            writeln!(out.progress(), "{note}")?;
        }
        (fitted.cores, u64::from(fitted.ram_gib) * 1024)
    } else {
        (host_cores.clamp(1, 4), 4096)
    };

    let cores = opts.cores.unwrap_or(default_cores);
    let memory_mb = opts.memory_mb.unwrap_or(default_mem_mb);
    let req = create::NewMachine {
        name: name.to_owned(),
        cores,
        memory_mb,
        disk,
        firmware_code: code,
        firmware_vars: vars,
        disk_folder: opts.disk_folder.as_deref().map(PathBuf::from),
        host_memory_mb,
        host_cores,
    };
    let id = create::create(machines, &req).map_err(|errs| fail(errs.join("\n")))?;
    if let Some(kind) = &opts.kind
        && (kind == "windows" || kind == "linux")
    {
        let _ = store::update_settings_json(machines, &id, |json| {
            json["kind"] = serde_json::Value::String(kind.clone());
            Ok(())
        });
    }
    if opts.remote_desktop.is_some() || opts.ssh.is_some() {
        let _ = guest_manage::set_remote_access(machines, &id, opts.remote_desktop, opts.ssh);
    }
    let folder = machines.join(&id);
    let lean_on = opts.lean.unwrap_or_else(|| recipe_entry.as_ref().is_some_and(|e| e.recipe.lean));
    if lean_on {
        let _ = crate::lean::write_lean(&folder, true);
    }
    if let Some(entry) = &recipe_entry {
        crate::recipes::record_entry(&folder, entry).map_err(fail)?;
        if opts.skip_scanning == Some(true)
            && kind == crate::launch::WINDOWS
            && !entry.recipe.scan_exclusions.is_empty()
        {
            let _ = crate::scan_exclusions::write_exclusions(&folder, &entry.recipe.scan_exclusions);
        }
    }
    let _ = fs::metadata(folder.join(MACHINE_FILE));
    if out.is_json() {
        return out.write_json(&json!({
            "id": id,
            "name": name,
            "kind": kind,
            "folder": folder.display().to_string(),
            "disk_folder": opts.disk_folder,
            "cores": cores,
            "ram_gib": memory_mb / 1024,
            "remote_desktop": opts.remote_desktop,
            "ssh": opts.ssh,
            "lean": lean_on,
            "recipe": recipe_entry.as_ref().map(|e| &e.key),
            "notes": notes,
        }));
    }
    writeln!(out.stdout(), "Created machine `{name}` (id: {id}).")?;
    writeln!(out.stdout(), "Start it with: guesthouse-vm start {name}")?;
    Ok(())
}
