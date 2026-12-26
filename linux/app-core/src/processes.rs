//! What is running on this PC, read from `/proc`, so a VM started some other way counts too.

use crate::context::Context;
use crate::daemon::is_own_daemon;
use crate::held_memory::holders;
use crate::machine::{Machine, sorted_names};
use crate::macos_part::MACOS_QEMU;
use crate::monitor::MAIN_SOCKET;
use crate::native_vmm::{
    BUS_AUDIO_PID_FILE, BUS_BRIDGE_PID_FILE, BUS_FS_PID_FILE, BUS_NET_PID_FILE, BUS_SWTPM_PID_FILE,
    BUS_USB_PID_FILE, LEGACY_KOSM_AUDIO_PID_FILE, LEGACY_KOSM_BRIDGE_PID_FILE, LEGACY_KOSM_FS_PID_FILE,
    LEGACY_KOSM_NET_PID_FILE, LEGACY_KOSM_SWTPM_PID_FILE, LEGACY_KOSM_USB_PID_FILE, NVFWD_PID_FILE,
    VIRGL_PID_FILE, VMM_NOTE_FILE, VMM_PID_FILE,
};
use crate::process_stat::{Seen, has_ended};
use crate::slots;
use crate::tasks::{read_task, task_alive, task_path};
use crate::text::qemu_value;
use crate::vm_args::SHARE_PROGRAM;
use crate::vmm_backend::{
    BUS_HELPER_BINARY, LEGACY_KOSM_HELPER_BINARY, NATIVE_VMM_BINARY, NVFWD_WORKER_BINARY, VIRGL_WORKER_BINARY,
};
use crate::vmm_control::VMM_CONTROL_SOCKET;
use guesthouse_daemon::slot::Slot;
use guesthouse_jail::launch::start_time;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::time::Duration;

type Words = Vec<Vec<u8>>;

/// The kernel frees a large guest's RAM after its VMM has ended, up to a few seconds for every 64 GiB.
pub(crate) const SLOT_CLEAR_WAIT: Duration = Duration::from_secs(60);
const SLOT_CLEAR_FAST_WINDOW: Duration = Duration::from_secs(1);
const SLOT_CLEAR_FAST_POLL: Duration = Duration::from_millis(50);
const SLOT_CLEAR_POLL: Duration = Duration::from_millis(200);

/// The RAM's file in shared memory, for a version before the memfds.
const OLD_RAM_FILE: &str = "ram";
/// Linux `/proc/<pid>/comm` truncates `guesthouse-bus-helper` to `TASK_COMM_LEN - 1` (15 bytes).
const BUS_HELPER_TRUNCATED_COMM: &str = "guesthouse-bus-";
/// Legacy Linux `/proc/<pid>/comm` truncation of `guesthouse-kosm-helper` (15 bytes).
const LEGACY_KOSM_HELPER_TRUNCATED_COMM: &str = "guesthouse-kosm";
/// Maximum bytes read from a single `(pid, start_time)` note file.
const MAX_PID_NOTE_BYTES: u64 = 128;
/// A machine ID can take up the whole name of a directory entry.
const MAX_MACHINE_NOTE_BYTES: u64 = 255;
const SWTPM_BINARY: &str = "swtpm";

/// All app-owned `(pid, start_time)` companion helper and GPU worker note filenames kept inside `<notes>`,
/// including legacy `kosm-*.pid` notes so upgrades cleanly reap helpers started by earlier versions.
pub(crate) const HELPER_PID_NOTES: [&str; 14] = [
    BUS_NET_PID_FILE,
    BUS_BRIDGE_PID_FILE,
    BUS_AUDIO_PID_FILE,
    BUS_FS_PID_FILE,
    BUS_USB_PID_FILE,
    BUS_SWTPM_PID_FILE,
    LEGACY_KOSM_NET_PID_FILE,
    LEGACY_KOSM_BRIDGE_PID_FILE,
    LEGACY_KOSM_AUDIO_PID_FILE,
    LEGACY_KOSM_FS_PID_FILE,
    LEGACY_KOSM_USB_PID_FILE,
    LEGACY_KOSM_SWTPM_PID_FILE,
    NVFWD_PID_FILE,
    VIRGL_PID_FILE,
];

pub(crate) fn process_words(context: &Context, pid: u32) -> Option<Words> {
    let data = fs::read(context.processes.join(pid.to_string()).join("cmdline")).ok()?;
    Some(data.split(|byte| *byte == 0).map(<[u8]>::to_vec).collect())
}

fn process_exe_basename(processes_dir: &Path, pid: u32) -> Option<String> {
    let target = fs::read_link(processes_dir.join(pid.to_string()).join("exe")).ok()?;
    let raw = target.file_name()?.to_str()?;
    let clean = raw.strip_suffix(" (deleted)").unwrap_or(raw);
    (!clean.is_empty()).then(|| clean.to_owned())
}

