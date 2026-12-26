//! A machine's settings, changed by the calls the settings pages make. A page greys out what a running
//! machine can't have changed, and here the same is refused in words.

use super::args::Forwarding;
use super::json_out::{Output, non_empty};
use super::{backend, drive, run_task};
use crate::context::Context;
use crate::disk_image::backing::{BackingFile, chain_to_record};
use crate::disk_image::format::DiskFormat;
use crate::display::{forget_note, read_state};
use crate::failure::{Failure, Result};
use crate::gpu_identity::{Shown, maker_name, read_state as read_identity, write_state as write_identity};
use crate::gpu_maker::GpuMaker;
use crate::lease::By;
use crate::limits::{cores_range, ram_field};
use crate::machine::{Kind, MAX_MCP_CP_MAX_MIB, Machine, SCREENS, macos_rates, read_refresh};
use crate::network::{Forward, Mode, Protocol, read_port};
use crate::network_settings::{
    add_forward, read_forward, remove_forward, set_bridge, set_dns, set_network, set_only_through,
};
use crate::own_files::Stamp;
use crate::profile::{self, Profile};
use crate::remote_access::{APPLY_TASK, Reaches, Service, choose, when_it_reaches};
use crate::settings::max_vram_gib_for;
use crate::start_checks::share_problem;
use crate::tasks::{State, status};
use crate::vm_args::passt_installed;
use serde_json::{Map, Value, json};
use std::io::{self, Write};
use std::path::PathBuf;

const MUST_BE_OFF: &str = "The VM must be off to change this.";
const FOLLOWS_THIS_PC: &str = "Use the entire CPU is on, so the cores follow this PC. Turn it off first, in the \
                               app's Hardware settings under Processor and Memory.";
const SETTINGS: [&str; 41] = [
    "cores",
    "ram",
    PROFILE,
    "vram",
    "screen",
    "refresh",
    "network",
    "passt",
    VIRTIO_NET,
    VIRTIO_DISK,
    "bridge",
    "only-through",
    "dns",
    "sound",
    "microphone",
    "share",
    "share-read-only",
    "iso",
    "window-speed",
    "dlss",
    "start-unjailed",
    "remote-desktop",
    "ssh",
    "app-windows",
    crate::remote_view::SETTING,
    STREAM_CLOCKS,
    "auto-snapshot",
    START_SNAPSHOTS,
    "throwaway",
    "vendor-id",
    BACKING_FILES,
    drive::SETTING,
    "allow-mcp",
    ALLOW_MCP_EXEC,
    ALLOW_MCP_ADMIN,
    MCP_CP_MAX_MIB,
    "on-close",
    "pause-on-sleep",
    "idle-action",
    "idle-minutes",
    backend::SETTING,
];
pub(super) use guesthouse_remote_view_core::stream_clocks::SETTING as STREAM_CLOCKS;
pub(super) const VIRTIO_NET: &str = "virtio-net";
pub(super) const VIRTIO_DISK: &str = "virtio-disk";
const BACKING_FILES: &str = "backing-files";
pub(super) const START_SNAPSHOTS: &str = "start-snapshots";
pub(super) const PROFILE: &str = "profile";
pub(super) const ALLOW_MCP_EXEC: &str = "allow-mcp-exec";
pub(super) const ALLOW_MCP_ADMIN: &str = "allow-mcp-admin";
pub(super) const MCP_CP_MAX_MIB: &str = "mcp-cp-max-mib";
const VIRTIO_NET_IS_PLAIN: &str =
    "virtio-net is for a plain machine, whose guest has the driver. Windows has none built in.";
const FIXED_NETWORK: &str = "An Ubuntu machine's network is fixed, with its SSH port forwarded.";

fn whole_number(key: &str, text: &str) -> Result<u32> {
    let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    text.parse().ok().filter(|_| digits).ok_or_else(|| Failure(format!("{key} must be a whole number.")))
}

pub(super) fn on_or_off(key: &str, text: &str) -> Result<bool> {
    match text.to_lowercase().as_str() {
        "on" | "yes" | "true" => Ok(true),
        "off" | "no" | "false" => Ok(false),
        _ => Err(Failure(format!("{key} is on or off."))),
    }
}

