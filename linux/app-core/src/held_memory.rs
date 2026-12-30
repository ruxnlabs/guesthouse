//! Who holds a slot's guest memory, and how much of the PC's RAM each slot's memory takes, read from
//! `/proc`. The memory has no file now, so it's found by its memfd's name, which is the same for
//! every install: a clone or a test run can hold a slot's while this install's VM is off. A file in
//! `/dev/shm` of the same name, from a version before the memfds, counts as well.
//!
//! A native VMM closes its descriptors and maps to every other process. The daemon beside a GPU machine
//! still shows the memory; for a machine with no daemon, what the VMM has in RAM is read from its status.

use crate::context::Context;
use crate::machine::sorted_names;
use crate::processes::{Qemu, running_vms};
use crate::slots;
use guesthouse_daemon::handover::{Part, shown_file_name};
use guesthouse_daemon::slot::Slot;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::MetadataExt;

/// The size of the blocks `st_blocks` counts.
const FILE_BLOCK: u64 = 512;
/// What follows a deleted file's path in `/proc/PID/maps`.
const DELETED: &str = " (deleted)";
/// The fields of a `maps` line before its path: addresses, permissions, offset, device and inode.
const MAPS_FIELDS: usize = 5;
const INODE_FIELD: usize = 4;
/// The line of `/proc/PID/status` with the memory in RAM that only the process has, in KiB.
const OWN_IN_RAM: &str = "RssAnon:";
/// The line with the memory in RAM that it shares.
const SHARED_IN_RAM: &str = "RssShmem:";
/// A native VMM with one of these has its guest's RAM as shared memory, for the process it names.
const SHARES_ITS_RAM: [&[u8]; 3] = [b"--ram-fd", b"--nvfwd-sock", b"--virgl-sock"];
const SHARES_WITH_DAEMON: &[u8] = b"--gpupv-";
/// The size of the swap disk that a native VMM keeps in its own memory, in MiB.
const SWAP_IN_RAM: &[u8] = b"--ram-swap-mb";
const KIB: u64 = 1 << 10;

fn pids(context: &Context) -> Vec<u32> {
    sorted_names(&context.memory_holders).iter().filter_map(|name| name.parse().ok()).collect()
}

/// What a `maps` line ends with when it maps this slot's memory, now or from an older version.
fn shown_names(context: &Context, slot: Slot) -> Vec<String> {
    let mut names = Vec::new();
    for part in Part::ALL {
        names.push(part.shown_as(slot));
        let old = context.paths.shared_file(part.word(), slot).display().to_string();
        names.push(format!("{old}{DELETED}"));
        names.push(old);
    }
    names
}

/// The inode of what a `maps` line maps, if its path is one of these.
fn mapped_inode(line: &str, names: &[String]) -> Option<u64> {
    let mut fields = line.splitn(MAPS_FIELDS + 1, ' ');
    let inode = fields.clone().nth(INODE_FIELD)?.parse().ok()?;
    let path = fields.nth(MAPS_FIELDS)?.trim_start();
    names.iter().any(|name| name == path).then_some(inode)
}

/// Each process with some of this slot's memory mapped, with the inode of what it maps.
pub fn holders(context: &Context, slot: Slot) -> Vec<(u32, u64)> {
    let names = shown_names(context, slot);
    let mut found = Vec::new();
    for pid in pids(context) {
        // It has gone, or belongs to another user.
        let Ok(maps) = fs::read(context.memory_holders.join(pid.to_string()).join("maps")) else { continue };
        let maps = String::from_utf8_lossy(&maps);
        if let Some(inode) = maps.lines().find_map(|line| mapped_inode(line, &names)) {
            found.push((pid, inode));
        }
    }
    found
}

/// The slot a memfd of ours is for, from the last part of its link.
fn slot_of_memfd(file_name: &str) -> Option<Slot> {
    let is_named = |slot: &Slot| Part::ALL.iter().any(|part| shown_file_name(&part.name(*slot)) == file_name);
    slots::all().find(is_named)
}

