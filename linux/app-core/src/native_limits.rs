//! What the native backend and the raw disks a machine has on it can't do, and the words for it. Each is
//! asked before anything is changed, so a machine that can't have something done to it stays as it was, and
//! never ends up with a disk its backend can't start from.

use crate::context::Context;
use crate::disk_image::format::DiskFormat;
use crate::failure::{Failure, Result};
use crate::linux::gpu_choice::{LinuxGpu, RunsOn, linux_gpu};
use crate::machine::{Kind, Machine};
use crate::native_vmm::{firmware_there, native_code, without_helper};
use crate::vmm_backend::{VMM_BACKEND_ENV, VmmBackend, find_native_vmm_binaries, runs_native};
use std::path::Path;

/// The native VMM's per-machine vCPU limit (`shared/vmm/src/machine/validate.rs`).
pub const MAX_VCPUS: u32 = 64;
/// The native VMM's per-machine whole-GiB RAM limit (`shared/vmm/src/layout.rs`: 255.25 GiB ceiling).
pub const MAX_RAM_GIB: u32 = 255;

pub const NO_SNAPSHOTS: &str = "This disk can't hold snapshots, as it is not a file.";
pub const NO_GROWING: &str = "This disk can't be made larger here, as it is not a file.";
const NOT_THIS_KIND: &str = "The native backend runs no macOS or Android machines.";
pub(crate) const UBUNTU_FIRMWARE: &str = "Ubuntu's guided install uses BIOS on QEMU and UEFI on the native \
    backend. To use the other backend, make a new Ubuntu machine on it.";
pub(crate) const UBUNTU_NETWORK: &str =
    "Ubuntu needs guesthouse-bus-helper for its network on the native backend.";
const NO_NEW_WINDOWS: &str = "GUESTHOUSE_VMM_BACKEND keeps Windows Setup from running on QEMU. Make and \
    install the machine without that variable, with --backend native.";
/// What always works where Windows Setup can't run on the native backend: an install through QEMU for the native
/// one would need the same helper and firmware.
pub(crate) const ON_QEMU: &str = "To make it on QEMU instead, unset GUESTHOUSE_VMM_WINDOWS_INSTALL and \
    GUESTHOUSE_VMM_BACKEND, and use --backend qemu.";
const NOT_FROM_DRIVE: &str = "The native backend starts a machine from its disk image only, and not from a \
    drive of this PC. guesthouse-vm set NAME system-drive none has it start from its image.";
const NO_PROGRAM: &str =
    "The native backend is not in this build of Guesthouse: guesthouse-vmm was not found.";
pub(crate) const NO_NETVSP_HELPER: &str = "The Hyper-V network card needs guesthouse-bus-helper.";

/// A machine that cannot switch backends needs the explanation without the suggestion to switch.
pub(crate) fn strip_qemu_hint(why: &str) -> String {
    [
        (", or use the QEMU backend for this machine.", "."),
        (", or use the QEMU backend.", "."),
        (" or use the QEMU backend.", "."),
        (" or the QEMU backend.", "."),
        (" Use the QEMU backend for this machine.", ""),
        (" or use QEMU instead.", "."),
        ("Use the QEMU backend for this machine, or turn its GPU off.", "Turn its GPU off."),
    ]
    .iter()
    .fold(why.to_owned(), |why, (offer, without)| why.replace(offer, without))
}

/// Whether `disk`, one of the machine's, is raw and something else than a file, such as a drive of this
/// PC's somebody wrote into the settings. One that is missing is somebody else's to say.
fn is_no_file(machine: &Machine, disk: &str) -> bool {
    DiskFormat::of(machine, disk) == DiskFormat::Raw
        && std::fs::metadata(disk).is_ok_and(|found| !found.is_file())
}

pub fn check_snapshots(machine: &Machine) -> Result<()> {
    if is_no_file(machine, &machine.disk) { Err(Failure::new(NO_SNAPSHOTS)) } else { Ok(()) }
}