/// How many snapshots taken before every start are kept: `off`, or a count.
fn start_snapshots(text: &str) -> Result<u32> {
    let most = crate::auto_snapshot::MOST_KEPT;
    match text.to_lowercase().as_str() {
        "off" | "no" | "0" => Ok(0),
        count => count.parse().ok().filter(|kept| (1..=most).contains(kept)).ok_or_else(|| {
            Failure(format!("{START_SNAPSHOTS} is off, or how many to keep, from 1 to {most}."))
        }),
    }
}

/// The largest file an MCP copy may move: `default`, or a size in MiB.
fn mcp_cp_max_mib(text: &str) -> Result<Option<u32>> {
    if text.eq_ignore_ascii_case("default") {
        return Ok(None);
    }
    match whole_number(MCP_CP_MAX_MIB, text) {
        Ok(mib) if (1..=MAX_MCP_CP_MAX_MIB).contains(&mib) => Ok(Some(mib)),
        _ => Err(Failure(format!(
            "{MCP_CP_MAX_MIB} is default, or a whole number of MiB from 1 to {MAX_MCP_CP_MAX_MIB}."
        ))),
    }
}

fn check_display(context: &Context, machine: &Machine, key: &str) -> Result<()> {
    if machine.macos() {
        must_be_off(context, machine)?;
        if !crate::macos_part::supports_display_modes(&context.paths) {
            return Err(Failure::new("Changing the display needs a newer macOS part."));
        }
    } else if machine.kind != Kind::Windows {
        return Err(Failure(format!("{key} is only for a Windows machine with GPU-PV or a macOS machine.")));
    }
    Ok(())
}

/// Refuses a setting that would pause a machine that can't be paused, as it would do nothing when its
/// time came. One being installed can be paused later, so its settings can be made now.
fn must_be_pausable(context: &Context, machine: &Machine, pauses: bool) -> Result<()> {
    if !pauses || machine.installing {
        return Ok(());
    }
    crate::pause::refusal(context, machine).map_or(Ok(()), |why| Err(Failure(why)))
}

fn only_for_windows(machine: &Machine, key: &str) -> Result<()> {
    match machine.kind {
        Kind::Windows => Ok(()),
        _ => Err(Failure(format!("{key} is only for a Windows machine with GPU-PV."))),
    }
}

fn only_for_nvidia(machine: &Machine, key: &str) -> Result<()> {
    match machine.windows_maker() {
        Some(GpuMaker::Nvidia) => Ok(()),
        _ => Err(Failure(format!("{key} is only for a Windows machine on an NVIDIA card."))),
    }
}

fn not_for_ubuntu(machine: &Machine) -> Result<()> {
    match machine.kind {
        Kind::Linux => Err(Failure::new(FIXED_NETWORK)),
        _ => Ok(()),
    }
}

/// The cores the app greys out while the machine has the whole CPU.
fn cores_are_its_own(machine: &Machine) -> Result<()> {
    if machine.entire_cpu() { Err(Failure::new(FOLLOWS_THIS_PC)) } else { Ok(()) }
}

pub(super) fn must_be_off(context: &Context, machine: &Machine) -> Result<()> {
    let found = status(context, machine);
    if found.state == State::Off && !found.busy { Ok(()) } else { Err(Failure::new(MUST_BE_OFF)) }
}

fn in_range(what: &str, wanted: u32, least: u64, most: u64) -> Result<()> {
    if (least..=most).contains(&u64::from(wanted)) {
        Ok(())
    } else {
        Err(Failure(format!("{what} must be from {least} to {most} on this PC.")))
    }
}

/// A screen or rate that changed reaches Windows at once if it can take it, as the display page does.
fn apply_display(context: &Context, machine: &Machine, out: &mut Output<'_>) -> Result<()> {
    forget_note(context, machine)?;
    let found = status(context, machine);
    let on_driver = read_state(context, machine).running.is_some_and(|screen| screen.on_driver);
    if found.state == State::Running && !found.busy && on_driver {
        run_task(context, machine, "apply_display", true, out)?;
    }
    Ok(())
}

fn write_set_json(
    out: &mut Output<'_>,
    machine: &Machine,
    key: &str,
    value: &str,
    note: Option<&str>,
    extra: &[(&str, Value)],
) -> Result<()> {
    let mut map = Map::new();
    map.insert("id".to_owned(), json!(machine.id));
    map.insert("name".to_owned(), json!(machine.name));
    map.insert("setting".to_owned(), json!(key));
    map.insert("value".to_owned(), json!(value));
    map.insert("note".to_owned(), json!(note));
    for (extra_key, extra_val) in extra {
        map.insert((*extra_key).to_owned(), extra_val.clone());
    }
    out.write_json(&Value::Object(map))
}