/// The word after `option`, the last one if it's there more than once, as the VMM reads it.
fn value_of<'a>(vm: &'a Qemu, option: &[u8]) -> Option<&'a [u8]> {
    vm.words.windows(2).rfind(|pair| pair[0] == option).map(|pair| pair[1].as_slice())
}

/// How much of its guest's RAM a native VMM has in RAM, in bytes. The kernel lets anyone read the status, also
/// of a process whose descriptors and maps it shows nobody.
///
/// What isn't sure to be the guest's RAM is left out: the rest of that RAM is kept free for the guest, so to
/// count too much would give the same memory away twice.
fn guest_ram_in_ram(context: &Context, vm: &Qemu) -> Option<u64> {
    let status = fs::read_to_string(context.processes.join(vm.seen.pid.to_string()).join("status")).ok()?;
    let bytes = |name| {
        let size = status.lines().find_map(|line| line.strip_prefix(name))?;
        size.split_whitespace().next()?.parse::<u64>().ok()?.checked_mul(KIB)
    };
    let shared = bytes(SHARED_IN_RAM);
    let shares = value_of(vm, b"--huge-pages") == Some(b"off")
        || vm
            .words
            .iter()
            .any(|w| SHARES_ITS_RAM.contains(&w.as_slice()) || w.starts_with(SHARES_WITH_DAEMON));
    if shares {
        return shared;
    }
    // The swap disk is on the same line, and only the VMM knows how full it is.
    let swap = value_of(vm, SWAP_IN_RAM)
        .map_or(Some(0), |mib| std::str::from_utf8(mib).ok()?.parse::<u64>().ok()?.checked_mul(KIB * KIB));
    let own = bytes(OWN_IN_RAM).map(|own| own.saturating_sub(swap.unwrap_or(u64::MAX)));
    // A VMM from before it had RAM of its own shares it always.
    own.max(shared)
}

/// How much RAM each slot's memory takes now, in bytes, by slot number: what has been written to it
/// or claimed, and not its size. A memfd counts once, however many processes have it open.
pub fn memory_used(context: &Context) -> BTreeMap<u8, u64> {
    let mut used = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for pid in pids(context) {
        let folder = context.memory_holders.join(pid.to_string()).join("fd");
        for name in sorted_names(&folder) {
            let link = folder.join(name);
            let Ok(target) = fs::read_link(&link) else { continue };
            let file_name = target.file_name().unwrap_or_default().to_string_lossy();
            let Some(slot) = slot_of_memfd(&file_name) else { continue };
            // The link leads to the memfd itself, whatever its target says.
            let Ok(found) = fs::metadata(&link) else { continue };
            if seen.insert(found.ino()) {
                *used.entry(slot.number()).or_default() += found.blocks() * FILE_BLOCK;
            }
        }
    }
    for slot in slots::all() {
        for part in Part::ALL {
            if let Ok(found) = fs::metadata(context.paths.shared_file(part.word(), slot))
                && seen.insert(found.ino())
            {
                *used.entry(slot.number()).or_default() += found.blocks() * FILE_BLOCK;
            }
        }
    }
    for (slot, vm) in running_vms(context) {
        if vm.is_native_vmm()
            && !used.contains_key(&slot)
            && let Some(bytes) = guest_ram_in_ram(context, &vm)
        {
            used.insert(slot, bytes);
        }
    }
    used
}

/// What the other slots' memory takes, in bytes: what this slot's machine can't have.
pub fn used_by_others(context: &Context, slot: Slot) -> u64 {
    memory_used(context).iter().filter(|(number, _)| **number != slot.number()).map(|(_, bytes)| bytes).sum()
}

#[cfg(test)]
pub mod stand_in {
    use crate::context::Context;
    use crate::testing::Scratch;
    use std::fs;
    use std::os::unix::fs::symlink;

