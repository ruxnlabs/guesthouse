//! `show`: prints a machine's settings as aligned text lines or structured JSON.

use super::change::{
    ALLOW_MCP_ADMIN, ALLOW_MCP_EXEC, MCP_CP_MAX_MIB, NETVSP, PROFILE, START_SNAPSHOTS, STREAM_CLOCKS,
    VIRTIO_DISK, has_sound, must_be_off, net_card, switch,
};
use super::json_out::{Output, non_empty};
use super::{backend, drive, kind_word, mcp_folder};
use crate::context::Context;
use crate::display::{Driver, DriverPackage, read_state};
use crate::failure::Result;
use crate::gpu_identity::{Shown, maker_name, read_state as read_identity};
use crate::gpu_maker::GpuMaker;
use crate::host_drives::system_drive::system_drive_problems;
use crate::machine::{Kind, Machine};
use crate::made_for_native::is_made_for_native;
use crate::network::{Forward, Mode};
use crate::profile;
use crate::remote_access::{Service, read_access};
use crate::tasks::{State, status};
use serde_json::{Map, Value, json};
use std::fmt::Display;
use std::io::Write;

pub(super) fn line(out: &mut dyn Write, key: &str, value: &dyn Display) -> Result<()> {
    Ok(writeln!(out, "{key:<9} {value}")?)
}

/// The display driver as the settings page says it, in a few words. Going back to a snapshot puts
/// back what its disk had, so this is how to check one from a terminal.
fn driver_text(context: &Context, machine: &Machine) -> String {
    let state = read_state(context, machine);
    match state.driver {
        Driver::Installed if state.restart_owed => "in Windows, from its next restart".to_owned(),
        Driver::Installed => "in Windows".to_owned(),
        Driver::Failed if state.reason.is_empty() => "taken out, as it failed".to_owned(),
        Driver::Failed => format!("taken out, as it failed: {}", state.reason),
        Driver::Absent if machine.starts_from_drive() => "none seen in the drive's Windows yet".to_owned(),
        Driver::Absent if DriverPackage::find(context).is_some() => "goes in at the next start".to_owned(),
        Driver::Absent => "none in this build".to_owned(),
    }
}

/// The vendor and device number the next start shows Windows, and whose they are.
fn vendor_text(context: &Context, machine: &Machine) -> String {
    let identity = read_identity(context, machine);
    let shown = identity.shown.identity(machine);
    let whose = match identity.shown {
        Shown::Microsoft => "Microsoft's".to_owned(),
        Shown::Maker => format!("{}'s", maker_name(machine)),
    };
    let restart = if identity.restarts_windows() { ", and Windows restarts once on it" } else { "" };
    format!("{:04x}:{:04x}, {whose}{restart}", shown.vendor, shown.device)
}

pub(super) fn show(context: &Context, machine: &Machine, out: &mut Output<'_>) -> Result<()> {
    if out.is_json() {
        let value = show_json(context, machine)?;
        return out.write_json(&value);
    }
    let mut text = out.plain();
    show_text(context, machine, &mut text)
}