/// `vendor-id retry`: a machine kept on Microsoft's number gets its maker's tried again at its next
/// start. The number itself is not the user's to pick, as only those two can work.
fn try_vendor_again(context: &Context, machine: &Machine, value: &str, out: &mut Output<'_>) -> Result<()> {
    if !value.eq_ignore_ascii_case("retry") {
        return Err(Failure("vendor-id takes retry.".to_owned()));
    }
    let maker = maker_name(machine);
    let mut identity = read_identity(context, machine);
    if identity.shown == Shown::Maker {
        let note = format!("Windows is already shown {maker}'s vendor ID.");
        if out.is_json() {
            return write_set_json(
                out,
                machine,
                "vendor-id",
                "retry",
                Some(&note),
                &[("already_maker", json!(true))],
            );
        }
        return Ok(writeln!(out.plain(), "{note}")?);
    }
    identity.try_again();
    write_identity(context, machine, &identity)?;
    let note = format!("The next start tries {maker}'s vendor ID again.");
    if out.is_json() {
        return write_set_json(
            out,
            machine,
            "vendor-id",
            "retry",
            Some(&note),
            &[("already_maker", json!(false))],
        );
    }
    Ok(writeln!(out.plain(), "{note}")?)
}

fn said(out: &mut Output<'_>, machine: &Machine, key: &str, value: &str) -> Result<()> {
    if out.is_json() {
        return write_set_json(out, machine, key, value, None, &[]);
    }
    Ok(writeln!(out.plain(), "{key} is now {value}.")?)
}

/// A change to Remote Desktop or SSH reaches Windows at once if it's running, as the settings page
/// does, and otherwise at the next start or the install.
fn take_to_windows(
    context: &Context,
    machine: &Machine,
    key: &str,
    value: &str,
    out: &mut Output<'_>,
) -> Result<()> {
    let reaches = when_it_reaches(context, machine);
    if reaches != Reaches::Now {
        let note = reaches.text();
        if out.is_json() {
            return write_set_json(out, machine, key, value, Some(note), &[]);
        }
        let mut plain = out.plain();
        writeln!(plain, "{key} is now {value}.")?;
        return Ok(writeln!(plain, "{note}")?);
    }
    if !out.is_json() {
        writeln!(out.plain(), "{key} is now {value}.")?;
    }
    let found = run_task(context, machine, APPLY_TASK, true, out)?.unwrap_or_default();
    if !found.error.is_empty() {
        writeln!(out.progress(), "Note: {}", found.error)?;
    }
    if out.is_json() {
        let note = non_empty(&found.error).unwrap_or("Windows has it now.");
        return write_set_json(out, machine, key, value, Some(note), &[]);
    }
    if found.error.is_empty() { Ok(writeln!(out.plain(), "Windows has it now.")?) } else { Ok(()) }
}