fn read_note_nofollow(note_path: &Path, limit: u64) -> Option<String> {
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let file = OpenOptions::new().read(true).custom_flags(flags.bits() as i32).open(note_path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    let mut text = String::new();
    file.take(limit + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= limit).then_some(text)
}

/// Parses an app-owned `"<pid> <start_time>"` note file.
pub(crate) fn parse_pid_note(text: &str) -> Option<(u32, u64)> {
    let (pid_str, started_str) = text.trim().split_once(' ')?;
    let pid: u32 = pid_str.parse().ok()?;
    let started: u64 = started_str.trim().parse().ok()?;
    (pid > 0).then_some((pid, started))
}

/// Reads an app-owned `(pid, start_time)` note without following symlinks and verifies that the
/// process in `processes_dir` is still live (not ended/zombie) with the exact recorded start time.
pub(crate) fn verified_noted_seen(processes_dir: &Path, note_path: &Path) -> Option<Seen> {
    let noted = read_note_nofollow(note_path, MAX_PID_NOTE_BYTES)?;
    let (pid, expected_started) = parse_pid_note(&noted)?;
    let stat = fs::read_to_string(processes_dir.join(pid.to_string()).join("stat")).ok()?;
    if has_ended(Some(&stat)) {
        return None;
    }
    (start_time(&stat) == Some(expected_started)).then_some(Seen { started: expected_started, pid })
}

/// Verified live PID from an app-owned `(pid, start_time)` note.
pub(crate) fn verified_noted_pid(processes_dir: &Path, note_path: &Path) -> Option<u32> {
    verified_noted_seen(processes_dir, note_path).map(|seen| seen.pid)
}

/// Process group ID from `/proc/<pid>/stat` (field 5, index 2 after the command name).
pub(crate) fn pgrp_of(stat: &str) -> Option<u32> {
    stat.rsplit_once(')')?.1.split_whitespace().nth(2)?.parse().ok()
}

/// Live processes in `processes_dir` belonging to process group `pgid` that started at or after
/// `min_started`.
pub(crate) fn group_members(processes_dir: &Path, pgid: u32, min_started: u64) -> Vec<Seen> {
    let mut members = Vec::new();
    for name in sorted_names(processes_dir) {
        let Ok(pid) = name.parse::<u32>() else { continue };
        let Ok(stat) = fs::read_to_string(processes_dir.join(name).join("stat")) else { continue };
        if has_ended(Some(&stat)) || pgrp_of(&stat) != Some(pgid) {
            continue;
        }
        if let Some(started) = start_time(&stat)
            && started >= min_started
        {
            members.push(Seen { started, pid });
        }
    }
    members
}

fn program_basename(arg0: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(arg0).ok()?;
    let trimmed = text.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.rsplit('/').next().unwrap_or(trimmed))
}

/// Whether `words` came from a native `guesthouse-vmm` executable.
pub fn is_native_vmm_words(words: &[Vec<u8>]) -> bool {
    words.first().and_then(|word| program_basename(word)) == Some(NATIVE_VMM_BINARY)
}

/// Whether `/proc/<pid>/comm` names a native `guesthouse-vmm` process.
pub fn is_native_vmm_comm(comm: &str) -> bool {
    comm.trim() == NATIVE_VMM_BINARY
}

/// Whether `words` came from a managed `guesthouse-bus-helper` (or legacy `guesthouse-kosm-helper`)
/// executable.
pub fn is_bus_helper_words(words: &[Vec<u8>]) -> bool {
    matches!(
        words.first().and_then(|word| program_basename(word)),
        Some(BUS_HELPER_BINARY | LEGACY_KOSM_HELPER_BINARY)
    )
}

/// Whether `/proc/<pid>/comm` names a managed `guesthouse-bus-helper` (or legacy
/// `guesthouse-kosm-helper`) process, including Linux's 15-byte `TASK_COMM_LEN` truncation.
pub fn is_bus_helper_comm(comm: &str) -> bool {
    matches!(
        comm.trim(),
        BUS_HELPER_BINARY
            | BUS_HELPER_TRUNCATED_COMM
            | LEGACY_KOSM_HELPER_BINARY
            | LEGACY_KOSM_HELPER_TRUNCATED_COMM
    )
}

/// Whether `words` came from a managed `guesthouse-nvfwd-worker` executable.
pub fn is_nvfwd_worker_words(words: &[Vec<u8>]) -> bool {
    words.first().and_then(|word| program_basename(word)) == Some(NVFWD_WORKER_BINARY)
}

/// Whether `words` came from a managed `guesthouse-virgl-worker` executable.
pub fn is_virgl_worker_words(words: &[Vec<u8>]) -> bool {
    words.first().and_then(|word| program_basename(word)) == Some(VIRGL_WORKER_BINARY)
}

/// Whether `words` came from a managed out-of-process Linux GPU worker (`guesthouse-nvfwd-worker`
/// or `guesthouse-virgl-worker`).
pub fn is_gpu_worker_words(words: &[Vec<u8>]) -> bool {
    is_nvfwd_worker_words(words) || is_virgl_worker_words(words)
}

fn is_share_program_words(words: &[Vec<u8>]) -> bool {
    words.first().and_then(|word| program_basename(word)) == Some(SHARE_PROGRAM)
}

fn is_managed_helper_binary(name: &str) -> bool {
    matches!(
        name,
        BUS_HELPER_BINARY
            | LEGACY_KOSM_HELPER_BINARY
            | NVFWD_WORKER_BINARY
            | VIRGL_WORKER_BINARY
            | SHARE_PROGRAM
    )
}

fn pids(context: &Context) -> Vec<u32> {
    sorted_names(&context.processes).iter().filter_map(|name| name.parse().ok()).collect()
}

/// A process of this install's QEMU, with its words as they were read, once. QEMU forks for each
/// connection the guest makes to the shared folder, and the child has QEMU's words until it starts
/// the share's program, which it can do between two reads.
#[derive(Debug, Clone)]
pub struct Qemu {
    pub seen: Seen,
    pub words: Words,
    /// The machine its slot's own note names.
    noted: Option<String>,
}