/// Whether `disk`, one of the machine's, can grow.
pub fn check_growing(machine: &Machine, disk: &str) -> Result<()> {
    if is_no_file(machine, disk) { Err(Failure::new(NO_GROWING)) } else { Ok(()) }
}

/// Only consulted when making a machine. The install task and later starts use the saved adapter,
/// even if they were launched from a different environment.
pub fn direct_windows_install() -> bool {
    cfg!(target_arch = "x86_64") && std::env::var("GUESTHOUSE_VMM_WINDOWS_INSTALL").as_deref() == Ok("direct")
}

/// Don't save a choice the current environment would override at install or first start.
pub fn check_new(kind: Kind, native: bool) -> Result<()> {
    let Some(forced) = VmmBackend::from_env() else { return Ok(()) };
    if kind == Kind::Windows && native && !direct_windows_install() && forced == VmmBackend::Native {
        return Err(Failure::new(NO_NEW_WINDOWS));
    }
    if native != (forced == VmmBackend::Native) {
        let action = match kind {
            Kind::Linux => "install Ubuntu",
            Kind::Windows if native && direct_windows_install() => "install Windows directly",
            _ => "start this machine",
        };
        let backend = if native { "the native backend" } else { "QEMU" };
        return Err(Failure(format!("Unset {VMM_BACKEND_ENV} to {action} on {backend}.")));
    }
    Ok(())
}

/// What this PC lacks for native Ubuntu. The selected backend is checked separately by `check_new`.
pub fn new_ubuntu_problem(context: &Context) -> Option<String> {
    let ubuntu = Machine { kind: Kind::Linux, installing: true, tpm: false, ..Machine::new("", "", "", "") };
    check_native(context, &ubuntu).err().map(|refused| refused.0)
}

/// What this PC lacks for any other machine as it is made, of what no choice in making it changes. None in a
/// build without the native backend, which offers it for nothing.
pub fn new_machine_problem(context: &Context) -> Option<String> {
    let native = find_native_vmm_binaries(&context.paths)?;
    let new = Machine::new("", "", "", "");
    let refused = native.bus_helper.is_none().then(|| without_helper(context, &new).err()).flatten();
    refused.map(|refused| refused.0)
}

/// Refuses a vCPU count above what the native VMM supports before spawning helpers or the VMM.
pub(crate) fn check_vcpus(vcpus: u32) -> Result<()> {
    if vcpus > MAX_VCPUS {
        Err(Failure(format!(
            "The native backend runs at most {MAX_VCPUS} vCPUs, and this machine asks for {vcpus}. Lower \
             its cores to {MAX_VCPUS} or fewer, or use the QEMU backend."
        )))
    } else {
        Ok(())
    }
}

/// Why the machine's configured CPU count can't start on the native backend. When `entire_cpu` is on,
/// [`crate::cpu_placement`] caps the live vCPU count at [`MAX_VCPUS`] automatically.
pub fn vcpu_problem(machine: &Machine) -> Option<String> {
    if !runs_native(machine) || machine.entire_cpu() {
        return None;
    }
    check_vcpus(machine.cores).err().map(|refused| refused.0)
}

/// Refuses a RAM size above what the native VMM supports before spawning helpers or the VMM.
pub(crate) fn check_ram(ram_gib: u32) -> Result<()> {
    if ram_gib > MAX_RAM_GIB {
        Err(Failure(format!(
            "The native backend runs at most {MAX_RAM_GIB} GiB of RAM, and this machine asks for \
             {ram_gib} GiB. Lower its RAM to {MAX_RAM_GIB} GiB or less, or use the QEMU backend."
        )))
    } else {
        Ok(())
    }
}

/// Why the machine's configured RAM size can't start on the native backend. When `uses_startup_ram` is
/// on, the start chooses a size from the host budget (capped at 16 GiB).
pub fn ram_problem(machine: &Machine) -> Option<String> {
    if !runs_native(machine) || machine.uses_startup_ram() {
        return None;
    }
    check_ram(machine.ram_gib).err().map(|refused| refused.0)
}