/// `set NAME KEY VALUE`. With a `lease`, only of the copy that has it when the change is saved.
pub(super) fn set(
    context: &Context,
    mut machine: Machine,
    key: &str,
    value: &str,
    lease: Option<&str>,
    out: &mut Output<'_>,
) -> Result<()> {
    // From the look at the lease to the save nobody else changes the copy.
    let mut held = lease.map(|lease| crate::lease::hold(context, &machine.which(), lease)).transpose()?;
    if let Some(held) = &held {
        machine = held.machine.clone();
    }
    drive::refuse_setting(&machine, key)?;
    match key {
        "cores" => {
            cores_are_its_own(machine)?;
            must_be_off(context, machine)?;
            let (least, most) = cores_range(context, machine);
            let cores = whole_number(key, value)?;
            in_range("Cores", cores, least.into(), most.into())?;
            machine.cores = cores;
        }
        "ram" if value == "auto" => {
            must_be_off(context, machine)?;
            if !machine.offers_startup_ram() {
                return Err(Failure::new("Automatic RAM is available for installed Windows VMs."));
            }
            machine.automatic_ram = true;
        }
        "ram" => {
            must_be_off(context, machine)?;
            let field = ram_field(context, machine);
            let ram = whole_number(key, value)?;
            in_range("RAM in GiB", ram, field.lower, field.upper.max(machine.ram_gib.into()))?;
            machine.automatic_ram = false;
            machine.ram_gib = ram;
        }
        PROFILE => {
            cores_are_its_own(machine)?;
            must_be_off(context, machine)?;
            let Some(which) = Profile::named(value) else {
                let names = profile::ALL.map(|each| each.name().to_lowercase()).join(", ");
                return Err(Failure(format!("{key} is one of {names}.")));
            };
            let sizes = profile::sizes(which, &profile::pc(context, &machine));
            profile::apply(&mut machine, sizes);
            machine.save(context)?;
            let profile_name = which.name().to_lowercase();
            let detail = sizes.said();
            if out.is_json() {
                return write_set_json(
                    out,
                    &machine,
                    key,
                    &profile_name,
                    None,
                    &[
                        ("cores", json!(machine.cores)),
                        ("ram_gib", json!(machine.ram_gib)),
                        ("detail", json!(detail)),
                    ],
                );
            }
            return Ok(writeln!(out.plain(), "{key} is now {profile_name}: {detail}.")?);
        }
        "vram" => {
            only_for_windows(machine, key)?;
            must_be_off(context, machine)?;
            let cap = whole_number(key, value)?;
            in_range("The video memory cap in GiB", cap, 0, max_vram_gib_for(context, machine).into())?;
            machine.vram_gib = cap;
        }
        "sound" => {
            only_for_windows(machine, key)?;
            must_be_off(context, machine)?;
            machine.sound = on_or_off(key, value)?;
        }
        "microphone" => {
            only_for_windows(machine, key)?;
            must_be_off(context, machine)?;
            machine.microphone = on_or_off(key, value)?;
        }
        "window-speed" => {
            only_for_windows(machine, key)?;
            machine.window_speed_off = !on_or_off(key, value)?;
        }
        "dlss" => {
            only_for_nvidia(machine, key)?;
            machine.nvapi_wrapper_off = !on_or_off(key, value)?;
        }
        STREAM_CLOCKS => {
            only_for_nvidia(machine, key)?;
            machine.stream_clocks_off = !on_or_off(key, value)?;
            machine.save(context)?;
            // As the switch in the app: a running machine's remote view holds or lets go at once.
            crate::remote_view::stream_clocks_changed(context, &machine);
            return said(out, &machine, key, switch(machine.stream_clocks()));
        }
        "auto-snapshot" => {
            only_for_windows(machine, key)?;
            machine.auto_snapshot = Some(on_or_off(key, value)?);
        }
        START_SNAPSHOTS => {
            if machine.kind == Kind::Linux {
                return Err(Failure(format!("{key} is for Windows and plain machines.")));
            }
            machine.start_snapshots = start_snapshots(value)?;
        }
        "start-unjailed" => {
            must_be_off(context, machine)?;
            machine.start_without_jail = on_or_off(key, value)?;
        }
        "allow-mcp" => {
            machine.allow_mcp = on_or_off(key, value)?;
        }
        ALLOW_MCP_EXEC => {
            machine.allow_mcp_exec = on_or_off(key, value)?;
        }
        ALLOW_MCP_ADMIN => {
            machine.allow_mcp_admin = on_or_off(key, value)?;
        }
        MCP_CP_MAX_MIB => {
            machine.mcp_cp_max_mib = mcp_cp_max_mib(value)?;
        }
        "on-close" => {
            let mut settings = crate::pause::read_settings(context, &machine);
            settings.on_close = crate::pause::OnClose::parse(value)?;
            must_be_pausable(context, &machine, settings.on_close == crate::pause::OnClose::Pause)?;
            crate::pause::write_settings(context, &machine, &settings)?;
            if out.is_json() {
                return write_set_json(out, &machine, key, settings.on_close.name(), None, &[]);
            }
            return Ok(writeln!(
                out.plain(),
                "{}: on-close set to {}.",
                machine.name,
                settings.on_close.name()
            )?);
        }
        "pause-on-sleep" => {
            let mut settings = crate::pause::read_settings(context, &machine);
            settings.pause_on_sleep = on_or_off(key, value)?;
            must_be_pausable(context, &machine, settings.pause_on_sleep)?;
            crate::pause::write_settings(context, &machine, &settings)?;
            if out.is_json() {
                return write_set_json(out, &machine, key, switch(settings.pause_on_sleep), None, &[]);
            }
            return Ok(writeln!(
                out.plain(),
                "{}: pause-on-sleep set to {}.",
                machine.name,
                switch(settings.pause_on_sleep)
            )?);
        }
        "idle-action" => {
            let mut settings = crate::pause::read_settings(context, &machine);
            settings.idle_action = crate::pause::IdleAction::parse(value)?;
            if settings.idle_action != crate::pause::IdleAction::Off && machine.kind != Kind::Windows {
                return Err(Failure(format!(
                    "{key} is only for a Windows machine, as no other guest says when it was last used."
                )));
            }
            must_be_pausable(context, &machine, settings.idle_action == crate::pause::IdleAction::Pause)?;
            crate::pause::write_settings(context, &machine, &settings)?;
            if let Some(slot) = status(context, &machine).slot {
                crate::idle::ensure_watcher(context, &machine, crate::slots::number(slot));
            }
            if out.is_json() {
                return write_set_json(out, &machine, key, settings.idle_action.name(), None, &[]);
            }
            return Ok(writeln!(
                out.plain(),
                "{}: idle-action set to {}.",
                machine.name,
                settings.idle_action.name()
            )?);
        }
        "idle-minutes" => {
            let minutes = whole_number(key, value)?;
            if !(crate::pause::MIN_IDLE_MINUTES..=crate::pause::MAX_IDLE_MINUTES).contains(&minutes) {
                return Err(Failure(format!(
                    "{key} must be between {} and {}.",
                    crate::pause::MIN_IDLE_MINUTES,
                    crate::pause::MAX_IDLE_MINUTES
                )));
            }
            let mut settings = crate::pause::read_settings(context, &machine);
            settings.idle_minutes = minutes;
            crate::pause::write_settings(context, &machine, &settings)?;
            if out.is_json() {
                return write_set_json(out, &machine, key, &minutes.to_string(), None, &[]);
            }
            return Ok(writeln!(out.plain(), "{}: idle-minutes set to {minutes}.", machine.name)?);
        }
        "remote-desktop" | "ssh" => {
            let service = if key == "ssh" { Service::Ssh } else { Service::RemoteDesktop };
            let on = on_or_off(key, value)?;
            choose(context, &machine, service, on)?;
            return take_to_windows(context, &machine, key, switch(on), out);
        }
        crate::app_windows::SETTING => {
            only_for_windows(&machine, key)?;
            let on = on_or_off(key, value)?;
            crate::app_windows::set_on(context, &machine, on)?;
            let running = status(context, &machine).state == State::Running;
            let note =
                running.then_some("A running machine gets the way in that it needs at its next start.");
            if out.is_json() {
                return write_set_json(out, &machine, key, switch(on), note, &[]);
            }
            let mut plain = out.plain();
            writeln!(plain, "{key} is now {}.", switch(on))?;
            if let Some(note) = note {
                writeln!(plain, "{note}")?;
            }
            return Ok(());
        }
        crate::remote_view::SETTING => {
            only_for_windows(&machine, key)?;
            let on = on_or_off(key, value)?;
            // As the switch in the app: a running machine is shared or stops being shared at once.
            let shown = crate::remote_view::share(context, &machine, on, false, None)?;
            if out.is_json() {
                return write_set_json(
                    out,
                    &machine,
                    key,
                    switch(on),
                    None,
                    &[("port", json!(if on { shown.port } else { None }))],
                );
            }
            let mut plain = out.plain();
            writeln!(plain, "{key} is now {}.", switch(on))?;
            if let (true, Some(port)) = (on, shown.port) {
                writeln!(plain, "Its port on this PC's network is {port}.")?;
            }
            return Ok(());
        }
        "screen" => {
            check_display(context, machine, key)?;
            if !SCREENS.contains(&value) {
                return Err(Failure(format!("The screen size must be one of {}.", SCREENS.join(", "))));
            }
            if machine.macos() {
                machine.set_macos_screen_size(value);
            } else {
                value.clone_into(&mut machine.screen);
            }
        }
        "refresh" => {
            check_display(context, machine, key)?;
            let hz = read_refresh(value)?;
            if machine.macos() {
                if !macos_rates(&machine.screen).contains(&hz) {
                    let rates = macos_rates(&machine.screen)
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(Failure(format!("Available rates for {} are {rates} Hz.", machine.screen)));
                }
                machine.macos_refresh_hz = Some(hz);
            } else {
                machine.refresh_hz = hz;
            }
        }
        "network" => {
            must_be_off(context, &machine)?;
            let mode = if value.eq_ignore_ascii_case("off") {
                Some(Mode::None)
            } else {
                Mode::ALL.iter().copied().find(|mode| mode.name().eq_ignore_ascii_case(value))
            };
            let mode = mode.ok_or_else(|| Failure::new("The network is nat, none (or off) or bridged."))?;
            if machine.kind == Kind::Linux && mode == Mode::Bridged {
                return Err(Failure::new("An Ubuntu machine's network can be nat or none, not bridged."));
            }
            set_network(context, &mut machine, mode)?;
            if out.is_json() {
                return write_set_json(out, &machine, key, &mode.name().to_lowercase(), None, &[]);
            }
            return Ok(writeln!(out.plain(), "{key} is now {}.", mode.name())?);
        }
        "passt" => {
            not_for_ubuntu(machine)?;
            must_be_off(context, machine)?;
            if machine.network_mode != Mode::Nat {
                return Err(Failure::new("passt is for the NAT network."));
            }
            let wanted = on_or_off(key, value)?;
            if wanted && !passt_installed() {
                return Err(Failure::new("passt is not installed."));
            }
            machine.passt = wanted;
        }
        VIRTIO_NET => {
            not_for_ubuntu(machine)?;
            must_be_off(context, machine)?;
            if machine.kind != Kind::Plain {
                return Err(Failure::new(VIRTIO_NET_IS_PLAIN));
            }
            machine.virtio_net = on_or_off(key, value)?;
        }
        "bridge" => {
            not_for_ubuntu(machine)?;
            must_be_off(context, machine)?;
            set_bridge(machine, value)?;
        }
        "only-through" => {
            not_for_ubuntu(machine)?;
            must_be_off(context, machine)?;
            if machine.network_mode != Mode::Nat {
                return Err(Failure::new("only-through is for the NAT network."));
            }
            let name = if value.eq_ignore_ascii_case("off") { "" } else { value };
            set_only_through(machine, name)?;
        }
        "dns" => {
            not_for_ubuntu(machine)?;
            must_be_off(context, machine)?;
            let address = if value.eq_ignore_ascii_case("auto") { "" } else { value };
            set_dns(machine, address)?;
        }
        "share" => {
            not_for_ubuntu(machine)?;
            must_be_off(context, machine)?;
            let folder = if value.eq_ignore_ascii_case("none") { "" } else { value };
            if let Some(problem) = share_problem(context, folder) {
                return Err(Failure(problem));
            }
            folder.clone_into(&mut machine.share);
        }
        "share-read-only" => {
            not_for_ubuntu(machine)?;
            must_be_off(context, machine)?;
            machine.share_read_only = on_or_off(key, value)?;
        }
        _ => return Ok(None),
    }
    Ok(Some(value.to_owned()))
}

