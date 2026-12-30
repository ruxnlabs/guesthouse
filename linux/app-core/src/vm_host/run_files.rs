// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Starter-owned cleanup of native `guesthouse-vmm` and helper runtime files (`vmm.pid`,
//! `frames.sock`, `vmm.sock`, Guesthouse-Bus files, etc.) that strict Landlock/seccomp confinement
//! prevents the VMM itself from unlinking on exit.
//!
//! Every removal is gated on `(dev, ino)` and verified slot/run ownership, never follows symlinks,
//! and preserves diagnostic logs.

use super::local::MACHINE_NOTE;
use super::private_files::write_private_file;
use crate::context::Context;
use crate::input::INPUT_SOCKET;
use crate::native_vmm::serial_ports;
use crate::native_vmm::{
    BOOT_FRAME_SOCKET, FRAME_SOCKET, NATIVE_FORWARDS_FILE, NVFWD_SHOW_DISPLAY, NVFWD_SHOW_SOCKET,
    NativeHelperKind, NativeVmmLaunchPlan, SERIAL_SOCKET, VIRGL_STATS_SOCKET, VMM_NOTE_FILE, VMM_PID_FILE,
};
use crate::process_stat::Seen;
use crate::processes::{any_vm_in_slot, bus_helper_processes};
use crate::vm_args::VmPlan;
use crate::vmm_control::VMM_CONTROL_SOCKET;
use guesthouse_daemon::slot::Slot;
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

/// App-owned manifest in `<notes>` recording `(dev, ino)` of runtime files created by one native
/// run so `stop()`, `force()`, and `release()` can remove them after the strictly jailed VMM exits.
pub(crate) const VMM_FILES_NOTE: &str = "vmm-files.json";

/// Maximum size accepted when reading `<notes>/vmm-files.json`.
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

/// Guesthouse-Bus SHM files, wake FIFOs, and service sockets created by `guesthouse-vmm` inside `<run>`.
pub(super) const GH_BUS_FILES: [&str; 10] = [
    "guesthouse-input.shm",
    "guesthouse-input.wake",
    "guesthouse-stream.shm",
    "guesthouse-stream.wake",
    "guesthouse-drop-space.wake",
    "agent.sock",
    "clip.sock",
    "apps.sock",
    "vdec.sock",
    "share-stream.sock",
];

/// Hyper-V sockets created by `guesthouse-vmm` when Hyper-V is active; only unlinked if socket.
pub(super) const HV_SOCKETS: [&str; 4] =
    ["hv-agent.sock", "hv-clipboard.sock", "hv-session.sock", "hv-share.sock"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RecordedFile {
    pub name: String,
    pub dev: u64,
    pub ino: u64,
    #[serde(default)]
    pub socket_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RunFilesManifest {
    pub run_dir: PathBuf,
    pub vmm_pid: Option<u32>,
    pub vmm_started: Option<u64>,
    pub files: Vec<RecordedFile>,
}

/// Identifies a file's `(dev, ino)` if it exists as a regular non-symlink file.
pub(super) fn regular_file_id(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::symlink_metadata(path).ok()?;
    (!meta.file_type().is_symlink() && meta.is_file()).then_some((meta.dev(), meta.ino()))
}

/// Captures the `(dev, ino)` of this slot's `<notes>/run-machine` note right after `note_machine`,
/// proving later during failure teardown that no newer start has taken over the slot.
pub(super) fn capture_run_owner(context: &Context) -> Option<(u64, u64)> {
    regular_file_id(&context.notes_folder(None).join(MACHINE_NOTE))
}

/// Removes a stale `<notes>/vmm-files.json` manifest before a fresh run starts in this slot.
pub(super) fn clear_manifest(context: &Context) {
    let _ = fs::remove_file(context.notes_folder(None).join(VMM_FILES_NOTE));
}

fn safe_relative_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let mut count = 0usize;
    for component in Path::new(name).components() {
        if !matches!(component, Component::Normal(_)) {
            return false;
        }
        count += 1;
    }
    (1..=2).contains(&count)
}

fn safe_child_path(run_dir: &Path, name: &str) -> Option<PathBuf> {
    if !safe_relative_name(name) {
        return None;
    }
    let rel = Path::new(name);
    if let Some(parent) = rel.parent()
        && !parent.as_os_str().is_empty()
    {
        let dir_meta = fs::symlink_metadata(run_dir.join(parent)).ok()?;
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            return None;
        }
    }
    Some(run_dir.join(rel))
}

fn relative_to_run(run_dir: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(run_dir).ok()?.to_str()?;
    safe_relative_name(rel).then(|| rel.to_owned())
}