/// Refuses a machine set to start from a drive of this PC, whose image must not start in its place.
pub(crate) fn check_start_disk(machine: &Machine) -> Result<()> {
    if machine.starts_from_drive() { Err(Failure::new(NOT_FROM_DRIVE)) } else { Ok(()) }
}

/// Whether the native backend can run a machine like this one here, whatever format its disks are in now.
pub fn check_native(context: &Context, machine: &Machine) -> Result<()> {
    if machine.macos() || machine.android() {
        return Err(Failure::new(NOT_THIS_KIND));
    }
    if machine.kind == Kind::Linux && !cfg!(target_arch = "x86_64") {
        return Err(Failure::new("Ubuntu's guided install on the native backend needs an x86-64 PC."));
    }
    check_start_disk(machine)?;
    if !machine.entire_cpu() {
        check_vcpus(machine.cores)?;
    }
    if !machine.uses_startup_ram() {
        check_ram(machine.ram_gib)?;
    }
    let native = find_native_vmm_binaries(&context.paths).ok_or_else(|| Failure::new(NO_PROGRAM))?;
    if machine.kind == Kind::Linux && native.bus_helper.is_none() {
        return Err(Failure::new(UBUNTU_NETWORK));
    }
    if machine.kind == Kind::Linux && machine.installing && !context.paths.firmware.vars.is_file() {
        return Err(Failure::new(
            "The UEFI firmware settings are missing. Install ovmf, which Fedora calls edk2-ovmf.",
        ));
    }
    crate::native_vmm::net::check_selected_card(machine, native.bus_helper.is_some())?;
    if native.bus_helper.is_none() {
        without_helper(context, machine)?;
    }
    // Any start can end up without the GPU, and then takes this one.
    firmware_there(native_code(&context.paths.firmware, machine.tpm, false)?)?;
    // Guided Ubuntu boots without a GPU when the worker or card isn't available here.
    if machine.kind == Kind::Linux {
        return Ok(());
    }
    // A machine doesn't lose its GPU by a move. One that has none here on QEMU either starts there as well.
    match linux_gpu(context, machine, RunsOn::Native(Some(&native))) {
        LinuxGpu::Off { why, card_is_here: true } => Err(Failure(why.detail)),
        _ => Ok(()),
    }
}

/// An install writes over the disk, so whether it can start at all is asked first.
pub fn check_install(context: &Context, machine: &Machine) -> Result<()> {
    if let Some(problem) = disk_problem(machine) {
        return Err(Failure(problem));
    }
    if runs_native(machine) {
        check_native(context, machine)?;
    }
    check_opens(context, machine)
}

/// What the start after it opens, and what [`crate::library::make_disk`] reads once the old disk is gone.
fn check_opens(context: &Context, machine: &Machine) -> Result<()> {
    if let Some((problem, fix)) = crate::setup::checks::kvm_problem(context) {
        return Err(Failure(format!("{problem} {fix}")));
    }
    // Windows gets a TPM as its install begins.
    let has_keys = machine.tpm || machine.kind == Kind::Windows;
    let firmware = &context.paths.firmware;
    let vars = if has_keys { &firmware.vars_secure } else { &firmware.vars };
    match std::fs::File::open(vars) {
        Err(why) if !machine.vars.is_empty() => Err(Failure(format!(
            "The UEFI firmware settings can't be read: {}: {why}. Install ovmf, which Fedora calls edk2-ovmf.",
            vars.display()
        ))),
        _ => Ok(()),
    }
}

/// An override must not move Windows onto the other backend's virtio device, even during
/// a start that begins on NVMe.
pub fn disk_problem(machine: &Machine) -> Option<String> {
    let native = VmmBackend::from_env().unwrap_or(machine.vmm_backend) == VmmBackend::Native;
    disk_problem_on(machine, native)
}

/// What to say of a machine that was put on `backend` by a program whose environment has its next start
/// refused. The change itself isn't: going back can be the only way to a machine that starts.
pub fn override_note(backend: VmmBackend) -> Option<String> {
    let forced = VmmBackend::from_env()?;
    ((forced == VmmBackend::Native) != (backend == VmmBackend::Native)).then(|| {
        format!("A start is refused while {VMM_BACKEND_ENV} is set to {}. Unset it first.", forced.as_str())
    })
}