fn show_text(context: &Context, machine: &Machine, out: &mut dyn Write) -> Result<()> {
    line(out, "name", &machine.name)?;
    line(out, "id", &machine.id)?;
    line(out, "folder", &machine.folder(context).display())?;
    if machine.entire_cpu() {
        let cores = format!("follow this PC (Use the entire CPU is on; {} when it is off)", machine.cores);
        line(out, "cores", &cores)?;
    } else {
        line(out, "cores", &machine.cores)?;
    }
    line(out, "ram", &machine.ram_label())?;
    if machine.uses_startup_ram() {
        line(out, "ram-manual", &format!("{} GiB", machine.ram_gib))?;
        if let Some((slot, qemu)) = crate::processes::running_machine(context, machine) {
            if let Some(gib) = qemu.boot_ram_gib() {
                line(out, "ram-this-run", &format!("{gib} GiB"))?;
            }
            if let Some(mib) = qemu.ram_grant_mib(context, slot) {
                line(out, "ram-current", &format!("{mib} MiB"))?;
            }
        } else if must_be_off(context, machine).is_ok()
            && let Ok(plan) = crate::startup_ram::budget(context, machine)
        {
            line(out, "ram-start-now", &format!("{} GiB", plan.initial_gib))?;
            line(out, "ram-start-limit", &format!("{} GiB", plan.capacity_gib))?;
            line(out, "ram-ceiling", &format!("{} GiB", plan.ceiling_gib))?;
        }
    }
    let then = if is_made_for_native(context, machine) { ", and native once it is installed" } else { "" };
    line(out, backend::SETTING, &format!("{}{then}", machine.vmm_backend.as_str()))?;
    line(out, "disk-format", &crate::disk_image::format::DiskFormat::of_main(machine).word())?;
    if let Some(old) = crate::old_disk::old_disk(context, machine) {
        line(out, "old-disk", &old.kept.disk)?;
    }
    let has = profile::matching(machine, &profile::pc(context, machine));
    line(out, PROFILE, &has.map_or("custom".to_owned(), |which| which.name().to_lowercase()))?;
    if crate::auto_snapshot::offers_start_snapshots(machine) {
        let kept = match machine.start_snapshots {
            _ if machine.throwaway => "none, as it's a throwaway".to_owned(),
            _ if machine.starts_from_drive() => drive::NOT_USED.to_owned(),
            0 => "off".to_owned(),
            1 => "before every start, keeping the last one".to_owned(),
            kept => format!("before every start, keeping the last {kept}"),
        };
        line(out, START_SNAPSHOTS, &kept)?;
    }
    if machine.macos() && crate::macos_part::supports_display_modes(&context.paths) {
        line(out, "screen", &machine.screen)?;
        line(out, "refresh", &format!("{} Hz", machine.screen_refresh_hz()))?;
    }
    drive::show(context, machine, out)?;
    if machine.kind == Kind::Windows {
        let done_to_windows = |value: &str| {
            if machine.starts_from_drive() { drive::NOT_USED.to_owned() } else { value.to_owned() }
        };
        let cap =
            if machine.vram_gib == 0 { "no cap".to_owned() } else { format!("{} GiB", machine.vram_gib) };
        line(out, "vram", &cap)?;
        line(out, "screen", &machine.screen)?;
        line(out, "refresh", &format!("{} Hz", machine.refresh_hz))?;
        line(out, "sound", &switch(machine.sound))?;
        line(out, "microphone", &switch(machine.sound && machine.microphone))?;
        line(out, "window-speed", &done_to_windows(switch(machine.window_speed())))?;
        let auto =
            if machine.throwaway { "none, as it's a throwaway" } else { switch(machine.auto_snapshot_on()) };
        line(out, "auto-snapshot", &done_to_windows(auto))?;
        let disk = match (machine.virtio_disk, crate::actions::virtio_disk_is_leaving(context, machine)) {
            (true, true) => "on, and off from its next start",
            (on, _) => switch(on),
        };
        line(out, VIRTIO_DISK, &done_to_windows(disk))?;
        if machine.netvsp {
            let value = if machine.virtio_net {
                "on (only for a Windows without the virtio network driver)"
            } else {
                "on"
            };
            line(out, NETVSP, &value)?;
        }
        if machine.windows_maker() == Some(GpuMaker::Nvidia) {
            line(out, "dlss", &done_to_windows(switch(machine.nvapi_wrapper())))?;
            line(out, STREAM_CLOCKS, &switch(machine.stream_clocks()))?;
        }
        if machine.has_gpu() {
            line(out, "display-driver", &driver_text(context, machine))?;
            line(out, "vendor-id", &done_to_windows(&vendor_text(context, machine)))?;
        }
        let access = read_access(context, machine);
        for service in Service::ALL {
            line(out, service.key(), &done_to_windows(access.get(service).map_or("not set", switch)))?;
        }
        let app_windows = switch(crate::app_windows::is_on(context, machine));
        line(out, crate::app_windows::SETTING, &done_to_windows(app_windows))?;
        let remote_view = switch(crate::remote_view::allowed(context, machine));
        line(out, crate::remote_view::SETTING, &done_to_windows(remote_view))?;
        let lean = match crate::lean::state_text(context, machine) {
            _ if !crate::lean::is_lean(context, machine) => "off".to_owned(),
            Some(done) => format!("on. {done}"),
            None => "on".to_owned(),
        };
        line(out, "lean", &done_to_windows(&lean))?;
        line(out, "defender", &done_to_windows(&crate::scan_exclusions::show_text(context, machine)))?;
    } else if has_sound(machine) {
        line(out, "sound", &switch(machine.sound))?;
    }
    line(out, "start-unjailed", &switch(machine.start_without_jail))?;
    line(out, "allow-mcp", &switch(machine.allow_mcp))?;
    line(out, ALLOW_MCP_EXEC, &switch(machine.allow_mcp_exec))?;
    line(out, ALLOW_MCP_ADMIN, &switch(machine.allow_mcp_admin))?;
    let by_default = if machine.mcp_cp_max_mib.is_none() { " (default)" } else { "" };
    line(out, MCP_CP_MAX_MIB, &format!("{} MiB{by_default}", machine.effective_mcp_cp_max_mib()))?;
    line(out, "mcp-folders", &mcp_folder::summary(machine))?;
    let pause_settings = crate::pause::read_settings(context, machine);
    line(out, "on-close", &pause_settings.on_close.name())?;
    line(out, "pause-on-sleep", &switch(pause_settings.pause_on_sleep))?;
    line(out, "idle-action", &pause_settings.idle_action.name())?;
    line(out, "idle-minutes", &pause_settings.idle_minutes)?;
    line(out, "throwaway", &switch(machine.throwaway))?;
    if machine.kind == Kind::Plain {
        net_card::show_plain(context, machine, out)?;
    }
    if machine.kind != Kind::Linux {
        line(out, "network", &machine.network_mode.name())?;
        if machine.network_mode == Mode::Nat {
            if crate::vmm_backend::runs_native(machine) {
                line(
                    out,
                    "passt",
                    &format!("{} (QEMU setting; native uses its network helper)", switch(machine.passt)),
                )?;
            } else {
                line(out, "passt", &switch(machine.passt))?;
            }
            let through = if machine.only_through.is_empty() { "off" } else { &machine.only_through };
            line(out, "only-through", &through)?;
            let dns = if machine.dns.is_empty() { "auto" } else { &machine.dns };
            line(out, "dns", &dns)?;
        }
        if machine.network_mode == Mode::Bridged {
            line(out, "bridge", &machine.bridge)?;
        }
        let share = if machine.share.is_empty() { "none" } else { &machine.share };
        line(out, "share", &share)?;
        if !machine.share.is_empty() {
            line(out, "share-read-only", &switch(machine.share_read_only))?;
            if machine.kind != Kind::Windows {
                let key = crate::agent::share_key(context, machine)?;
                line(out, "share-address", &crate::agent::share_address(&key))?;
            }
        }
        let forwards: Vec<String> = machine.forwards.iter().map(Forward::text).collect();
        line(out, "forwards", &if forwards.is_empty() { "none".to_owned() } else { forwards.join(", ") })?;
    }
    if !machine.iso.is_empty() {
        line(out, "iso", &machine.iso)?;
    }
    if !machine.extra_disks.is_empty() {
        let paths: Vec<&str> = machine.extra_disks.iter().map(|disk| disk.path.as_str()).collect();
        line(out, "extra-disks", &paths.join(":"))?;
    }
    if !machine.pci_devices.is_empty() {
        line(out, "pci", &machine.pci_devices.join(", "))?;
    }
    if !machine.backing_files.is_empty() {
        let files: Vec<&str> = machine.backing_files.iter().map(|file| file.path.as_str()).collect();
        line(out, "backing-files", &files.join(":"))?;
    }
    if let Some(recipe) = crate::recipe::summary(context, machine) {
        line(out, "recipe", &recipe)?;
    }
    if machine.installing {
        writeln!(out, "Its install has not finished.")?;
    }
    if let Some(note) = crate::token_change::refused_note(context, machine) {
        writeln!(out, "{note}")?;
    }
    net_card::show_refused_note(context, machine, out)?;
    Ok(())
}