/// Returns `(relative_name, socket_only)` candidates for all runtime sockets, PID files, SHM files,
/// and wake FIFOs that `guesthouse-vmm` and its companion helpers may create for `native_plan`.
/// Diagnostic logs (`output.log`, `*.log`) are never included.
fn candidate_paths(plan: &VmPlan, native_plan: &NativeVmmLaunchPlan) -> Vec<(String, bool)> {
    let mut entries: BTreeMap<String, bool> = BTreeMap::new();
    let mut add = |name: String, socket_only: bool| {
        if safe_relative_name(&name) {
            entries.entry(name).and_modify(|s| *s &= socket_only).or_insert(socket_only);
        }
    };

    for name in [VMM_PID_FILE, VMM_CONTROL_SOCKET, SERIAL_SOCKET, INPUT_SOCKET, NATIVE_FORWARDS_FILE] {
        add(name.to_owned(), false);
    }
    // On GPU-PV Windows runs `guesthouse-daemon` owns `frames.sock` while `guesthouse-vmm` uses
    // `boot-frames.sock`. Only track the frame socket owned by this VMM / virgl-worker.
    add(if plan.is_gpu() { BOOT_FRAME_SOCKET } else { FRAME_SOCKET }.to_owned(), false);

    for name in serial_ports::sockets(plan) {
        add(name, false);
    }
    for name in HV_SOCKETS {
        add(name.to_owned(), true);
    }
    for name in GH_BUS_FILES {
        add(name.to_owned(), false);
    }
    for spec in &native_plan.helpers {
        if let Some(rel) = relative_to_run(&plan.run_folder, &spec.socket) {
            add(rel, false);
        }
        match spec.kind {
            NativeHelperKind::Virgl => {
                add(VIRGL_STATS_SOCKET.to_owned(), false);
                add(FRAME_SOCKET.to_owned(), false);
            }
            NativeHelperKind::Nvfwd => {
                add(NVFWD_SHOW_SOCKET.to_owned(), false);
                add(NVFWD_SHOW_DISPLAY.to_owned(), false);
            }
            _ => {}
        }
    }
    if let Some(ref tpm) = native_plan.tpm
        && let Some(rel) = relative_to_run(&plan.run_folder, &tpm.socket)
    {
        add(rel, false);
    }

    entries.into_iter().collect()
}

fn snapshot_candidates(run_dir: &Path, candidates: &[(String, bool)]) -> Vec<RecordedFile> {
    let mut recorded = Vec::new();
    for (name, socket_only) in candidates {
        let Some(path) = safe_child_path(run_dir, name) else { continue };
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        if meta.file_type().is_symlink() || meta.is_dir() {
            continue;
        }
        if *socket_only && !meta.file_type().is_socket() {
            continue;
        }
        recorded.push(RecordedFile {
            name: name.clone(),
            dev: meta.dev(),
            ino: meta.ino(),
            socket_only: *socket_only,
        });
    }
    recorded
}

/// Captures any candidate files still present right after stale-file cleanup (for example a
/// non-socket file kept by `remove_native_files`), so failure cleanup never removes pre-existing
/// entries.
pub(super) fn snapshot_baseline(
    plan: &VmPlan,
    native_plan: &NativeVmmLaunchPlan,
) -> HashSet<(String, u64, u64)> {
    let candidates = candidate_paths(plan, native_plan);
    snapshot_candidates(&plan.run_folder, &candidates)
        .into_iter()
        .map(|rec| (rec.name, rec.dev, rec.ino))
        .collect()
}

/// Records all runtime files created by this native run (excluding `baseline`) into
/// `<notes>/vmm-files.json`, returning the manifest file's `(dev, ino)` if written.
pub(super) fn record_manifest(
    context: &Context,
    plan: &VmPlan,
    native_plan: &NativeVmmLaunchPlan,
    baseline: &HashSet<(String, u64, u64)>,
    vmm_pid: Option<u32>,
    vmm_started: Option<u64>,
) -> Option<(u64, u64)> {
    let candidates = candidate_paths(plan, native_plan);
    let files: Vec<RecordedFile> = snapshot_candidates(&plan.run_folder, &candidates)
        .into_iter()
        .filter(|rec| !baseline.contains(&(rec.name.clone(), rec.dev, rec.ino)))
        .collect();
    let manifest = RunFilesManifest { run_dir: plan.run_folder.clone(), vmm_pid, vmm_started, files };
    let encoded = serde_json::to_vec(&manifest).ok()?;
    let notes = context.notes_folder(None);
    crate::context::make_private_folder(&notes).ok()?;
    let path = notes.join(VMM_FILES_NOTE);
    write_private_file(&path, &encoded).ok()?;
    regular_file_id(&path)
}

fn matches_recorded(run_dir: &Path, rec: &RecordedFile) -> Option<PathBuf> {
    let path = safe_child_path(run_dir, &rec.name)?;
    let meta = fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || meta.is_dir() {
        return None;
    }
    if rec.socket_only && !meta.file_type().is_socket() {
        return None;
    }
    (meta.dev() == rec.dev && meta.ino() == rec.ino).then_some(path)
}