pub(crate) fn disk_problem_on(machine: &Machine, native: bool) -> Option<String> {
    if native != runs_native(machine) {
        if machine.kind == Kind::Linux {
            return Some(format!("Unset {VMM_BACKEND_ENV} to start this machine. {UBUNTU_FIRMWARE}"));
        }
        return Some(format!(
            "{VMM_BACKEND_ENV} selects a different backend from the machine's settings. Unset it and \
             switch the machine while it is shut down."
        ));
    }
    if native
        && machine.kind == Kind::Linux
        && (machine.vars.is_empty() || DiskFormat::of_main(machine) != DiskFormat::Raw)
    {
        return Some("Ubuntu needs its raw disk and UEFI settings on the native backend.".to_owned());
    }
    if native && crate::qcow2::uses_helper(machine) {
        return crate::qcow2::problem(machine);
    }
    let extra = machine.extra_disks.iter().map(|disk| disk.path.as_str());
    let main = (!machine.starts_from_drive()).then_some(machine.disk.as_str());
    for disk in main.into_iter().chain(extra).filter(|disk| !disk.is_empty()) {
        if native && DiskFormat::of(machine, disk) == DiskFormat::Qcow2 {
            return Some(format!(
                "{disk} is a qcow2 disk, and the native backend takes raw ones. To keep this disk and \
                 write a raw copy, run guesthouse-vm set {} backend native --keep-old.",
                machine.id
            ));
        }
    }
    None
}

/// What the file of a disk made for this machine is called, after `disk` or `disk-2`.
pub(crate) fn disk_ending(machine: &Machine) -> &'static str {
    if DiskFormat::for_new(machine) == DiskFormat::Raw { ".raw" } else { ".qcow2" }
}

/// QEMU sees a raw disk as data, including its first sector. Never parse that sector for a
/// backing name, even in a throwaway run or when checking what the jail may grant.
pub(crate) fn check_raw(path: &Path, backing: &[crate::disk_image::backing::BackingFile]) -> Result<()> {
    if !backing.is_empty() {
        return Err(Failure(format!("A raw disk cannot have backing files: {}.", path.display())));
    }
    let found = std::fs::metadata(path).map_err(|why| Failure(format!("{}: {why}", path.display())))?;
    if !found.is_file() || found.len() == 0 || !found.len().is_multiple_of(512) {
        return Err(Failure(format!("{} is not a regular file of whole sectors.", path.display())));
    }
    Ok(())
}