/// Whether `words` open the machine's main disk via the native qcow2 NBD helper (which passes an
/// inherited descriptor instead of a file path).
fn has_nbd_main_disk<W: AsRef<[u8]>>(words: &[W]) -> bool {
    words.windows(2).any(|pair| {
        pair[0].as_ref() == b"--disk-spec"
            && serde_json::from_slice::<serde_json::Value>(pair[1].as_ref())
                .is_ok_and(|spec| spec["kind"] == "nbd-image" && spec["fd"] == crate::qcow2::FIRST_FD)
    })
}

/// The machine recorded for the slot, one of `run_folders`, that a VM with these words runs in. The note is
/// the app's own, outside the run folder the jailed programs write in.
fn noted_in<W: AsRef<[u8]>>(
    words: &[W],
    mut run_folders: impl Iterator<Item = std::path::PathBuf>,
) -> Option<String> {
    let folder = run_folders.find(|folder| RunPatterns::new(folder).matches_vm(words))?;
    read_note_nofollow(
        &crate::paths::notes_beside(&folder).join(crate::vm_host::MACHINE_NOTE),
        MAX_MACHINE_NOTE_BYTES,
    )
}

/// The machine's own disk among a native VMM's words, which is the first of them all.
fn native_main_disk<W: AsRef<[u8]>>(words: &[W]) -> Option<&[u8]> {
    let mut pairs = words.windows(2);
    let main = pairs.find(|pair| [&b"--disk"[..], b"--disk-spec"].contains(&pair[0].as_ref()))?;
    Some(main[1].as_ref())
}

/// Whether this word is QEMU's node for an extra disk, as `vm_args::drives` names it.
fn is_extra_node(word: &[u8]) -> bool {
    let node =
        word.starts_with(b"{").then(|| serde_json::from_slice::<serde_json::Value>(word).ok()).flatten();
    let name = node.as_ref().and_then(|node| node["node-name"].as_str()).unwrap_or_default();
    name.strip_prefix("extra").is_some_and(|number| number.parse::<usize>().is_ok())
}

/// A VM is the machine's by the disk it starts from, which can be an extra one of another machine too. Its words
/// alone tell, as the note of the slot can be of an earlier VM there. Only a disk that the VMM gets as an image
/// has no path in them, so that takes the note.
fn words_match_machine<W: AsRef<[u8]>>(words: &[W], noted: Option<&str>, machine: &Machine) -> bool {
    if has_nbd_main_disk(words) {
        return noted == Some(machine.id.as_str()) && crate::qcow2::uses_helper(machine);
    }
    match native_main_disk(words) {
        Some(main) => opens_disk(main, machine),
        None => words.iter().map(AsRef::as_ref).any(|word| opens_disk(word, machine) && !is_extra_node(word)),
    }
}

/// Whether a VM process in `run_folder` with command-line `words` runs `machine`.
pub(crate) fn words_run_machine_in_folder<W: AsRef<[u8]>>(
    words: &[W],
    run_folder: &Path,
    machine: &Machine,
) -> bool {
    let noted = noted_in(words, std::iter::once(run_folder.to_path_buf()));
    words_match_machine(words, noted.as_deref(), machine)
}

impl Qemu {
    fn identified(context: &Context, seen: Seen, words: Words) -> Self {
        let noted = noted_in(&words, slots::all().map(|slot| context.paths.run_folder(slot)));
        Self { seen, words, noted }
    }

    fn names_slot(&self, context: &Context, slot: Slot) -> bool {
        names_slot(context, &self.words, slot)
    }

    /// The grant is the driver's logical size. No resident page count follows from it.
    pub fn ram_grant_mib(&self, context: &Context, slot: u8) -> Option<u64> {
        if !self.words.iter().any(|word| word.starts_with(b"hv-balloon,id=ghram,")) {
            return None;
        }
        let socket = context.run_folder(Some(slots::number(slot))).join(MAIN_SOCKET);
        let request = crate::monitor::Command::bare("query-balloon");
        let (pid, reply) = crate::monitor::ask_with_listener(&socket, &request)?;
        let bytes = reply["return"]["actual"].as_u64()?;
        (pid == self.seen.pid && self.seen.is_alive(context) && bytes > 0).then_some(bytes >> 20)
    }

    /// Read the current arguments of a previously identified VM without scanning all of /proc again.
    pub(crate) fn in_slot(context: &Context, seen: Seen, machine: &Machine) -> Option<Self> {
        let qemu = Self::identified(context, seen, process_words(context, seen.pid)?);
        (seen.is_alive(context) && qemu.names_slot(context, context.slot) && qemu.runs(machine))
            .then_some(qemu)
    }

    fn ram_option(&self) -> Option<&str> {
        let pair = self.words.windows(2).find(|pair| pair[0] == b"-m")?;
        std::str::from_utf8(&pair[1]).ok()
    }

    /// Both automatic and tight starts can differ from the saved size.
    pub fn boot_ram_gib(&self) -> Option<u32> {
        if let Some(option) = self.ram_option() {
            let amount = option.split(',').next()?;
            return amount.strip_prefix("size=").unwrap_or(amount).strip_suffix('G')?.parse().ok();
        }
        let pair = self.words.windows(2).find(|pair| pair[0] == b"--memory-mb")?;
        let mib: u64 = std::str::from_utf8(&pair[1]).ok()?.parse().ok()?;
        u32::try_from(mib.div_ceil(1024)).ok().filter(|&gib| gib > 0)
    }

