//! Guesthouse's own disk for the setup's one boot (GHSETUP): the boot files on it, by path, and how
//! that boot is started from it. The machine boots it first (the document's `BootThis`), and the
//! system's EFI partition is left out of the disk the machine sees for that boot, so nothing in it
//! can write there. The disk takes the EFI partition's FAT serial, so the system's own `UUID=` line
//! for its EFI partition mounts the setup's disk in its place (at /boot, /efi or /boot/efi), where
//! the kernel's command line finds `guesthouse/setup-boot.sh`.

use super::entry::{Boot, GrubPlan, LOADER_CONF, SystemdBootPlan};
use guesthouse_hcs::schema::{Attachment, AttachmentType, ComputeSystem, UefiBootDevice, UefiBootEntry};

/// The entry's file, which systemd-boot names it by.
pub const SYSTEMD_BOOT_ENTRY: &str = "loader/entries/guesthouse-setup.conf";
/// The script the boot runs, on the setup's disk.
pub const BOOTSTRAP: &str = "guesthouse/setup-boot.sh";
/// Where UEFI firmware looks on a disk it's told to boot.
pub const FIRMWARE_LOADER: &str = "EFI/BOOT/BOOTX64.EFI";
/// The setup's disk's slot on the machine's SCSI controller, after the drive's disk in slot 0.
pub const SETUP_SLOT: u32 = 1;
const TITLE: &str = "Guesthouse setup (one time)";
/// After the setup, the machine powers off whether it worked or not: the host reads how it went
/// from the setup's disk.
const ACTIONS: &str = "systemd.run_success_action=poweroff systemd.run_failure_action=poweroff";
/// Words of the system's own command line left out of the setup's boot: one that picks a target
/// stops `systemd.run=` from running, and a quiet boot hides the setup's progress.
const LEFT_OUT: [&str; 4] = ["systemd.unit=", "quiet", "splash", "rhgb"];
const HEADER: &str = "# Guesthouse: the one boot, from Guesthouse's own disk (GHSETUP), that sets this system up as a\n\
                      # guest and then powers off. The system's EFI partition isn't changed.\n";

/// What a file on the setup's disk holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    /// A copy of this file on the system's EFI partition, read and never changed.
    Esp(String),
    Text(String),
}

/// Every boot file on the setup's disk, by its path there: the loader, its settings, and for
/// systemd-boot the kernel and initramfs images at the paths the entry names. `bootstrap` is
/// `setup-boot.sh`'s text.
pub fn setup_files(boot: &Boot, bootstrap: &str) -> Vec<(String, Content)> {
    let mut files = Vec::new();
    match boot {
        Boot::SystemdBoot(plan) => {
            files.push((FIRMWARE_LOADER.to_owned(), Content::Esp(plan.loader.clone())));
            files.push((LOADER_CONF.to_owned(), Content::Text(loader_conf())));
            files.push((SYSTEMD_BOOT_ENTRY.to_owned(), Content::Text(systemd_boot_entry(plan, boot))));
            for image in std::iter::once(&plan.linux).chain(&plan.initrds) {
                let path = image.trim_start_matches('/').to_owned();
                files.push((path.clone(), Content::Esp(path)));
            }
        }
        Boot::Grub(plan) => {
            files.push((FIRMWARE_LOADER.to_owned(), Content::Esp(plan.image.clone())));
            let text = grub_text(plan, boot);
            // Where the image's prefix says, and beside the loader, where Debian's and Ubuntu's
            // images also look.
            let mut menus = vec![format!("{}/grub.cfg", plan.prefix), "EFI/BOOT/grub.cfg".to_owned()];
            menus.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
            files.extend(menus.into_iter().map(|path| (path, Content::Text(text.clone()))));
        }
    }
    files.push((BOOTSTRAP.to_owned(), Content::Text(bootstrap.to_owned())));
    files
}

/// The command line's words that run the setup: `systemd.run=` and what follows it. systemd-boot
/// passes them as they are, so the command looks for the script where the system mounts its EFI
/// partition (now the setup's disk), and mounts the disk by its label if it's in none of them.
/// GRUB's words take no quotes, so the path is the one its distributions mount the partition on.
pub fn setup_words(boot: &Boot) -> String {
    let run = match boot {
        Boot::SystemdBoot(_) => {
            let mut tries: Vec<String> = ["/efi", "/boot", "/boot/efi"]
                .iter()
                .map(|at| format!("test -f {at}/{BOOTSTRAP} && exec /bin/sh {at}/{BOOTSTRAP}"))
                .collect();
            tries.push(format!(
                "mkdir -p /run/guesthouse-setup && mount LABEL={} /run/guesthouse-setup && exec /bin/sh /run/guesthouse-setup/{BOOTSTRAP}",
                super::SETUP_LABEL
            ));
            format!("systemd.run=\"/bin/sh -c '{}'\"", tries.join("; "))
        }
        Boot::Grub(_) => format!("systemd.run=/boot/efi/{BOOTSTRAP}"),
    };
    format!("{run} {ACTIONS}")
}

/// The system's own command line without what would stop the setup, with the setup's words after.
pub fn command_line(own: &str, boot: &Boot) -> String {
    let kept: Vec<&str> = own
        .split_whitespace()
        .filter(|word| {
            !LEFT_OUT.iter().any(|out| if out.ends_with('=') { word.starts_with(out) } else { word == out })
        })
        .collect();
    let mut line = kept.join(" ");
    if !line.is_empty() {
        line.push(' ');
    }
    line + &setup_words(boot)
}