fn clean_matching_files(run_dir: &Path, files: &[RecordedFile]) {
    for rec in files {
        if let Some(path) = matches_recorded(run_dir, rec) {
            let _ = fs::remove_file(path);
        }
    }
}

fn note_still_matches_vmm(notes: &Path, vmm_pid: u32, vmm_started: u64) -> bool {
    let path = notes.join(VMM_NOTE_FILE);
    let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let Ok(file) = OpenOptions::new().read(true).custom_flags(flags.bits() as i32).open(&path) else {
        return !path.exists();
    };
    let mut text = String::new();
    if file.take(128).read_to_string(&mut text).is_err() {
        return false;
    }
    let mut parts = text.split_whitespace();
    let pid = parts.next().and_then(|s| s.parse::<u32>().ok());
    let started = parts.next().and_then(|s| s.parse::<u64>().ok());
    pid == Some(vmm_pid) && started == Some(vmm_started) && parts.next().is_none()
}

/// Cleans up runtime files created during a failed `start_native` attempt once its VMM, helpers,
/// and daemon have been stopped. Returns `true` if this run still owned the slot (meaning native
/// notes may also be cleared).
pub(super) fn clean_failed_start(
    context: &Context,
    plan: &VmPlan,
    native_plan: &NativeVmmLaunchPlan,
    baseline: &HashSet<(String, u64, u64)>,
    run_owner: Option<(u64, u64)>,
    vmm_note: Option<(u32, u64)>,
    manifest_id: Option<(u64, u64)>,
) -> bool {
    if any_vm_in_slot(context, None) || !bus_helper_processes(context, None).is_empty() {
        return false;
    }
    let notes = context.notes_folder(None);
    if run_owner.is_some() && regular_file_id(&notes.join(MACHINE_NOTE)) != run_owner {
        return false;
    }
    if let Some((pid, started)) = vmm_note
        && !note_still_matches_vmm(&notes, pid, started)
    {
        return false;
    }
    let candidates = candidate_paths(plan, native_plan);
    let created: Vec<RecordedFile> = snapshot_candidates(&plan.run_folder, &candidates)
        .into_iter()
        .filter(|rec| !baseline.contains(&(rec.name.clone(), rec.dev, rec.ino)))
        .collect();
    clean_matching_files(&plan.run_folder, &created);
    if let Some(expected) = manifest_id {
        let path = notes.join(VMM_FILES_NOTE);
        if regular_file_id(&path) == Some(expected) {
            let _ = fs::remove_file(path);
        }
    }
    true
}

fn read_manifest(context: &Context, slot: Slot) -> Option<(RunFilesManifest, (u64, u64))> {
    let path = context.paths.notes_folder(slot).join(VMM_FILES_NOTE);
    let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = OpenOptions::new().read(true).custom_flags(flags.bits() as i32).open(&path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_MANIFEST_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_MANIFEST_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return None;
    }
    let manifest: RunFilesManifest = serde_json::from_slice(&bytes).ok()?;
    if manifest.run_dir != context.paths.run_folder(slot) {
        return None;
    }
    Some((manifest, (meta.dev(), meta.ino())))
}

fn recorded_vmm_alive(context: &Context, manifest: &RunFilesManifest) -> bool {
    let (Some(pid), Some(started)) = (manifest.vmm_pid, manifest.vmm_started) else {
        return false;
    };
    Seen { pid, started }.is_alive(context)
}

/// Removes runtime files recorded in `<notes>/vmm-files.json` for `slot` whose `(dev, ino)` still
/// match, once no VM or companion helper is running in the slot.
pub(crate) fn clean_recorded_files(context: &Context, slot: Option<Slot>) {
    let slot = slot.unwrap_or(context.slot);
    if context.second_instance() {
        return;
    }
    let Some((manifest, manifest_id)) = read_manifest(context, slot) else {
        return;
    };
    if recorded_vmm_alive(context, &manifest)
        || any_vm_in_slot(context, Some(slot))
        || !bus_helper_processes(context, Some(slot)).is_empty()
    {
        return;
    }
    clean_matching_files(&manifest.run_dir, &manifest.files);
    let notes = context.paths.notes_folder(slot);
    let manifest_path = notes.join(VMM_FILES_NOTE);
    if regular_file_id(&manifest_path) == Some(manifest_id) {
        let _ = fs::remove_file(manifest_path);
    }
    if let (Some(pid), Some(started)) = (manifest.vmm_pid, manifest.vmm_started)
        && note_still_matches_vmm(&notes, pid, started)
    {
        let _ = fs::remove_file(notes.join(VMM_NOTE_FILE));
    }
}
