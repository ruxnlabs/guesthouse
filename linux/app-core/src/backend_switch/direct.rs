//! A switch that uses exactly the same files on both sides.

use super::*;
use crate::disk_image::header::QCOW2_MAGIC;
use crate::disk_image::whole::sync_folder;
use crate::native_limits::check_raw;
use std::io::Read;

/// A machine can always leave the experimental helper, even if it is no longer installed.
pub(crate) fn check_images(context: &Context, machine: &Machine, to: VmmBackend) -> Result<()> {
    if DiskFormat::of_main(machine) == DiskFormat::Qcow2 {
        if to == VmmBackend::Native {
            crate::qcow2::check(context, machine)?;
        }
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
    // A read-only probe must release QSD's shared locks before the exclusive holds below.
    if DiskFormat::of_main(machine) == DiskFormat::Qcow2 {
        check_images(context, machine, to)?;
    }
    after_probe(task, to)
}

fn after_probe(task: &mut Task, to: VmmBackend) -> Result<()> {
    let (context, machine) = (task.context, &task.machine);
    let mut setup = Setup::of(machine);
    let format = DiskFormat::of_main(machine);
    setup.backend = to;
    setup.disk_format = Some(format);
    let mut held = Vec::new();
    for disk in setup.disks() {
        let path = Path::new(disk);
        if format == DiskFormat::Raw {
            check_raw(path, &machine.backing_files)?;
        } else if !path.is_file() {
            return Err(Failure(format!("{disk} is not a regular disk file.")));
        }
        let locked = hold(path).map_err(|why| why.failure(path, DISK_IN_USE))?;
        cut::io()?;
        locked
            .open(path)
            .and_then(|file| file.sync_all())
            .map_err(|why| Failure(format!("{}: {why}", path.display())))?;
        held.push(locked);
    }
    if format == DiskFormat::Raw {
        check_images(context, machine, to)?;
    } else if to == VmmBackend::Native && !machine.vars.is_empty() {
        settings_to_raw(context, machine)?;
        crate::native_vmm::resolve_native_firmware_path(Path::new(&machine.vars), "UEFI NVRAM vars", false)?;
    }
    cut::io()?;
    sync_machine_files(context, machine)?;
    cut::io()?;
    let saved = put_on(context, machine, &setup);
    publish(task, saved.map(drop))?;
    // Only the committed backend can release a Windows virtio restriction. If interrupted here,
    // a later start stays on NVMe, which both backends can use.
    cut::io()?;
    backend_changes(context, &task.machine, to)?;
    cut::io()?;
    sync_folder(&task.machine.folder(context))?;
    Ok(write_log(context, &format!("{} now uses {} with the same disks", task.machine.id, to.as_str()))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend_switch::tests::{on_qemu, settings, task};
    use crate::testing::{Scratch, scratch_context};

    #[test]
    fn the_direct_switch_converts_qcow2_firmware_variables_before_publishing() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let before = on_qemu(&scratch, &context);
        assert!(looks_like_qcow2(Path::new(&before.vars)));
        let mut switching = task(&context, SWITCH_TASK);
        after_probe(&mut switching, VmmBackend::Native).unwrap();
        assert_eq!(fs::read(&before.vars).unwrap(), settings());
        assert_eq!(switching.machine.vmm_backend, VmmBackend::Native);
        assert_eq!(switching.machine.disk, before.disk);
    }
}