    /// Whether this running VM is a native `guesthouse-vmm` process rather than QEMU.
    pub fn is_native_vmm(&self) -> bool {
        is_native_vmm_words(&self.words)
    }

    /// Guest memory can grow beyond the boot allocation on a VM with a hot-add range.
    /// Native `guesthouse-vmm` processes have no `-m maxmem=` hot-add option and fall back to
    /// their boot RAM (`--memory-mb`).
    pub(crate) fn max_ram_gib(&self) -> Option<u32> {
        let boot = self.boot_ram_gib()?;
        let Some(option) = self.ram_option() else {
            return Some(boot);
        };
        let max = option.split(',').find_map(|field| field.strip_prefix("maxmem="));
        match max {
            Some(value) => Some(boot.max(value.strip_suffix('G')?.parse().ok()?)),
            None => Some(boot),
        }
    }

    /// Whether this is the VM of `machine`.
    pub fn runs(&self, machine: &Machine) -> bool {
        words_match_machine(&self.words, self.noted.as_deref(), machine)
    }
}

/// Every running VM process of this install (QEMU or native `guesthouse-vmm`), oldest first, so a
/// VM comes before any child it has forked. A macOS guest runs on a QEMU of its own, which counts
/// as this install's too.
pub fn qemu_processes(context: &Context) -> Vec<Qemu> {
    let programs = [context.paths.qemu.clone(), crate::macos_part::file(&context.paths, MACOS_QEMU)];
    let noted_vmm: BTreeSet<u32> = slots::all()
        .filter_map(|slot| {
            verified_noted_pid(&context.processes, &context.paths.notes_folder(slot).join(VMM_NOTE_FILE))
        })
        .collect();
    let is_ours = |pid: u32, words: &Words| {
        if programs.iter().any(|program| words[0] == program.as_os_str().as_encoded_bytes()) {
            return true;
        }
        if noted_vmm.contains(&pid) {
            return true;
        }
        match process_exe_basename(&context.processes, pid) {
            Some(exe) => exe == NATIVE_VMM_BINARY,
            None => is_native_vmm_words(words),
        }
    };
    let of_pid = |pid| {
        let words = process_words(context, pid)?;
        if !is_ours(pid, &words) {
            return None;
        }
        Some(Qemu::identified(context, Seen::now(context, pid)?, words))
    };
    let mut found: Vec<Qemu> = pids(context).into_iter().filter_map(of_pid).collect();
    found.sort_by_key(|qemu| qemu.seen);
    leave_out_wrappers(&mut found);
    found
}

/// Where the VMM runs in bubblewrap, bubblewrap is the process the app started and noted, and stays beside
/// it. It was started first and has all of the VMM's words, but none of its threads and not its monitor, so
/// once the VMM itself is there it is the only one that counts.
fn leave_out_wrappers(found: &mut Vec<Qemu>) {
    let vmms: Vec<Words> =
        found.iter().filter(|qemu| qemu.is_native_vmm()).map(|q| q.words.clone()).collect();
    found.retain(|qemu| {
        qemu.is_native_vmm()
            || !vmms.iter().any(|vmm| qemu.words.len() > vmm.len() && qemu.words.ends_with(vmm))
    });
}

struct RunPatterns {
    qmp_unix: Vec<u8>,
    qmp_unix_comma: Vec<u8>,
    pid_file: Vec<u8>,
    vmm_sock: Vec<u8>,
    vmm_pid: Vec<u8>,
    run_prefix: Vec<u8>,
    run_dir: Vec<u8>,
}

impl RunPatterns {
    fn new(folder: &Path) -> Self {
        let qmp_path = folder.join(MAIN_SOCKET);
        let pid_file = folder.join(crate::vm_args::PID_FILE).into_os_string().into_encoded_bytes();
        let vmm_sock = folder.join(VMM_CONTROL_SOCKET).into_os_string().into_encoded_bytes();
        let vmm_pid = folder.join(VMM_PID_FILE).into_os_string().into_encoded_bytes();
        let run_prefix = format!("{}/", folder.display()).into_bytes();
        Self {
            qmp_unix: format!("unix:{}", qmp_path.display()).into_bytes(),
            qmp_unix_comma: format!("unix:{},", qmp_path.display()).into_bytes(),
            pid_file,
            vmm_sock,
            vmm_pid,
            run_prefix,
            run_dir: folder.as_os_str().as_encoded_bytes().to_vec(),
        }
    }

    fn matches_vm<W: AsRef<[u8]>>(&self, words: &[W]) -> bool {
        words.windows(2).any(|pair| {
            let (flag, value) = (pair[0].as_ref(), pair[1].as_ref());
            (flag == b"-qmp" && (value.starts_with(&self.qmp_unix_comma) || value == self.qmp_unix))
                || (flag == b"-pidfile" && value == self.pid_file)
                || (flag == b"--vmm-sock" && value == self.vmm_sock)
                || (flag == b"--pid-file" && value == self.vmm_pid)
                || (flag == b"--run-dir" && value == self.run_dir)
        })
    }

    fn matches_swtpm_args(&self, words: &Words) -> bool {
        words.windows(2).any(|pair| {
            pair[0] == b"--ctrl"
                && pair[1].split(|&byte| byte == b',').any(|field| {
                    field.strip_prefix(b"path=").is_some_and(|p| p.starts_with(&self.run_prefix))
                })
        })
    }

