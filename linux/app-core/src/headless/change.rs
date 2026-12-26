//! A machine's settings, changed by the calls the settings pages make. A page greys out what a running
//! machine can't have changed, and here the same is refused in words.

pub(super) mod net_card;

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
use crate::machine_save::Held;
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
pub(super) use net_card::{NETVSP, VIRTIO_NET};
use serde_json::{Map, Value, json};
use std::io::{self, Write};
use std::path::PathBuf;

const MUST_BE_OFF: &str = "The VM must be off to change this.";
const FOLLOWS_THIS_PC: &str = "Use the entire CPU is on, so the cores follow this PC. Turn it off first, in the \
                               app's Hardware settings under Processor and Memory.";
pub(super) const SETTINGS: [&str; 42] = [
    "cores",
    "ram",
    PROFILE,
    "vram",
    "screen",
    "refresh",
    "network",
    "passt",
    VIRTIO_NET,
    NETVSP,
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
pub(super) const VIRTIO_DISK: &str = "virtio-disk";
const BACKING_FILES: &str = "backing-files";
pub(super) const START_SNAPSHOTS: &str = "start-snapshots";
pub(super) const PROFILE: &str = "profile";
pub(super) const ALLOW_MCP_EXEC: &str = "allow-mcp-exec";
pub(super) const ALLOW_MCP_ADMIN: &str = "allow-mcp-admin";
pub(super) const MCP_CP_MAX_MIB: &str = "mcp-cp-max-mib";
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

pub(super) fn has_sound(machine: &Machine) -> bool {
    machine.kind == Kind::Windows
        || machine.macos()
        || machine.android()
        || (machine.kind == Kind::Plain && crate::vmm_backend::runs_native(machine))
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
/// A setting that is in the machine's own file is looked at and changed with that file held, so what
/// is refused, and what goes with it, is by what the machine is when it is saved.
pub(super) fn set(
    context: &Context,
    mut machine: Machine,
    key: &str,
    value: &str,
    lease: Option<&str>,
    out: &mut Output<'_>,
) -> Result<()> {
    // Reads every file the disk is built on, which takes as long as their drives do.
    let chain = if key == BACKING_FILES { Some(Chain::read(context, &machine, value)?) } else { None };
    // From the look at the lease to the save nobody else changes the copy.
    let mut held = if let Some(lease) = lease {
        let mut held = crate::lease::hold(context, &machine.which(), lease)?;
        held.by = By::Lease;
        held
    } else {
        Held::of(context, &machine.which())?
    };
    drive::refuse_setting(&held.machine, key)?;
    let done = match chain {
        Some(chain) => {
            may_have_backing_files(context, &held.machine)?;
            if held.machine.disk != machine.disk || !chain.is_still() {
                return Err(Failure::new(
                    "The machine's disk, or a file it is built on, changed meanwhile. Try again.",
                ));
            }
            held.machine.backing_files = chain.files;
            Some(FieldDone::value(value.to_owned()))
        }
        None => set_field(context, &mut held.machine, key, value)?,
    };
    let Some(done) = done else {
        machine = held.release();
        return set_elsewhere(context, machine, key, value, out);
    };
    held.save()?;
    machine = held.release();
    if key == STREAM_CLOCKS {
        // As the switch in the app: a running machine's remote view holds or lets go at once.
        crate::remote_view::stream_clocks_changed(context, &machine);
    }
    if machine.kind == Kind::Windows && matches!(key, "screen" | "refresh") {
        apply_display(context, &machine, out)?;
    }
    let mut notes = Vec::new();
    let mut card_note = Vec::new();
    net_card::note_after_set(context, &machine, key, &mut card_note)?;
    for line in String::from_utf8_lossy(&card_note).lines().filter(|line| !line.is_empty()) {
        notes.push(line.to_owned());
    }
    if matches!(key, "auto-snapshot" | START_SNAPSHOTS) && machine.throwaway {
        notes.push(
            "It has no effect while Throwaway is on, as a throwaway starts clean each time.".to_owned(),
        );
    }
    let note = (!notes.is_empty()).then(|| notes.join(" "));
    if out.is_json() {
        return write_set_json(out, &machine, key, &done.value, note.as_deref(), &done.extra);
    }
    let mut plain = out.plain();
    writeln!(plain, "{key} is now {}.", done.plain.as_deref().unwrap_or(&done.value))?;
    for line in notes {
        writeln!(plain, "{line}")?;
    }
    Ok(())
}

struct FieldDone {
    value: String,
    plain: Option<String>,
    extra: Vec<(&'static str, Value)>,
}

impl FieldDone {
    fn value(value: String) -> Self {
        Self { value, plain: None, extra: Vec::new() }
    }
}

fn may_have_backing_files(context: &Context, machine: &Machine) -> Result<()> {
    must_be_off(context, machine)?;
    if DiskFormat::of_main(machine) == DiskFormat::Raw {
        return Err(Failure::new("This machine has raw disks, which are built on no file."));
    }
    Ok(())
}

/// The files the user names as those the disk is built on, as its settings have them, and what each of them
/// and the disk itself was while they were read.
struct Chain {
    files: Vec<BackingFile>,
    looked_at: Vec<(PathBuf, Stamp)>,
}

impl Chain {
    fn read(context: &Context, machine: &Machine, value: &str) -> Result<Self> {
        drive::refuse_setting(machine, BACKING_FILES)?;
        may_have_backing_files(context, machine)?;
        let files: Vec<PathBuf> = match value {
            "none" => Vec::new(),
            named => std::env::split_paths(named).map(std::path::absolute).collect::<io::Result<_>>()?,
        };
        let disk = PathBuf::from(&machine.disk);
        // One that can't be looked at is for the check to name.
        let stamp = |file: &PathBuf| Some((file.clone(), Stamp::of(file).ok()?));
        let looked_at = std::iter::once(&disk).chain(&files).filter_map(stamp).collect();
        Ok(Self { files: chain_to_record(&disk, &files)?, looked_at })
    }

    fn is_still(&self) -> bool {
        self.looked_at.iter().all(|(file, then)| then.is_at(file))
    }
}

/// Sets `key` in settings that are held, and gives what was written. Nothing if it is no setting of the
/// machine's file alone.
fn set_field(context: &Context, machine: &mut Machine, key: &str, value: &str) -> Result<Option<FieldDone>> {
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
            let native = crate::vmm_backend::runs_native(machine);
            let native_max = u64::from(crate::native_limits::MAX_RAM_GIB);
            if native && ram > crate::native_limits::MAX_RAM_GIB && field.upper >= native_max {
                crate::native_limits::check_ram(ram)?;
            }
            let most = if native {
                field.upper.max(machine.ram_gib.into()).min(native_max)
            } else {
                field.upper.max(machine.ram_gib.into())
            };
            in_range("RAM in GiB", ram, field.lower, most)?;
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
            let sizes = profile::sizes(which, &profile::pc(context, machine));
            profile::apply(machine, sizes);
            let profile_name = which.name().to_lowercase();
            let detail = sizes.said();
            return Ok(Some(FieldDone {
                plain: Some(format!("{profile_name}: {detail}")),
                value: profile_name,
                extra: vec![
                    ("cores", json!(machine.cores)),
                    ("ram_gib", json!(machine.ram_gib)),
                    ("detail", json!(detail)),
                ],
            }));
        }
        "vram" => {
            only_for_windows(machine, key)?;
            must_be_off(context, machine)?;
            let cap = whole_number(key, value)?;
            in_range("The video memory cap in GiB", cap, 0, max_vram_gib_for(context, machine).into())?;
            machine.vram_gib = cap;
        }
        "sound" => {
            if !has_sound(machine) {
                return Err(Failure::new(
                    "sound is only for Windows, macOS, Android, or plain machines on the native backend.",
                ));
            }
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
            return Ok(Some(FieldDone::value(switch(machine.stream_clocks()).to_owned())));
        }
        "auto-snapshot" => {
            only_for_windows(machine, key)?;
            machine.auto_snapshot = Some(on_or_off(key, value)?);
        }
        START_SNAPSHOTS => {
            if !crate::auto_snapshot::offers_start_snapshots(machine) {
                return Err(Failure(format!("{key} isn't available for a guided Ubuntu install on QEMU.")));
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
            must_be_off(context, machine)?;
            let mode = if value.eq_ignore_ascii_case("off") {
                Some(Mode::None)
            } else {
                Mode::ALL.iter().copied().find(|mode| mode.name().eq_ignore_ascii_case(value))
            };
            let mode = mode.ok_or_else(|| Failure::new("The network is nat, none (or off) or bridged."))?;
            if machine.kind == Kind::Linux && mode == Mode::Bridged {
                return Err(Failure::new("An Ubuntu machine's network can be nat or none, not bridged."));
            }
            set_network(context, machine, mode);
            return Ok(Some(FieldDone {
                value: mode.name().to_lowercase(),
                plain: Some(mode.name().to_owned()),
                extra: Vec::new(),
            }));
        }
        "passt" => {
            not_for_ubuntu(machine)?;
            must_be_off(context, machine)?;
            if machine.network_mode != Mode::Nat {
                return Err(Failure::new("passt is for the NAT network."));
            }
            let wanted = on_or_off(key, value)?;
            if crate::vmm_backend::runs_native(machine) {
                if wanted {
                    return Err(Failure::new(
                        "The native backend uses its own network helper for NAT, not passt. Switch to \
                         QEMU to use passt.",
                    ));
                }
                machine.passt = false;
            } else {
                if wanted && !passt_installed() {
                    return Err(Failure::new("passt is not installed."));
                }
                machine.passt = wanted;
            }
        }
        VIRTIO_NET => return Ok(net_card::set_virtio_net(context, machine, value)?.map(FieldDone::value)),
        NETVSP => return Ok(net_card::set_netvsp(context, machine, value)?.map(FieldDone::value)),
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
    Ok(Some(FieldDone::value(value.to_owned())))
}

/// The settings that a file of their own has, or that need more than a look and a change.
fn set_elsewhere(
    context: &Context,
    mut machine: Machine,
    key: &str,
    value: &str,
    out: &mut Output<'_>,
) -> Result<()> {
    match key {
        "on-close" => {
            let mut settings = crate::pause::read_settings(context, &machine);
            settings.on_close = crate::pause::OnClose::parse(value)?;
            must_be_pausable(context, &machine, settings.on_close == crate::pause::OnClose::Pause)?;
            crate::pause::write_settings(context, &machine, &settings)?;
            if out.is_json() {
                return write_set_json(out, &machine, key, settings.on_close.name(), None, &[]);
            }
            Ok(writeln!(out.plain(), "{}: on-close set to {}.", machine.name, settings.on_close.name())?)
        }
        "pause-on-sleep" => {
            let mut settings = crate::pause::read_settings(context, &machine);
            settings.pause_on_sleep = on_or_off(key, value)?;
            must_be_pausable(context, &machine, settings.pause_on_sleep)?;
            crate::pause::write_settings(context, &machine, &settings)?;
            if out.is_json() {
                return write_set_json(out, &machine, key, switch(settings.pause_on_sleep), None, &[]);
            }
            Ok(writeln!(
                out.plain(),
                "{}: pause-on-sleep set to {}.",
                machine.name,
                switch(settings.pause_on_sleep)
            )?)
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
            Ok(writeln!(
                out.plain(),
                "{}: idle-action set to {}.",
                machine.name,
                settings.idle_action.name()
            )?)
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
            Ok(writeln!(out.plain(), "{}: idle-minutes set to {minutes}.", machine.name)?)
        }
        "remote-desktop" | "ssh" => {
            let service = if key == "ssh" { Service::Ssh } else { Service::RemoteDesktop };
            let on = on_or_off(key, value)?;
            choose(context, &machine, service, on)?;
            take_to_windows(context, &machine, key, switch(on), out)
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
            Ok(())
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
            Ok(())
        }
        VIRTIO_NET => {
            let mut buf = Vec::new();
            net_card::retry_virtio_net(context, &machine, &mut buf)?;
            let msg = String::from_utf8_lossy(&buf);
            if out.is_json() {
                return write_set_json(out, &machine, key, value, Some(msg.trim()), &[]);
            }
            Ok(write!(out.plain(), "{msg}")?)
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
                if crate::qcow2::uses_helper(&machine) {
                    return Err(Failure::new(
                        "Windows on native qcow2 stays on NVMe so it can switch back to QEMU if the \
                         qcow2 helper is unavailable. Switch to raw disks or QEMU to use virtio.",
                    ));
                }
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
            Ok(writeln!(out.plain(), "{says}")?)
        }
        backend::SETTING => backend::set(context, &machine, value, false, out),
        "vendor-id" => {
            only_for_windows(&machine, key)?;
            crate::lease::end_for_choice(context, &machine)?;
            try_vendor_again(context, &machine, value, out)
        }
        "throwaway" => {
            crate::throwaway::set_throwaway(context, &mut machine, on_or_off(key, value)?)?;
            said(out, &machine, key, value)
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
            said(out, &machine, key, value)
        }
        other => {
            let known = SETTINGS.join(", ");
            Err(Failure(format!("There is no setting called {other}. They are {known}.")))
        }
    }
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
            let protocol = protocol_of(protocol)?;
            let mut added = None;
            machine.change(context, |machine| {
                may_change(machine)?;
                let item = read_forward(context, machine, protocol, host, guest)?;
                add_forward(context, machine, item)?;
                added = Some(item);
                Ok(())
            })?;
            let item = added.expect("set on Ok");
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
            machine.change(context, |machine| {
                may_change(machine)?;
                if !machine.forwards.contains(&item) {
                    return Err(Failure(format!("{} is not forwarded.", item.text())));
                }
                remove_forward(machine, &item);
                Ok(())
            })?;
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