/// Whether the file is one a raw disk can be: whole sectors, and not a qcow2 by its name or its start.
pub(crate) fn raw_problem(path: &Path) -> Option<String> {
    const SECTOR_BYTES: u64 = 512;
    let named_qcow2 = path.extension().is_some_and(|name| name.eq_ignore_ascii_case("qcow2"));
    if named_qcow2 || crate::disk_image::header::looks_like_qcow2(path) {
        return Some(format!("{} is a qcow2 disk, and this machine's disks are raw.", path.display()));
    }
    let length = std::fs::metadata(path).map_or(0, |found| found.len());
    (length == 0 || !length.is_multiple_of(SECTOR_BYTES))
        .then(|| format!("{} is not a raw disk: its size is not a whole number of sectors.", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Scratch, scratch_context};
    use crate::vmm_backend::VmmBackend;

    fn native(disk: &str) -> Machine {
        Machine { vmm_backend: VmmBackend::Native, ..Machine::new("vm", "VM", disk, "/v") }
    }

    #[test]
    fn an_override_cannot_move_a_machine_even_with_a_shared_disk_format() {
        for virtio_disk in [true, false] {
            let vm = Machine { disk_format: Some(DiskFormat::Raw), virtio_disk, ..native("/m/disk.raw") };
            assert!(disk_problem_on(&vm, false).unwrap().contains(VMM_BACKEND_ENV));
            let qemu = Machine { vmm_backend: VmmBackend::Qemu, ..vm };
            assert!(disk_problem_on(&qemu, true).unwrap().contains(VMM_BACKEND_ENV));
            assert_eq!(disk_problem_on(&qemu, false), None);
        }
    }

    #[test]
    fn the_firmware_used_to_install_ubuntu_cannot_be_overridden_on_start() {
        let ubuntu = Machine { kind: Kind::Linux, ..native("/m/disk.raw") };
        assert_eq!(disk_problem_on(&ubuntu, true), None);
        let refused = disk_problem_on(&ubuntu, false).unwrap();
        assert!(refused.contains(VMM_BACKEND_ENV) && refused.contains(UBUNTU_FIRMWARE), "{refused}");
        let no_vars = Machine { vars: String::new(), ..ubuntu };
        assert!(disk_problem_on(&no_vars, true).unwrap().contains("UEFI"));
    }

    #[test]
    fn only_a_raw_disk_that_is_no_file_is_held_back() {
        let scratch = Scratch::new();
        let raw = native(&scratch.write("disk.raw", vec![0; 512]).display().to_string());
        let device = native("/dev/null");
        let gone = native("/nowhere/disk.raw");
        for machine in [&raw, &gone, &Machine { vmm_backend: VmmBackend::Qemu, ..device.clone() }] {
            assert_eq!(check_snapshots(machine), Ok(()));
            assert_eq!(check_growing(machine, &machine.disk), Ok(()));
        }
        assert_eq!(check_snapshots(&device).unwrap_err().0, NO_SNAPSHOTS);
        assert_eq!(check_growing(&device, &device.disk).unwrap_err().0, NO_GROWING);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn native_ubuntu_needs_a_network_helper_and_the_firmware_before_it_replaces_a_disk() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        crate::testing::with_native_backend(&scratch, &context);
        crate::testing::without_bus_helper(&scratch);
        let ubuntu = Machine { kind: Kind::Linux, installing: true, tpm: false, ..native("/m/disk.raw") };
        assert_eq!(new_ubuntu_problem(&context).as_deref(), Some(UBUNTU_NETWORK));
        assert_eq!(check_install(&context, &ubuntu).unwrap_err().0, UBUNTU_NETWORK);
        scratch.program("program/guesthouse-bus-helper", "#!/bin/sh\nexit 1\n");
        assert_eq!(new_ubuntu_problem(&context), None);
        check_install(&context, &ubuntu).unwrap();
        std::fs::remove_file(&context.paths.firmware.vars).unwrap();
        assert!(new_ubuntu_problem(&context).unwrap().contains("firmware"));
        assert!(check_install(&context, &ubuntu).unwrap_err().0.contains("firmware"));
    }

    #[test]
    fn a_machine_that_needs_the_bus_helper_goes_to_no_backend_without_it() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        assert_eq!(new_machine_problem(&context), None, "a build without the backend offers nothing");
        crate::testing::with_native_backend(&scratch, &context);
        assert_eq!(new_machine_problem(&context), None);
        crate::testing::without_bus_helper(&scratch);
        let usual = Machine { kind: Kind::Plain, ..native("/m/disk.raw") };
        let why = check_native(&context, &usual).unwrap_err().0;
        assert!(why.contains("guesthouse-bus-helper"), "{why}");
        assert_eq!(new_machine_problem(&context), Some(why.clone()));
        let on_qemu = Machine { vmm_backend: VmmBackend::Qemu, ..usual.clone() };
        assert_eq!(crate::backend_switch::check_to_native(&context, &on_qemu).unwrap_err().0, why);
        // The way out it names.
        check_native(&context, &Machine { start_without_jail: true, ..usual.clone() }).unwrap();
        let alone = Machine { network_mode: crate::network::Mode::None, sound: false, ..usual };
        check_native(&context, &alone).unwrap();
    }

    #[test]
    fn an_install_that_could_not_start_leaves_the_disk_there_is() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        for kind in [Kind::Windows, Kind::Linux] {
            let machine =
                Machine { kind, installing: true, ..Machine::new("vm", "VM", "/m/disk.qcow2", "/v") };
            check_install(&context, &machine).unwrap();
            let no_kvm = Context { kvm: scratch.path("no-kvm"), ..context.clone() };
            assert!(check_install(&no_kvm, &machine).unwrap_err().0.contains("no-kvm does not exist"));
            let mut no_vars = context.clone();
            let vars = &mut no_vars.paths.firmware;
            *(if kind == Kind::Windows { &mut vars.vars_secure } else { &mut vars.vars }) =
                scratch.path("gone");
            let why = check_install(&no_vars, &machine).unwrap_err().0;
            assert!(why.contains("gone") && why.contains("Install ovmf"), "{why}");
            // QEMU's Ubuntu starts by BIOS, with no such settings.
            check_install(&no_vars, &Machine { vars: String::new(), ..machine }).unwrap();
        }
    }

    #[test]
    fn the_native_backend_is_offered_where_it_can_start_the_machine() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = Machine { kind: Kind::Plain, ..native("/m/disk.raw") };
        assert_eq!(check_native(&context, &machine).unwrap_err().0, NO_PROGRAM);
        crate::testing::with_native_backend(&scratch, &context);
        check_native(&context, &machine).unwrap();
        let drive = Some(crate::machine::SystemDrive::new("ata-Drive_1", "table"));
        let on_drive = Machine { system_drive: drive, ..machine.clone() };
        assert_eq!(check_native(&context, &on_drive).unwrap_err().0, NOT_FROM_DRIVE);
        let with_pci = Machine { pci_devices: vec!["0000:31:00.3".into()], ..machine.clone() };
        check_native(&context, &with_pci).unwrap();
        let mac = Machine { opencore: "/m/opencore.qcow2".into(), ..machine.clone() };
        assert_eq!(check_native(&context, &mac).unwrap_err().0, NOT_THIS_KIND);
        let too_many = Machine { cores: MAX_VCPUS + 1, ..machine.clone() };
        assert!(check_native(&context, &too_many).unwrap_err().0.contains("at most 64 vCPUs"));
        assert!(vcpu_problem(&too_many).is_some());
        let mut full_cpu = too_many.clone();
        full_cpu.cpu_placement.entire_cpu = true;
        check_native(&context, &full_cpu).unwrap();
        assert_eq!(vcpu_problem(&full_cpu), None);
        let too_much_ram = Machine { ram_gib: MAX_RAM_GIB + 1, ..machine.clone() };
        let ram_refused = check_native(&context, &too_much_ram).unwrap_err().0;
        assert!(ram_refused.contains("at most 255 GiB") && ram_refused.contains("QEMU"), "{ram_refused}");
        assert!(ram_problem(&too_much_ram).is_some());
        let at_ram_cap = Machine { ram_gib: MAX_RAM_GIB, ..machine.clone() };
        check_native(&context, &at_ram_cap).unwrap();
        assert_eq!(ram_problem(&at_ram_cap), None);
        let mut auto_ram = Machine { kind: Kind::Windows, automatic_ram: true, ..too_much_ram };
        auto_ram.installing = false;
        assert_eq!(ram_problem(&auto_ram), None);
        let mut fedora = context.clone();
        fedora.paths.firmware.code = scratch.write("firmware/CODE.qcow2", b"QFI\xfb");
        assert!(check_native(&fedora, &machine).unwrap_err().0.contains("raw .fd"));
        scratch.write("firmware/CODE.fd", "code");
        check_native(&fedora, &machine).unwrap();
    }

    #[test]
    fn a_disk_the_backend_can_not_read_is_named_before_a_start() {
        assert_eq!(disk_problem(&native("/m/disk.raw")), None);
        assert_eq!(disk_problem(&Machine::new("vm", "VM", "/m/disk.raw", "/v")), None, "QEMU's are qcow2");
        let mut moved = native("/m/disk.raw");
        moved.extra_disks = vec![crate::machine::ExtraDisk::attached("/m/disk-2.qcow2".into())];
        let said = disk_problem(&moved).unwrap();
        assert!(
            said.starts_with("/m/disk-2.qcow2 is a qcow2 disk") && said.contains("set vm backend native")
        );
    }
}