    fn matches_helper_args(&self, words: &Words) -> bool {
        words.windows(2).any(|pair| {
            (pair[0] == b"--socket" || pair[0] == b"--sock") && pair[1].starts_with(&self.run_prefix)
        })
    }
}

struct SlotPatterns {
    slot: Slot,
    patterns: RunPatterns,
}

impl SlotPatterns {
    fn new(context: &Context, slot: Slot) -> Self {
        Self { slot, patterns: RunPatterns::new(&context.paths.run_folder(slot)) }
    }

    fn matches_vm(&self, words: &Words) -> bool {
        self.patterns.matches_vm(words)
    }

    fn matches_swtpm_args(&self, words: &Words) -> bool {
        self.patterns.matches_swtpm_args(words)
    }

    fn matches_helper_args(&self, words: &Words) -> bool {
        self.patterns.matches_helper_args(words)
    }
}

fn names_slot(context: &Context, words: &Words, slot: Slot) -> bool {
    RunPatterns::new(&context.paths.run_folder(slot)).matches_vm(words)
}

struct SlotScan {
    vm_slots: BTreeSet<u8>,
    helpers: BTreeMap<u8, BTreeMap<u32, u64>>,
}

/// Scans `/proc` once across `target_slots` to find (a) any slot used by any live VM process
/// regardless of executable path or install, and (b) optionally any live managed helpers/`swtpm`
/// serving those slots. Only processes whose cmdline matches a slot's VM or helper arguments incur
/// `stat` or `readlink(exe)` lookups.
fn scan_slots(context: &Context, target_slots: &[Slot], include_helpers: bool) -> SlotScan {
    let mut vm_slots = BTreeSet::new();
    let mut helpers: BTreeMap<u8, BTreeMap<u32, u64>> = BTreeMap::new();
    if target_slots.is_empty() {
        return SlotScan { vm_slots, helpers };
    }

    for &slot in target_slots {
        let notes = context.paths.notes_folder(slot);
        if verified_noted_pid(&context.processes, &notes.join(VMM_NOTE_FILE)).is_some() {
            vm_slots.insert(slot.number());
        }
        if include_helpers {
            let entry = helpers.entry(slot.number()).or_default();
            for note_name in HELPER_PID_NOTES {
                if let Some(seen) = verified_noted_seen(&context.processes, &notes.join(note_name)) {
                    entry.insert(seen.pid, seen.started);
                }
            }
        }
    }
    if !include_helpers && vm_slots.len() == target_slots.len() {
        return SlotScan { vm_slots, helpers };
    }

    let patterns: Vec<SlotPatterns> =
        target_slots.iter().map(|&slot| SlotPatterns::new(context, slot)).collect();
    for pid in pids(context) {
        let Some(words) = process_words(context, pid) else { continue };
        if words.first().is_none_or(Vec::is_empty) {
            continue;
        }
        let mut seen_cache: Option<Option<Seen>> = None;
        let mut live_seen = || *seen_cache.get_or_insert_with(|| Seen::now(context, pid));
        for pat in &patterns {
            let num = pat.slot.number();
            if !vm_slots.contains(&num) && pat.matches_vm(&words) && live_seen().is_some() {
                vm_slots.insert(num);
                if !include_helpers && vm_slots.len() == target_slots.len() {
                    return SlotScan { vm_slots, helpers };
                }
            }
            if include_helpers {
                let already_noted = helpers.get(&num).is_some_and(|map| map.contains_key(&pid));
                if !already_noted {
                    let maybe_swtpm = pat.matches_swtpm_args(&words);
                    let maybe_helper = !maybe_swtpm && pat.matches_helper_args(&words);
                    if (maybe_swtpm || maybe_helper)
                        && let Some(seen) = live_seen()
                    {
                        let exe = process_exe_basename(&context.processes, pid);
                        let ok = if maybe_swtpm {
                            match exe.as_deref() {
                                Some(name) => name == SWTPM_BINARY,
                                None => words.first().and_then(|w| program_basename(w)) == Some(SWTPM_BINARY),
                            }
                        } else {
                            match exe.as_deref() {
                                Some(name) => is_managed_helper_binary(name),
                                None => {
                                    is_bus_helper_words(&words)
                                        || is_gpu_worker_words(&words)
                                        || is_share_program_words(&words)
                                }
                            }
                        };
                        if ok {
                            helpers.entry(num).or_default().insert(seen.pid, seen.started);
                        }
                    }
                }
            }
        }
    }

    SlotScan { vm_slots, helpers }
}

/// Whether any live process on this PC — regardless of program path or installation — uses `slot`'s
/// run folder as a VM (`qmp.sock`, `qemu.pid`, `vmm.sock`, `vmm.pid`, `--run-dir`, or live
/// `vmm.note`).
pub(crate) fn any_vm_in_slot(context: &Context, slot: Option<Slot>) -> bool {
    let slot = slot.unwrap_or(context.slot);
    scan_slots(context, &[slot], false).vm_slots.contains(&slot.number())
}

/// Slot numbers currently used by any live VM process on this PC, scanned in one `/proc` pass.
pub(crate) fn any_vm_slots(context: &Context, target_slots: &[Slot]) -> BTreeSet<u8> {
    scan_slots(context, target_slots, false).vm_slots
}