/// The settings that a file of their own has, or that need more than a look and a change.
fn set_elsewhere(
    context: &Context,
    mut machine: Machine,
    key: &str,
    value: &str,
    out: &mut dyn Write,
) -> Result<()> {
    match key {
        "on-close" => {
            let mut settings = crate::pause::read_settings(context, &machine);
            settings.on_close = crate::pause::OnClose::parse(value)?;
            must_be_pausable(context, &machine, settings.on_close == crate::pause::OnClose::Pause)?;
            crate::pause::write_settings(context, &machine, &settings)?;
            Ok(writeln!(out, "{}: on-close set to {}.", machine.name, settings.on_close.name())?)
        }
        "pause-on-sleep" => {
            let mut settings = crate::pause::read_settings(context, &machine);
            settings.pause_on_sleep = on_or_off(key, value)?;
            must_be_pausable(context, &machine, settings.pause_on_sleep)?;
            crate::pause::write_settings(context, &machine, &settings)?;
            Ok(writeln!(out, "{}: pause-on-sleep set to {}.", machine.name, switch(settings.pause_on_sleep))?)
        }
        "idle-action" => {
            let mut settings = crate::pause::read_settings(context, &machine);
            settings.idle_action = crate::pause::IdleAction::parse(value)?;
            if settings.idle_action != crate::pause::IdleAction::Off && machine.kind != Kind::Windows {
                return Err(Failure(format!(
                    "{key} is only for a Windows machine, as no other guest says when it was last used."
                )));
            }
            must_be_pausable(context, &machine, settings.idle_action == crate::pause::IdleAction::Pause)?;
            crate::pause::write_settings(context, &machine, &settings)?;
            if let Some(slot) = status(context, &machine).slot {
                crate::idle::ensure_watcher(context, &machine, crate::slots::number(slot));
            }
            Ok(writeln!(out, "{}: idle-action set to {}.", machine.name, settings.idle_action.name())?)
        }
        "idle-minutes" => {
            let minutes = whole_number(key, value)?;
            if !(crate::pause::MIN_IDLE_MINUTES..=crate::pause::MAX_IDLE_MINUTES).contains(&minutes) {
                return Err(Failure(format!(
                    "{key} must be between {} and {}.",
                    crate::pause::MIN_IDLE_MINUTES,
                    crate::pause::MAX_IDLE_MINUTES
                )));
            }
            let mut settings = crate::pause::read_settings(context, &machine);
            settings.idle_minutes = minutes;
            crate::pause::write_settings(context, &machine, &settings)?;
            Ok(writeln!(out, "{}: idle-minutes set to {minutes}.", machine.name)?)
        }
        "remote-desktop" | "ssh" => {
            let service = if key == "ssh" { Service::Ssh } else { Service::RemoteDesktop };
            let on = on_or_off(key, value)?;
            choose(context, &machine, service, on)?;
            said(out, key, switch(on))?;
            take_to_windows(context, &machine, out)
        }
        crate::app_windows::SETTING => {
            only_for_windows(&machine, key)?;
            let on = on_or_off(key, value)?;
            crate::app_windows::set_on(context, &machine, on)?;
            said(out, key, switch(on))?;
            if status(context, &machine).state == State::Running {
                writeln!(out, "A running machine gets the way in that it needs at its next start.")?;
            }
            Ok(())
        }
        crate::remote_view::SETTING => {
            only_for_windows(&machine, key)?;
            let on = on_or_off(key, value)?;
            // As the switch in the app: a running machine is shared or stops being shared at once.
            let shown = crate::remote_view::share(context, &machine, on, false, None)?;
            said(out, key, switch(on))?;
            if let (true, Some(port)) = (on, shown.port) {
                writeln!(out, "Its port on this PC's network is {port}.")?;
            }
            Ok(())
        }
        VIRTIO_DISK => {
            only_for_windows(&machine, key)?;
            must_be_off(context, &machine)?;
            crate::lease::end_for_choice(context, &machine)?;
            if machine.installing || machine.throwaway {
                return Err(Failure::new(
                    "The disk of a throwaway, or of one still to install, stays where it is.",
                ));
            }
            let on = on_or_off(key, value)?;
            let says = if on {
                crate::actions::allow_virtio(context, &machine)?;
                "A start moves its disk to virtio once Windows is ready for it."
            } else {
                crate::actions::leave_virtio(context, &machine)?;
                if machine.virtio_disk {
                    "Its next start moves its disk to NVMe, and no start moves it to virtio again."
                } else {
                    "Its disk is not on virtio, and no start moves it there."
                }
            };
            if out.is_json() {
                return write_set_json(out, &machine, key, switch(on), Some(says), &[]);
            }
            return Ok(writeln!(out.plain(), "{says}")?);
        }
        "bridge" => {
            not_for_ubuntu(&machine)?;
            must_be_off(context, &machine)?;
            set_bridge(context, &mut machine, value)?;
            return said(out, &machine, key, value);
        }
        "only-through" => {
            not_for_ubuntu(&machine)?;
            must_be_off(context, &machine)?;
            if machine.network_mode != Mode::Nat {
                return Err(Failure::new("only-through is for the NAT network."));
            }
            let name = if value.eq_ignore_ascii_case("off") { "" } else { value };
            set_only_through(context, &mut machine, name)?;
            return said(out, &machine, key, value);
        }
        "dns" => {
            not_for_ubuntu(&machine)?;
            must_be_off(context, &machine)?;
            let address = if value.eq_ignore_ascii_case("auto") { "" } else { value };
            set_dns(context, &mut machine, address)?;
            return said(out, &machine, key, value);
        }
        backend::SETTING => {
            return backend::set(context, &machine, value, false, out);
        }
        backend::SETTING => backend::set(context, &machine, value, false, out),
        "vendor-id" => {
            only_for_windows(&machine, key)?;
            crate::lease::end_for_choice(context, &machine)?;
            return try_vendor_again(context, &machine, value, out);
        }
        "throwaway" => {
            crate::throwaway::set_throwaway(context, &mut machine, on_or_off(key, value)?)?;
            return said(out, &machine, key, value);
        }
        "share" => {
            not_for_ubuntu(&machine)?;
            must_be_off(context, &machine)?;
            let folder = if value.eq_ignore_ascii_case("none") { "" } else { value };
            if let Some(problem) = share_problem(context, folder) {
                return Err(Failure(problem));
            }
            folder.clone_into(&mut machine.share);
        }
        "share-read-only" => {
            not_for_ubuntu(&machine)?;
            must_be_off(context, &machine)?;
            machine.share_read_only = on_or_off(key, value)?;
        }
        drive::SETTING => {
            only_for_windows(&machine, key)?;
            drive::set(context, &mut machine, value, out)
        }
        "iso" => {
            if value.eq_ignore_ascii_case("none") {
                crate::library::eject(context, &mut machine)?;
            } else {
                crate::extra_disks::mount_iso(context, &mut machine, value)?;
            }
            return said(out, &machine, key, value);
        }
        other => {
            let known = SETTINGS.join(", ");
            Err(Failure(format!("There is no setting called {other}. They are {known}.")))
        }
    }
    if let Some(mut held) = held.take() {
        (held.machine, held.by) = (machine, By::Lease);
        held.save()?;
        machine = held.release();
    } else {
        machine.save(context)?;
    }
    if machine.kind == Kind::Windows && matches!(key, "screen" | "refresh") {
        apply_display(context, &machine, out)?;
    }
    let note = (matches!(key, "auto-snapshot" | START_SNAPSHOTS) && machine.throwaway)
        .then_some("It has no effect while Throwaway is on, as a throwaway starts clean each time.");
    if out.is_json() {
        return write_set_json(out, &machine, key, value, note, &[]);
    }
    let mut plain = out.plain();
    writeln!(plain, "{key} is now {value}.")?;
    if let Some(note) = note {
        writeln!(plain, "{note}")?;
    }
    Ok(())
}