fn show_json(context: &Context, machine: &Machine) -> Result<Value> {
    let mut map = Map::new();
    let put = |map: &mut Map<String, Value>, key: &str, value: Value| {
        map.insert(key.to_owned(), value);
    };
    put(&mut map, "id", json!(machine.id));
    put(&mut map, "name", json!(machine.name));
    put(&mut map, "kind", json!(kind_word(machine.kind)));
    put(&mut map, "folder", json!(machine.folder(context).display().to_string()));
    put(&mut map, "cores", json!(machine.cores));
    put(&mut map, "entire_cpu", json!(machine.entire_cpu()));
    put(&mut map, "ram_gib", json!(machine.ram_gib));
    put(&mut map, "automatic_ram", json!(machine.uses_startup_ram()));
    put(&mut map, "ram_label", json!(machine.ram_label()));
    if machine.uses_startup_ram() {
        if let Some((slot, qemu)) = crate::processes::running_machine(context, machine) {
            put(&mut map, "ram_this_run_gib", json!(qemu.boot_ram_gib()));
            put(&mut map, "ram_current_mib", json!(qemu.ram_grant_mib(context, slot)));
        } else if must_be_off(context, machine).is_ok()
            && let Ok(plan) = crate::startup_ram::budget(context, machine)
        {
            put(&mut map, "ram_start_now_gib", json!(plan.initial_gib));
            put(&mut map, "ram_start_limit_gib", json!(plan.capacity_gib));
            put(&mut map, "ram_ceiling_gib", json!(plan.ceiling_gib));
        }
    }
    put(&mut map, "backend", json!(machine.vmm_backend.as_str()));
    put(&mut map, "made_for_native", json!(is_made_for_native(context, machine)));
    put(&mut map, "old_disk", json!(crate::old_disk::old_disk(context, machine).map(|old| old.kept.disk)));
    let matching = profile::matching(machine, &profile::pc(context, machine));
    put(&mut map, "profile", json!(matching.map_or("custom".to_owned(), |p| p.name().to_lowercase())));
    if crate::auto_snapshot::offers_start_snapshots(machine) {
        put(&mut map, "start_snapshots", json!(machine.start_snapshots));
    }
    if machine.macos() && crate::macos_part::supports_display_modes(&context.paths) {
        put(&mut map, "screen", json!(machine.screen));
        put(&mut map, "refresh_hz", json!(machine.screen_refresh_hz()));
    }
    if let Some(system) = &machine.system_drive {
        let problems =
            (status(context, machine).state == State::Off).then(|| system_drive_problems(context, machine));
        put(
            &mut map,
            "system_drive",
            json!({"id": system.id, "title": system.drive().title(), "problems": problems}),
        );
    } else {
        put(&mut map, "system_drive", Value::Null);
    }
    if machine.kind == Kind::Windows {
        let from_drive = machine.starts_from_drive();
        put(&mut map, "vram_gib", json!(machine.vram_gib));
        put(&mut map, "screen", json!(machine.screen));
        put(&mut map, "refresh_hz", json!(machine.refresh_hz));
        put(&mut map, "sound", json!(machine.sound));
        put(&mut map, "microphone", json!(machine.sound && machine.microphone));
        put(&mut map, "window_speed", json!((!from_drive).then(|| machine.window_speed())));
        put(
            &mut map,
            "auto_snapshot",
            json!((!from_drive && !machine.throwaway).then(|| machine.auto_snapshot_on())),
        );
        put(&mut map, "virtio_disk", json!((!from_drive).then_some(machine.virtio_disk)));
        put(
            &mut map,
            "virtio_disk_leaving",
            json!((!from_drive).then(|| crate::actions::virtio_disk_is_leaving(context, machine))),
        );
        put(&mut map, "netvsp", json!(machine.netvsp));
        if machine.windows_maker() == Some(GpuMaker::Nvidia) {
            put(&mut map, "dlss", json!((!from_drive).then(|| machine.nvapi_wrapper())));
            put(&mut map, "stream_clocks", json!(machine.stream_clocks()));
        }
        if machine.has_gpu() {
            put(&mut map, "display_driver", json!(driver_text(context, machine)));
            put(&mut map, "vendor_id", json!((!from_drive).then(|| vendor_text(context, machine))));
        }
        let access = read_access(context, machine);
        put(
            &mut map,
            "remote_desktop",
            json!(if from_drive { None } else { access.get(Service::RemoteDesktop) }),
        );
        put(&mut map, "ssh", json!(if from_drive { None } else { access.get(Service::Ssh) }));
        put(
            &mut map,
            "app_windows",
            json!((!from_drive).then(|| crate::app_windows::is_on(context, machine))),
        );
        put(
            &mut map,
            "remote_view",
            json!((!from_drive).then(|| crate::remote_view::allowed(context, machine))),
        );
        let lean = crate::lean::is_lean(context, machine);
        put(&mut map, "lean", json!((!from_drive).then_some(lean)));
        put(
            &mut map,
            "lean_detail",
            json!(if !from_drive && lean { crate::lean::state_text(context, machine) } else { None }),
        );
        put(
            &mut map,
            "defender",
            json!((!from_drive).then(|| crate::scan_exclusions::show_text(context, machine))),
        );
    } else if has_sound(machine) {
        put(&mut map, "sound", json!(machine.sound));
    }
    put(&mut map, "start_unjailed", json!(machine.start_without_jail));
    put(&mut map, "allow_mcp", json!(machine.allow_mcp));
    put(&mut map, "allow_mcp_exec", json!(machine.allow_mcp_exec));
    put(&mut map, "allow_mcp_admin", json!(machine.allow_mcp_admin));
    put(&mut map, "mcp_cp_max_mib", json!(machine.effective_mcp_cp_max_mib()));
    put(&mut map, "mcp_cp_max_mib_is_default", json!(machine.mcp_cp_max_mib.is_none()));
    put(&mut map, "mcp_folders", mcp_folder::with_paths(machine));
    let pause_settings = crate::pause::read_settings(context, machine);
    put(&mut map, "on_close", json!(pause_settings.on_close.name()));
    put(&mut map, "pause_on_sleep", json!(pause_settings.pause_on_sleep));
    put(&mut map, "idle_action", json!(pause_settings.idle_action.name()));
    put(&mut map, "idle_minutes", json!(pause_settings.idle_minutes));
    put(&mut map, "throwaway", json!(machine.throwaway));
    put(&mut map, "lease", json!(crate::lease::of(context, machine)?));
    if machine.kind == Kind::Plain {
        put(&mut map, "virtio_net", json!(machine.virtio_net));
        put(&mut map, "netvsp", json!(machine.netvsp));
    }
    if machine.kind != Kind::Linux {
        put(&mut map, "network", json!(machine.network_mode));
        if machine.network_mode == Mode::Nat {
            put(&mut map, "passt", json!(machine.passt));
            put(&mut map, "only_through", json!(non_empty(&machine.only_through)));
            put(&mut map, "dns", json!(non_empty(&machine.dns)));
        }
        if machine.network_mode == Mode::Bridged {
            put(&mut map, "bridge", json!(machine.bridge));
        }
        put(&mut map, "share", json!(non_empty(&machine.share)));
        if !machine.share.is_empty() {
            put(&mut map, "share_read_only", json!(machine.share_read_only));
            if machine.kind != Kind::Windows {
                let key = crate::agent::share_key(context, machine)?;
                put(&mut map, "share_address", json!(crate::agent::share_address(&key)));
            }
        }
        let forwards: Vec<Value> = machine
            .forwards
            .iter()
            .map(|fwd| json!({"protocol": fwd.protocol, "host": fwd.host, "guest": fwd.guest}))
            .collect();
        put(&mut map, "forwards", Value::Array(forwards));
    }
    put(&mut map, "iso", json!(non_empty(&machine.iso)));
    let extra_disks: Vec<&str> = machine.extra_disks.iter().map(|disk| disk.path.as_str()).collect();
    put(&mut map, "extra_disks", json!(extra_disks));
    put(&mut map, "pci", json!(machine.pci_devices));
    let backing_files: Vec<&str> = machine.backing_files.iter().map(|file| file.path.as_str()).collect();
    put(&mut map, "backing_files", json!(backing_files));
    put(&mut map, "recipe", json!(crate::recipe::summary(context, machine)));
    put(&mut map, "installing", json!(machine.installing));
    put(&mut map, "token_refused_note", json!(crate::token_change::refused_note(context, machine)));
    Ok(Value::Object(map))
}