/// Waits up to `within` until no live VM process (of any install, including a dying wrapper or an
/// exiting VMM still pinned by `vmm.note`) uses `slot`. Checks immediately first so an already
/// clear slot adds no sleep to normal shutdown, then polls rapidly during the first second for
/// short wrapper teardown before falling back to the regular poll interval.
pub(crate) fn wait_slot_clear(context: &Context, slot: Option<Slot>, within: Duration) -> bool {
    if !any_vm_in_slot(context, slot) {
        return true;
    }
    let clock = &context.clock;
    let start = clock.now();
    let end = start + within;
    while clock.now() < end {
        let elapsed = clock.now().saturating_sub(start);
        let step = if elapsed < SLOT_CLEAR_FAST_WINDOW { SLOT_CLEAR_FAST_POLL } else { SLOT_CLEAR_POLL };
        let remaining = end.saturating_sub(clock.now());
        if remaining.is_zero() {
            break;
        }
        clock.sleep(step.min(remaining));
        if !any_vm_in_slot(context, slot) {
            return true;
        }
    }
    !any_vm_in_slot(context, slot)
}

/// Whether `slot` has any live verified companion helper (`bus-helper`, GPU worker, `swtpm`,
/// `guesthouse-share`, or `passt`) while no live VM process (of any install) uses its run folder.
pub(crate) fn has_leftover_helpers(context: &Context, slot: Option<Slot>) -> bool {
    let slot = slot.unwrap_or(context.slot);
    let scan = scan_slots(context, &[slot], true);
    if scan.vm_slots.contains(&slot.number()) {
        return false;
    }
    let has_scanned = scan.helpers.get(&slot.number()).is_some_and(|map| !map.is_empty());
    has_scanned || passt_seen(context, Some(slot)).is_some()
}

/// Finds all live managed `guesthouse-bus-helper` (and legacy `guesthouse-kosm-helper`),
/// `guesthouse-nvfwd-worker`, `guesthouse-virgl-worker`, `guesthouse-share`, and `swtpm` processes
/// for `slot`, returning each process's verified `(pid, start_time)`.
///
/// Prefers app-owned `(pid, start_time)` notes in `<notes>` and kernel-verified `/proc/<pid>/exe`
/// basename matching one of the managed worker binaries (falling back to cmdline argv[0] only when
/// `/proc/<pid>/exe` is unavailable in unit-test fake `/proc` trees, never trusting bare `comm`
/// alone).
pub(crate) fn bus_helper_processes(context: &Context, slot: Option<Slot>) -> Vec<Seen> {
    let slot = slot.unwrap_or(context.slot);
    let mut scan = scan_slots(context, &[slot], true);
    scan.helpers
        .remove(&slot.number())
        .unwrap_or_default()
        .into_iter()
        .map(|(pid, started)| Seen { started, pid })
        .collect()
}

/// Finds all live managed `guesthouse-bus-helper`, `guesthouse-nvfwd-worker`,
/// `guesthouse-virgl-worker`, and `swtpm` PIDs for `slot`.
pub fn bus_helper_pids(context: &Context, slot: Option<Slot>) -> Vec<u32> {
    bus_helper_processes(context, slot).into_iter().map(|seen| seen.pid).collect()
}

/// This launcher briefly owns the slot alone while opening or closing the images. Killing
/// it then would abandon a writable QSD. A cancelled start closes the control channel instead.
pub(crate) fn closing_images(context: &Context, pid: u32) -> bool {
    process_words(context, pid).is_some_and(|words| {
        words.first().and_then(|word| program_basename(word)) == Some(crate::tasks::TASK_PROGRAM)
            && words.get(1).is_some_and(|word| word == crate::qcow2::RUN.as_bytes())
    })
}

/// Finds a VM by its program and run folder.
pub fn qemu_pid(context: &Context, slot: Option<Slot>) -> Option<u32> {
    let slot = slot.unwrap_or(context.slot);
    qemu_processes(context).into_iter().find(|qemu| qemu.names_slot(context, slot)).map(|qemu| qemu.seen.pid)
}

/// The passt a jailed QEMU of this slot was started with, verified by PID, start time, and
/// non-ended state without following symlinks.
pub(crate) fn passt_seen(context: &Context, slot: Option<Slot>) -> Option<Seen> {
    let pid_file = context.notes_folder(slot).join(crate::vm_args::PASST_PID_FILE);
    verified_noted_seen(&context.processes, &pid_file)
}

/// The passt a jailed QEMU of this slot was started with, by the pid and start time the launcher
/// noted, so a pid the system has given to something else since isn't taken for it.
pub fn passt_pid(context: &Context, slot: Option<Slot>) -> Option<u32> {
    passt_seen(context, slot).map(|seen| seen.pid)
}

/// Each running VM, by slot number.
pub fn running_vms(context: &Context) -> BTreeMap<u8, Qemu> {
    let mut found = BTreeMap::new();
    for qemu in qemu_processes(context) {
        for slot in slots::all().filter(|slot| qemu.names_slot(context, *slot)) {
            found.entry(slot.number()).or_insert_with(|| qemu.clone());
        }
    }
    found
}

/// Each running VM's pid, by slot number.
pub fn running_slots(context: &Context) -> BTreeMap<u8, u32> {
    running_vms(context).into_iter().map(|(slot, qemu)| (slot, qemu.seen.pid)).collect()
}

/// The slot `machine` is running in, and its QEMU.
pub fn running_machine(context: &Context, machine: &Machine) -> Option<(u8, Qemu)> {
    running_vms(context).into_iter().find(|(_, qemu)| qemu.runs(machine))
}

