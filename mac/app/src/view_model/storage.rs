// SPDX-License-Identifier: GPL-2.0-or-later
//! Storage view model: main disk, APFS snapshots, extra disks, Duplicate/Throwaway/Export.

use std::path::Path;

use guesthouse_core::snapshots::Shown as SnapshotShown;
use guesthouse_ui::areas::storage::{
    AutoSnapshotVm, CopiesVm, DiskVm, ExtraDiskVm, ExtraDisksVm, SnapshotRowVm, SnapshotsVm, StorageArea,
};

use crate::actions::{storage, work};
use crate::app::{App, MachineEntry};

pub fn fill(app: &App, entry: &MachineEntry, area: &mut StorageArea) {
    let m = &entry.machine;
    let stopped = !entry.is_busy();
    // While a copy, a snapshot or a disk change runs, the card says so and its buttons wait.
    let working = work::of(app, &m.id).map(work::Kind::doing);
    let off = stopped && working.is_none();
    let why = |stopped_first: &str| -> Option<String> {
        working.map(String::from).or_else(|| (!stopped).then(|| stopped_first.into()))
    };
    let st = &app.areas.storage;
    area.explained = st.explained.clone();

    let disk_path = Path::new(&m.folder).join(&m.disk);
    let file_gb =
        std::fs::metadata(&disk_path).map(|meta| (meta.len() / (1024 * 1024 * 1024)).max(1)).unwrap_or(1);
    let place = m.disk_folder.as_deref().unwrap_or("");
    let subtitle = if place.is_empty() {
        format!("{file_gb} GiB ({})", disk_path.display())
    } else {
        format!("{file_gb} GiB in {place}")
    };
    area.disk = Some(DiskVm {
        title: "Main Disk".into(),
        subtitle,
        grow_shown: true,
        can_grow: off,
        why_not: why("Shut down the machine first to grow the disk."),
    });

    let extras = m
        .extra_disks
        .iter()
        .map(|d| {
            let p = Path::new(&d.path);
            let title =
                p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| d.path.clone());
            ExtraDiskVm { title, path: d.path.clone(), can_grow: false, can_remove: off }
        })
        .collect();
    area.extra_disks = Some(ExtraDisksVm {
        note: "Additional virtual disks attached over NVMe.".into(),
        disks: extras,
        can_add: off,
        why_not: why("Shut down the machine first to change extra disks."),
    });

    let snaps = st.snapshots.get(&m.id).map(|list| map_snapshots(list));
    let blocked = working.or_else(|| storage::snapshot_blocked(app, entry));
    let take_body = match entry.state.as_str() {
        "running" | "paused" => {
            let during =
                if entry.is_running() { "pauses briefly, then keeps running" } else { "stays paused" };
            format!(
                "This saves the disks as they are now. {} {during}. After you go back, the machine boots as after a power cut. The snapshot does not keep running programs or unsaved changes.",
                m.name
            )
        }
        _ => "This saves the disks and firmware settings as they are now.".into(),
    };
    area.snapshots = Some(SnapshotsVm {
        note: "APFS clone snapshots stored inside the machine folder.".into(),
        auto: Some(AutoSnapshotVm {
            on: m.auto_snapshot,
            can_change: off,
            subtitle: "Takes a fallback snapshot automatically before startup if configuration changes."
                .into(),
        }),
        each_start: None,
        snapshots: snaps,
        can_take: blocked.is_none(),
        can_manage: off,
        take_body,
        why_not: blocked
            .or_else(|| {
                (!stopped).then_some("Shut down the machine before reverting or deleting a snapshot.")
            })
            .map(String::from),
    });

    area.copies = Some(CopiesVm {
        can: off,
        why_not: why("Shut down the machine to duplicate or export."),
        throwaway: m.throwaway,
        clean_state_behind: None,
    });

    area.asking = st.asking.as_ref().filter(|(owner, _)| owner == &m.id).map(|(_, ask)| ask.clone());
}

fn map_snapshots(list: &[SnapshotShown]) -> Vec<SnapshotRowVm> {
    list.iter()
        .map(|s| {
            let size = s
                .own_bytes
                .map(|b| format!(" · {:.1} MB own", b as f64 / (1024.0 * 1024.0)))
                .unwrap_or_default();
            let mut subtitle = format!("ID {}{size}", s.id);
            if let Some(running) = s.running {
                subtitle.push_str(" · While running");
                if !running.flushed {
                    subtitle.push_str(" · Guest disks not flushed");
                }
            }
            subtitle.push_str(&storage::excluded_disks(s));
            SnapshotRowVm {
                tag: s.id.to_string(),
                name: s.name.clone(),
                subtitle,
                automatic: s.name.starts_with("Auto"),
            }
        })
        .collect()
}
