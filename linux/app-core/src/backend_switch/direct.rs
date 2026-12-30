//! A switch that uses exactly the same files on both sides.

use super::*;
use crate::disk_image::header::QCOW2_MAGIC;
use crate::disk_image::whole::sync_folder;
use crate::native_limits::check_raw;
use std::io::Read;

/// A future native qcow2 reader would have to be available for this machine before any change.
pub(crate) fn check_images(machine: &Machine, to: VmmBackend) -> Result<()> {
    if DiskFormat::of_main(machine) == DiskFormat::Qcow2 {
        if to == VmmBackend::Native {
            return Err(Failure(format!(
                "The native backend cannot open this qcow2 disk directly. To make a raw copy and keep \
                 the current disk, run guesthouse-vm backend {} native --keep-old.",
                machine.id
            )));
        }
        // Pinning a legacy `auto` machine to QEMU.
        return Ok(());
    }
    // QEMU already uses raw VARS with a raw disk. A header the guest wrote must never
    // cause a conversion. Apply the same firmware check as the native start instead.
    if to == VmmBackend::Native && !machine.vars.is_empty() {
        let vars = Path::new(&machine.vars);
        fs::File::open(vars).map_err(|why| Failure(format!("{}: {why}", vars.display())))?;
        crate::native_vmm::resolve_native_firmware_path(vars, "UEFI NVRAM vars", false)?;
    }
    for disk in Setup::of(machine).disks() {
        let path = Path::new(disk);
        check_raw(path, &machine.backing_files)?;
        if to == VmmBackend::Native {
            let mut magic = [0; QCOW2_MAGIC.len()];
            fs::File::open(path)?.read_exact(&mut magic)?;
            let named_qcow2 = |p: &Path| p.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("qcow2"));
            if magic == QCOW2_MAGIC
                || named_qcow2(path)
                || named_qcow2(&fs::canonicalize(path)?)
                || fs::read_link(path).is_ok_and(|target| named_qcow2(&target))
            {
                return Err(Failure(format!(
                    "The native backend refuses a raw disk with a qcow2 name or header: {disk}."
                )));
            }
        }
    }
    Ok(())
}

pub(super) fn switch(task: &mut Task, to: VmmBackend) -> Result<()> {
    let (context, machine) = (task.context, &task.machine);
    let mut setup = Setup::of(machine);
    let format = DiskFormat::of_main(machine);
    setup.backend = to;
    setup.disk_format = Some(format);
    let mut held = Vec::new();
    if format == DiskFormat::Raw {
        for disk in setup.disks() {
            let path = Path::new(disk);
            check_raw(path, &machine.backing_files)?;
            let locked = hold(path).map_err(|why| why.failure(path, DISK_IN_USE))?;
            cut::io()?;
            locked.open(path)?.sync_all()?;
            held.push(locked);
        }
    }
    check_images(machine, to)?;
    cut::io()?;
    sync_machine_files(context, machine)?;
    cut::io()?;
    let next = as_saved(context, machine, &setup)?;
    publish(task, next.save_disks(context))?;
    // Only the committed backend can release a Windows virtio restriction. If interrupted here,
    // a later start stays on NVMe, which both backends can use.
    cut::io()?;
    backend_changes(context, &task.machine, to)?;
    cut::io()?;
    sync_folder(&task.machine.folder(context))?;
    Ok(write_log(context, &format!("{} now uses {} with the same disks", task.machine.id, to.as_str()))?)
}