/// Whether a VM in another slot than `slot` has `machine`'s disk open, be it an extra one there, and also
/// where the VM is of another library, which only its words tell. A lock on the file says it too, but not
/// every file system has them.
pub(crate) fn another_has_its_disk(context: &Context, machine: &Machine, slot: Option<Slot>) -> bool {
    let opens = |vm: &Qemu| vm.words.iter().any(|word| opens_disk(word, machine));
    running_vms(context).iter().any(|(number, vm)| slot.map(Slot::number) != Some(*number) && opens(vm))
}

/// Whether a QEMU seen at an earlier look is still running its VM. One that is ending has no words
/// left while its memory is given back, which takes a while for a VM's, and its VM has stopped.
pub fn still_running(context: &Context, qemu: Seen) -> bool {
    let has_words = process_words(context, qemu.pid).is_some_and(|words| !words[0].is_empty());
    has_words && qemu.is_alive(context)
}

/// Whether a VM started with these words is the machine's. It is by the disk it starts from, as that can be an
/// extra one of another machine too.
pub(crate) fn words_run_machine<W: AsRef<[u8]>>(words: &[W], machine: &Machine) -> bool {
    match native_main_disk(words) {
        Some(main) => opens_disk(main, machine),
        None => words.iter().map(AsRef::as_ref).any(|word| opens_disk(word, machine) && !is_extra_node(word)),
    }
}

/// The machine's own disk among a native VMM's words, which is the first of them all.
fn native_main_disk<W: AsRef<[u8]>>(words: &[W]) -> Option<&[u8]> {
    let mut pairs = words.windows(2);
    let main = pairs.find(|pair| [&b"--disk"[..], b"--disk-spec"].contains(&pair[0].as_ref()))?;
    Some(main[1].as_ref())
}

/// Whether this word is QEMU's node for an extra disk, as `vm_args::drives` names it.
fn is_extra_node(word: &[u8]) -> bool {
    let node =
        word.starts_with(b"{").then(|| serde_json::from_slice::<serde_json::Value>(word).ok()).flatten();
    let name = node.as_ref().and_then(|node| node["node-name"].as_str()).unwrap_or_default();
    name.strip_prefix("extra").is_some_and(|number| number.parse::<usize>().is_ok())
}

/// Whether one of a VM's words opens this machine's disk: as a QEMU `-blockdev` node or `-drive`,
/// or as a `guesthouse-vmm` `--disk` / `--disk-spec` argument. In a drive, a comma after the name
/// ends it, unless it's doubled, when the name goes on and this is some other disk.
pub(crate) fn opens_disk(word: &[u8], machine: &Machine) -> bool {
    if machine.disk.is_empty() {
        return false;
    }
    let wanted = format!("file={},", qemu_value(&machine.disk)).into_bytes();
    let found = word.windows(wanted.len()).position(|part| part == wanted);
    found.is_some_and(|at| word.get(at + wanted.len()) != Some(&b','))
        || crate::vm_args::names_disk_file(word, &machine.disk)
        || is_noted_for(word, machine)
        || word == machine.disk.as_bytes()
        || disk_spec_opens_disk(word, &machine.disk)
}

fn disk_spec_opens_disk(word: &[u8], disk: &str) -> bool {
    if !word.starts_with(b"{") {
        return false;
    }
    serde_json::from_slice::<serde_json::Value>(word)
        .ok()
        .and_then(|value| value.get("path")?.as_str().map(|path| path == disk))
        .unwrap_or(false)
}

/// Whether this word is the note on a throwaway run's overlay, or on the drive of this PC the machine
/// starts from, which names the machine's own disk last.
fn is_noted_for(word: &[u8], machine: &Machine) -> bool {
    [crate::vm_args::THROWAWAY_MARK, crate::vm_args::SYSTEM_DRIVE_MARK]
        .iter()
        .any(|mark| word.ends_with(format!(",opaque={mark}{}", qemu_value(&machine.disk)).as_bytes()))
}

/// What holds a slot's shared memory right now, if anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemoryState {
    Free,
    /// Only our own daemon (winding down after QEMU exited) or a process already on its way out
    /// while the kernel unmaps the memory.
    Releasing,
    /// At least one live process of another user or install maps this slot's memory.
    TakenByOther,
    /// An unheld file left in shared memory by a version before memfds.
    StaleFile,
}

/// Whether a process still listed in `/proc/<pid>/maps` is already exiting: catches the race where
/// a process vanishes, enters `Z`/`X`, or clears its command line between reading `maps` and reading
/// `stat`/`cmdline` while the kernel tears down its address space.
fn is_exiting_holder(context: &Context, pid: u32) -> bool {
    let folder = context.memory_holders.join(pid.to_string());
    let stat = fs::read_to_string(folder.join("stat")).ok();
    if has_ended(stat.as_deref()) {
        return true;
    }
    let cmdline = fs::read(folder.join("cmdline")).ok();
    cmdline.is_none_or(|data| data.iter().all(|&byte| byte == 0))
}

/// Classifies what holds a slot's shared memory in one `/proc` scan.
pub(crate) fn slot_memory(context: &Context, slot: Slot) -> MemoryState {
    let found = holders(context, slot);
    let second = context.second_instance();
    let mut releasing = false;
    for (pid, _) in found {
        if is_own_daemon(context, &pid.to_string(), slot) {
            if !second {
                releasing = true;
            }
        } else if is_exiting_holder(context, pid) {
            releasing = true;
        } else {
            return MemoryState::TakenByOther;
        }
    }
    if releasing {
        return MemoryState::Releasing;
    }
    if !second && fs::metadata(context.paths.shared_file(OLD_RAM_FILE, slot)).is_ok() {
        return MemoryState::StaleFile;
    }
    MemoryState::Free
}