fn protocol_of(word: &str) -> Result<Protocol> {
    let found = Protocol::ALL.iter().find(|protocol| protocol.word().eq_ignore_ascii_case(word));
    found.copied().ok_or_else(|| Failure::new("The protocol is tcp or udp."))
}

pub(super) fn forward(
    context: &Context,
    mut machine: Machine,
    change: &Forwarding,
    out: &mut Output<'_>,
) -> Result<()> {
    let may_change = |machine: &Machine| {
        not_for_ubuntu(machine)?;
        must_be_off(context, machine)
    };
    match change {
        Forwarding::Add { protocol, host, guest } => {
            let item = read_forward(context, &machine, protocol_of(protocol)?, host, guest)?;
            add_forward(context, &mut machine, item)?;
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": machine.name,
                    "action": "add",
                    "protocol": item.protocol,
                    "host": item.host,
                    "guest": item.guest,
                }));
            }
            Ok(writeln!(out.plain(), "Forwarded {}.", item.text())?)
        }
        Forwarding::Remove { protocol, host, guest } => {
            let (Some(host), Some(guest)) = (read_port(host), read_port(guest)) else {
                return Err(Failure::new("Ports must be whole numbers from 1 to 65535."));
            };
            let item = Forward::new(protocol_of(protocol)?, host, guest);
            if !machine.forwards.contains(&item) {
                return Err(Failure(format!("{} is not forwarded.", item.text())));
            }
            remove_forward(context, &mut machine, &item)?;
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": machine.name,
                    "action": "remove",
                    "protocol": item.protocol,
                    "host": item.host,
                    "guest": item.guest,
                }));
            }
            Ok(writeln!(out.plain(), "Removed the forward {}.", item.text())?)
        }
    }
}

pub(super) fn switch(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}