/// The setup disk's loader.conf: its one entry, at once, with no menu.
pub fn loader_conf() -> String {
    let id = SYSTEMD_BOOT_ENTRY.rsplit('/').next().unwrap_or(SYSTEMD_BOOT_ENTRY);
    format!("{HEADER}default {id}\ntimeout 0\neditor no\n")
}

pub fn systemd_boot_entry(plan: &SystemdBootPlan, boot: &Boot) -> String {
    let mut text = format!("{HEADER}title   {TITLE}\nlinux   {}\n", plan.linux);
    for initrd in &plan.initrds {
        text.push_str(&format!("initrd  {initrd}\n"));
    }
    text.push_str(&format!("options {}\n", command_line(&plan.options, boot)));
    text
}

/// A grub.cfg that finds /boot as the system's own does, by its UUID, and boots its newest kernel
/// with the root by UUID and the setup's words. GRUB only reads that file system.
pub fn grub_text(plan: &GrubPlan, boot: &Boot) -> String {
    let GrubPlan { search, variable, boot_dir, root_uuid, subvolume, .. } = plan;
    let mut own = format!("root=UUID={} ro", root_uuid.as_deref().unwrap_or("unknown"));
    if let Some(subvolume) = subvolume {
        own.push_str(&format!(" rootflags=subvol={subvolume}"));
    }
    let options = command_line(&own, boot);
    let mut text = format!("{HEADER}set timeout=0\nset default=0\n");
    for module in ["part_gpt", "ext2", "btrfs", "xfs", "regexp"] {
        text.push_str(&format!("insmod {module}\n"));
    }
    text.push_str(&format!("{search}\nset gh_boot=(${variable}){boot_dir}\n"));
    text.push_str(&format!(
        "menuentry \"{TITLE}\" {{\n\
         \x20   if [ -f $gh_boot/vmlinuz ]; then\n\
         \x20       linux $gh_boot/vmlinuz {options}\n\
         \x20       initrd $gh_boot/initrd.img\n\
         \x20   else\n\
         \x20       # The last kernel by name that isn't a rescue one, and its initramfs.\n\
         \x20       for gh_kernel in $gh_boot/vmlinuz-*; do\n\
         \x20           if regexp --set=1:gh_found '/vmlinuz-([^/]*)$' \"$gh_kernel\"; then\n\
         \x20               if regexp rescue \"$gh_found\"; then true; else set gh_version=\"$gh_found\"; fi\n\
         \x20           fi\n\
         \x20       done\n\
         \x20       linux $gh_boot/vmlinuz-$gh_version {options}\n\
         \x20       if [ -f $gh_boot/initramfs-$gh_version.img ]; then\n\
         \x20           initrd $gh_boot/initramfs-$gh_version.img\n\
         \x20       else\n\
         \x20           initrd $gh_boot/initrd.img-$gh_version\n\
         \x20       fi\n\
         \x20   fi\n\
         }}\n"
    ));
    text
}

/// The machine's document for the setup's start: the setup's disk at `SETUP_SLOT` on its SCSI
/// controller, and the firmware told to boot that disk (`BootThis`) instead of its own order. A
/// start without the setup's disk doesn't call this, so its document is as it was.
pub fn boot_setup_disk(document: &mut ComputeSystem, path: &str) {
    let Some((controller, scsi)) = document.virtual_machine.devices.scsi.iter_mut().next() else { return };
    scsi.attachments.insert(
        SETUP_SLOT.to_string(),
        Attachment { r#type: AttachmentType::VirtualDisk, path: path.to_owned(), read_only: None },
    );
    let entry = UefiBootEntry {
        device_type: UefiBootDevice::ScsiDrive,
        device_path: Some(controller.clone()),
        disk_number: Some(SETUP_SLOT),
    };
    document.virtual_machine.chipset.uefi.get_or_insert_with(Default::default).boot_this = Some(entry);
}

/// The chosen partitions the machine sees in the setup's start: all but the EFI partition, which
/// the setup's disk stands in for. `kinds` is each partition's number and its type in
/// `partition_disk::kind`'s words.
pub fn served_partitions(chosen: &[u32], kinds: &[(u32, &str)]) -> Vec<u32> {
    chosen
        .iter()
        .copied()
        .filter(|number| !kinds.iter().any(|(other, kind)| other == number && *kind == "EFI system"))
        .collect()
}

/// Gives the FAT32 file system whose first `sectors` bytes these are the volume serial `serial`, in
/// its boot sector and in the boot sector's backup copy, when that's among them.
pub fn with_fat_serial(sectors: &mut [u8], serial: u32) -> Result<(), String> {
    if sectors.get(82..87) != Some(b"FAT32") {
        return Err("The setup's disk isn't FAT32.".into());
    }
    let word = |at: usize| u16::from_le_bytes([sectors[at], sectors[at + 1]]) as usize;
    let (sector, backup) = (word(11), word(50));
    sectors[67..71].copy_from_slice(&serial.to_le_bytes());
    let at = sector * backup + 67;
    if backup != 0 && backup != 0xFFFF && sectors.get(at - 67 + 82..at - 67 + 87) == Some(b"FAT32") {
        sectors[at..at + 4].copy_from_slice(&serial.to_le_bytes());
    }
    Ok(())
}