/// Whether another VM on this PC has a slot's memory. See [`crate::held_memory`]. A daemon of ours
/// for this slot doesn't count, as it holds the memory until it's told to stop.
pub fn memory_taken(context: &Context, slot: Option<Slot>) -> bool {
    let slot = slot.unwrap_or(context.slot);
    holders(context, slot).iter().any(|(pid, _)| !is_own_daemon(context, &pid.to_string(), slot))
}

/// Whether `slot`'s shared guest memory or legacy `/dev/shm` RAM file is still held (by another VM
/// or by our own daemon), checked in a single `holders` scan for `free_slot`.
pub(crate) fn slot_memory_occupied(context: &Context, slot: Slot) -> bool {
    let found = holders(context, slot);
    if found.iter().any(|(pid, _)| !is_own_daemon(context, &pid.to_string(), slot)) {
        return true;
    }
    if context.second_instance() {
        return false;
    }
    !found.is_empty() || fs::metadata(context.paths.shared_file(OLD_RAM_FILE, slot)).is_ok()
}

fn helper_leftovers_token(helpers: &[Seen]) -> Option<u64> {
    if helpers.is_empty() {
        return None;
    }
    // FNV-1a 64-bit over each verified (pid, start_time) so two polls only agree on the exact same set.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for seen in helpers {
        for byte in seen.pid.to_le_bytes().into_iter().chain(seen.started.to_le_bytes()) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    Some(hash)
}

fn slot_leftover_from_scan(context: &Context, slot: Slot, scan: &SlotScan) -> Option<u64> {
    if scan.vm_slots.contains(&slot.number()) {
        return None;
    }
    let held = holders(context, slot);
    if held.iter().any(|(pid, _)| !is_own_daemon(context, &pid.to_string(), slot)) {
        return None;
    }
    let old_file = fs::metadata(context.paths.shared_file(OLD_RAM_FILE, slot)).ok().map(|found| found.ino());
    old_file.or_else(|| held.first().map(|(_, inode)| *inode)).or_else(|| {
        let mut found = scan.helpers.get(&slot.number()).cloned().unwrap_or_default();
        if let Some(passt) = passt_seen(context, Some(slot)) {
            found.insert(passt.pid, passt.started);
        }
        let list: Vec<Seen> = found.into_iter().map(|(pid, started)| Seen { started, pid }).collect();
        helper_leftovers_token(&list)
    })
}

fn slot_used_by_us(context: &Context, slot: Slot) -> bool {
    let notes = context.paths.notes_folder(slot);
    if !notes.exists() {
        return false;
    }
    task_path(context, Some(slot)).exists()
        || HELPER_PID_NOTES.iter().any(|name| notes.join(name).exists())
        || notes.join(crate::vm_args::PASST_PID_FILE).exists()
}

/// Identifies what a VM left behind if the guest shut it down or a start was cut short, as nothing
/// cleaned up then: the memory our daemon for the slot still holds, a file a version before the
/// memfds left in shared memory, or any verified companion helper (`bus-helper`, `swtpm`,
/// `virgl-worker`, `nvfwd-worker`, `passt`) still running for this slot while no process (of any
/// install) uses the run folder as a VM.
pub fn leftovers(context: &Context, slot: Option<Slot>) -> Option<u64> {
    let slot = slot.unwrap_or(context.slot);
    if context.second_instance() {
        return None;
    }
    let scan = scan_slots(context, &[slot], true);
    slot_leftover_from_scan(context, slot, &scan)
}

/// Each slot's leftovers, by slot number, for this install to clear up. Another install's VM can be in
/// a slot too, so only the slots this one has run something in count, and no slot is reported while
/// any live process uses its run folder as a VM.
pub fn all_leftovers(context: &Context) -> BTreeMap<u8, u64> {
    if context.second_instance() {
        return BTreeMap::new();
    }
    let candidates: Vec<Slot> = slots::all()
        .filter(|slot| {
            slot_used_by_us(context, *slot) && !task_alive(context, &read_task(context, Some(*slot)))
        })
        .collect();
    if candidates.is_empty() {
        return BTreeMap::new();
    }
    let scan = scan_slots(context, &candidates, true);
    candidates
        .into_iter()
        .filter_map(|slot| Some((slot.number(), slot_leftover_from_scan(context, slot, &scan)?)))
        .collect()
}

#[cfg(test)]
pub mod stand_in {
    use crate::context::Context;
    use crate::process_stat::stand_in::write_stat;
    use std::fs;

    /// A process with these words, and this file mapped. The lower its pid, the earlier it started.
    pub fn fake_process(context: &Context, pid: u32, words: &[&str], environment: &[&str], mapped: &str) {
        write_stat(context, pid, 'S', pid.into());
        let folder = context.processes.join(pid.to_string());
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("cmdline"), words.join("\0") + "\0").unwrap();
        fs::write(folder.join("environ"), environment.join("\0") + "\0").unwrap();
        fs::write(
            folder.join("maps"),
            format!("7f0000000000-7f0400000000 rw-s 00000000 00:1b 42 {mapped}\n"),
        )
        .unwrap();
    }
}

#[cfg(test)]
mod tests;