    /// A process holding a memfd of this name with this many bytes in it. The link goes to a file of
    /// the memfd's shown name, as the kernel's does.
    pub fn holds_memfd(context: &Context, scratch: &Scratch, pid: u32, shown: &str, bytes: usize) {
        let file = scratch.path(&format!("memfds/{pid}/{}", shown.trim_start_matches('/')));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, vec![1; bytes]).unwrap();
        let folder = context.memory_holders.join(pid.to_string()).join("fd");
        fs::create_dir_all(&folder).unwrap();
        let number = fs::read_dir(&folder).unwrap().count() + 3;
        symlink(&file, folder.join(number.to_string())).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::stand_in::holds_memfd;
    use super::*;
    use crate::processes::stand_in::fake_process;
    use crate::testing::{Scratch, scratch_context};
    use std::os::unix::fs::symlink;

    const MIB: usize = 1 << 20;

    #[test]
    fn a_maps_line_counts_only_for_its_own_names() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let names = shown_names(&context, slots::number(1));
        let line = |path: &str| format!("7f0000000000-7f0400000000 rw-s 00000000 00:01 4242     {path}");
        assert_eq!(mapped_inode(&line("/memfd:gpupv-iomem-1 (deleted)"), &names), Some(4242));
        assert_eq!(mapped_inode(&line("/memfd:gpupv-iomem (deleted)"), &names), None, "slot 0's");
        assert_eq!(mapped_inode(&line("/memfd:gpupv-iomem-12 (deleted)"), &names), None);
        let old = context.paths.shared_file("ram", slots::number(1)).display().to_string();
        assert_eq!(mapped_inode(&line(&format!("{old} (deleted)")), &names), Some(4242));
        assert_eq!(mapped_inode("7f00-7f01 r--p 00000000 00:00 0", &names), None);
    }

    #[test]
    fn a_memfd_counts_once_for_its_slot_by_what_it_holds() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        holds_memfd(&context, &scratch, 100, "/memfd:gpupv-ram-2 (deleted)", MIB);
        holds_memfd(&context, &scratch, 100, "/memfd:gpupv-iomem-2 (deleted)", MIB);
        holds_memfd(&context, &scratch, 101, "/memfd:gpupv-ram (deleted)", 2 * MIB);
        holds_memfd(&context, &scratch, 102, "/memfd:something-else (deleted)", 4 * MIB);
        // The daemon has QEMU's memfd too, which must not count twice.
        let fd = context.memory_holders.join("103/fd");
        fs::create_dir_all(&fd).unwrap();
        symlink(fs::read_link(context.memory_holders.join("100/fd/3")).unwrap(), fd.join("12")).unwrap();
        let used = memory_used(&context);
        let at_least = |slot: u8, bytes: usize| used.get(&slot).is_some_and(|found| *found >= bytes as u64);
        assert!(at_least(2, 2 * MIB) && used[&2] < 3 * MIB as u64, "{used:?}");
        assert!(at_least(0, 2 * MIB), "{used:?}");
        assert_eq!(used.len(), 2, "nothing of anyone else's: {used:?}");
        assert_eq!(used_by_others(&context, slots::number(2)), used[&0]);
    }

    #[test]
    fn an_old_versions_file_in_shared_memory_still_takes_ram() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        fs::write(context.paths.shared_file("ram", slots::number(3)), vec![1; MIB]).unwrap();
        assert!(memory_used(&context)[&3] >= MIB as u64);
    }

    /// A native VMM in slot 1, whose descriptors and maps can't be read, with this much shared memory in RAM.
    fn native_vmm(context: &Context, scratch: &Scratch, pid: u32, mib: u64) {
        native_vmm_with(context, scratch, pid, &[], [9000, mib << 10]);
    }

    /// The same with these options as well, and with so much memory of its own and shared, in KiB.
    fn native_vmm_with(
        context: &Context,
        scratch: &Scratch,
        pid: u32,
        options: &[&str],
        [own, shared]: [u64; 2],
    ) {
        let run = context.paths.run_folder(slots::number(1)).display().to_string();
        let words = ["/opt/guesthouse-vmm", "--run-dir", &run, "--memory-mb", "4096"];
        fake_process(context, pid, &[&words[..], options].concat(), &[], "");
        fs::remove_file(context.processes.join(format!("{pid}/maps"))).unwrap();
        let status =
            format!("Name:\tguesthouse-vmm\nRssAnon:\t{own:>8} kB\nRssShmem:\t{shared:>8} kB\nThreads:\t9\n");
        scratch.write(&format!("proc/{pid}/status"), status);
    }

    #[test]
    fn a_native_vmm_that_shows_no_descriptor_still_counts_with_what_it_has_in_ram() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        native_vmm(&context, &scratch, 200, 3072);
        assert_eq!(memory_used(&context), BTreeMap::from([(1, 3 << 30)]));
        assert_eq!(used_by_others(&context, slots::first()), 3 << 30);
        assert_eq!(used_by_others(&context, slots::number(1)), 0, "its own memory");
    }

    #[test]
    fn a_native_vmms_ram_counts_as_well_when_it_shares_it_with_nobody() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        native_vmm_with(&context, &scratch, 200, &[], [3 << 20, 64]);
        assert_eq!(memory_used(&context), BTreeMap::from([(1, 3 << 30)]));
    }

    #[test]
    fn what_may_not_be_the_guests_ram_is_not_taken_for_it() {
        let swap = ["--ram-swap-mb", "2048"];
        let cases: [(&[&str], [u64; 2], u64); 10] = [
            // Shared for certain, and the swap disk is on the other line.
            (&["--huge-pages", "off", "--ram-swap-mb", "2048"], [2 << 20, 1 << 20], 1 << 30),
            (&["--ram-fd", "13"], [3 << 20, 1 << 20], 1 << 30),
            (&["--virgl-sock", "/run/v"], [3 << 20, 1 << 20], 1 << 30),
            (&["--gpupv-vgpu-sock", "/run/g"], [3 << 20, 1 << 20], 1 << 30),
            // Its own, of which the swap disk can have as much as it is large.
            (&swap, [3 << 20, 64], 1 << 30),
            (&swap, [1 << 20, 64], 64 << 10),
            (&["--ram-swap-mb", "much"], [3 << 20, 64], 64 << 10),
            // The last one of the same option counts.
            (&["--ram-swap-mb", "0", "--ram-swap-mb", "2048"], [3 << 20, 64], 1 << 30),
            (&["--huge-pages", "auto", "--huge-pages", "off"], [3 << 20, 1 << 20], 1 << 30),
            (&["--huge-pages", "off", "--huge-pages", "auto"], [3 << 20, 64], 3 << 30),
        ];
        for (options, sizes, used) in cases {
            let scratch = Scratch::new();
            let context = scratch_context(&scratch);
            native_vmm_with(&context, &scratch, 200, options, sizes);
            assert_eq!(memory_used(&context), BTreeMap::from([(1, used)]), "{options:?}");
        }
    }

    #[test]
    fn a_native_vmms_memory_counts_once_where_the_daemon_shows_it() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        native_vmm(&context, &scratch, 200, 3072);
        holds_memfd(&context, &scratch, 201, "/memfd:gpupv-ram-1 (deleted)", MIB);
        let used = memory_used(&context)[&1];
        assert!((MIB as u64..2 * MIB as u64).contains(&used), "{used}");
    }

    #[test]
    fn a_qemu_with_no_named_memory_is_not_counted_by_its_status() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let socket =
            format!("unix:{}/qmp.sock,server=on", context.paths.run_folder(slots::first()).display());
        fake_process(&context, 40, &[&context.paths.qemu.display().to_string(), "-qmp", &socket], &[], "");
        scratch.write("proc/40/status", "RssShmem:\t 4096 kB\n");
        assert!(memory_used(&context).is_empty());
    }

    #[test]
    fn holders_are_found_by_what_they_map() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        fake_process(&context, 300, &["/qemu"], &[], "/memfd:gpupv-ram-1 (deleted)");
        fake_process(&context, 301, &["/qemu"], &[], "/memfd:gpupv-ram (deleted)");
        assert_eq!(holders(&context, slots::number(1)), [(300, 42)]);
        assert_eq!(holders(&context, slots::first()), [(301, 42)]);
    }
}
