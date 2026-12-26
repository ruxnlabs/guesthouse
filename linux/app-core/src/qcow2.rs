//! An opt-in bridge for existing qcow2 disks. The guest sees its usual controller. Only the
//! storage process can open an image, and its one NBD client is already connected at exec.

mod client;
mod jail;
mod owner;
mod programs;
pub(crate) use owner::{close_leftovers, force_close_leftovers};
mod server;
mod supervisor;
#[cfg(test)]
mod tests;

pub(crate) use supervisor::launch;
pub use supervisor::{RUN, run};

use crate::context::Context;
use crate::disk_image::backing::{BackingFile, checked_chain};
use crate::disk_image::format::DiskFormat;
use crate::failure::{Failure, Result};
use crate::machine::{MAX_DRIVES, Machine};
use crate::vmm_backend::VmmBackend;
use serde::{Deserialize, Serialize};
use std::path::Path;

const ENABLE: &str = "GUESTHOUSE_VMM_QCOW2";
const THROWAWAY: &str = "Throwaway with a native qcow2 disk needs GUESTHOUSE_VMM_QCOW2=1 \
    on x86-64 Linux. Start Guesthouse with that setting or use QEMU.";
pub(crate) const LOST: &str = "Guesthouse: the native VM or its qcow2 storage stopped unexpectedly.";
/// After the host drives (40 onwards) and scratch files (50 and 51), before the serial log (56).
pub(crate) const FIRST_FD: i32 = 52;

pub(crate) fn enabled() -> bool {
    cfg!(target_arch = "x86_64") && std::env::var(ENABLE).as_deref() == Ok("1")
}

/// Legacy native settings with a .qcow2 name mean an unfinished manual conversion. They must
/// not silently start using a helper when the user enables it for a different machine.
pub(crate) fn uses_helper(machine: &Machine) -> bool {
    machine.vmm_backend == VmmBackend::Native && machine.disk_format == Some(DiskFormat::Qcow2)
}

pub(crate) fn check_throwaway(machine: &Machine) -> Result<()> {
    if uses_helper(machine) && !enabled() {
        return Err(Failure::new(THROWAWAY));
    }
    Ok(())
}

pub(crate) fn problem(machine: &Machine) -> Option<String> {
    if !enabled() {
        if !uses_helper(machine) {
            return Some(format!(
                "The native backend cannot open this qcow2 disk directly. To make a raw copy and keep \
                 the current disk, run guesthouse-vm backend {} native --keep-old.",
                machine.id
            ));
        }
        return Some(format!(
            "The native qcow2 helper is off. Start Guesthouse with {ENABLE}=1 to try it, or use QEMU. \
             To make a raw copy and keep the current disk, run guesthouse-vm backend {} native --keep-old.",
            machine.id
        ));
    }
    programs::Programs::find().err().map(|why| why.0)
}

#[derive(Debug, Serialize, Deserialize)]
struct Image {
    path: String,
    backing: Vec<BackingFile>,
    #[serde(default)]
    read_only: bool,
}

impl Image {
    fn check(&self, share: &str) -> Result<()> {
        let path = Path::new(&self.path);
        if !path.is_file() {
            return Err(Failure(format!("{} is not a regular disk file.", path.display())));
        }
        if !crate::disk_image::header::looks_like_qcow2(path) {
            return Err(Failure(format!("{} is not a qcow2 disk.", path.display())));
        }
        // Catch the VMM's limit before a direct switch puts this machine on the native backend.
        if self.read_only
            && crate::disk_image::header::virtual_size(path)
                .is_some_and(|size| size > u64::from(crate::library::MAX_DISK_GIB) * crate::host::GIB)
        {
            return Err(Failure::new(
                "A native qcow2 throwaway can have a main disk up to 16 TiB. Use QEMU for a larger one.",
            ));
        }
        let chain = checked_chain(path, &self.backing)?;
        if !share.is_empty()
            && let Ok(shared) = std::fs::canonicalize(share)
        {
            for file in chain {
                if std::fs::canonicalize(&file)?.starts_with(&shared) {
                    return Err(Failure(format!(
                        "{} is in the shared folder. Move the backing file out of it first.",
                        file.display()
                    )));
                }
            }
        }
        Ok(())
    }
}

fn images(machine: &Machine) -> Result<Vec<Image>> {
    if let Some(why) = problem(machine) {
        return Err(Failure(why));
    }
    checked_images(machine)
}

fn checked_images(machine: &Machine) -> Result<Vec<Image>> {
    if machine.extra_disks.len() > MAX_DRIVES {
        return Err(Failure::new("Too many disks for the native backend."));
    }
    let read_only = machine.throwaway && !machine.installing;
    let mut images =
        vec![Image { path: machine.disk.clone(), backing: machine.backing_files.clone(), read_only }];
    for extra in &machine.extra_disks {
        if read_only {
            let mut protected =
                std::iter::once(&machine.disk).chain(machine.backing_files.iter().map(|b| &b.path));
            if protected.any(|path| crate::disk_users::is_same_file(path.as_ref(), extra.path.as_ref())) {
                return Err(Failure(format!(
                    "{} is part of the clean disk. Detach it as an extra disk first.",
                    extra.path
                )));
            }
        }
        images.push(Image { path: extra.path.clone(), backing: Vec::new(), read_only: false });
    }
    for image in &images {
        image.check(&machine.share)?;
    }
    Ok(images)
}

/// Exercise the actual jail, graph, QMP and listener without writing to any image. Checking for
/// the binaries alone would also accept a host that cannot create these namespaces.
pub(crate) fn check(context: &Context, machine: &Machine) -> Result<()> {
    let jail = context.paths.binary(crate::jailing::LAUNCHER);
    for image in images(machine)? {
        let (mut probe, client) =
            server::Server::start(&image, &jail, true, &owner::folder(context, machine)?)?;
        drop(client);
        probe.quit()?;
    }
    Ok(())
}
