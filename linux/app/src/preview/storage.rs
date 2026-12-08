//! The Storage area's preview stages: each a name for `GUESTHOUSE_APP_PREVIEW` and what it does to
//! the app with the made-up machines (`preview/mod.rs`). The preview runs no job, so what the area
//! would read off the disk is made up here too.

use super::Stage;
use crate::actions::storage::{Read, taken_text};

use crate::app::App;
use guesthouse_app_core::host_drives::HostDrive;
use guesthouse_app_core::machine::{Drive, ExtraDisk};
use guesthouse_app_core::snapshots::Snapshot;
use guesthouse_app_core::tasks::{State, Status};
use guesthouse_ui::TabId;
use guesthouse_ui::areas::storage::{OfferedDriveVm, StorageAsk};

const EXTRA: &str = "/var/lib/guesthouse-vms/w11/disk-2.qcow2";
const DRIVE: &str = "nvme-Samsung_SSD_990_PRO_2TB_S7KHNJ0X123456";

pub const STAGES: &[Stage] = &[
    ("storage", |app| {
        app.tab = TabId::Storage;
        made_up(app);
    }),
    ("storage-running", |app| {
        app.tab = TabId::Storage;
        made_up(app);
        if let Some(entry) = app.entry_mut("w11") {
            entry.status = Status { state: State::Running, slot: Some(1), ..Status::default() };
        }
    }),
    ("storage-ask-delete", |app| {
        app.tab = TabId::Storage;
        made_up(app);
        let body = "You can no longer go back to it. The machine stays as it is now.".to_owned();
        let question =
            StorageAsk::DeleteSnapshot { tag: "a".into(), title: "Delete Clean install?".into(), body };
        app.areas.storage.asking = Some(("w11".into(), question));
    }),
    ("storage-ask-disk", |app| {
        app.tab = TabId::Storage;
        made_up(app);
        let question =
            StorageAsk::AddDisk { size: "50".into(), folder: "/var/lib/guesthouse-vms/w11".into() };
        app.areas.storage.asking = Some(("w11".into(), question));
    }),
    ("storage-ask-drive", |app| {
        app.tab = TabId::Storage;
        made_up(app);
        let offered = vec![
            OfferedDriveVm {
                id: "ata-WDC_WD40EFRX-68N32N0_WD-WCC7K1234567".into(),
                title: "WDC WD40EFRX, 4.0 TB".into(),
                subtitle: "ata-WDC_WD40EFRX-68N32N0_WD-WCC7K1234567".into(),
                can_pick: true,
            },
            OfferedDriveVm {
                id: "nvme-WD_BLACK_SN850X_1TB".into(),
                title: "WD_BLACK SN850X, 1.0 TB".into(),
                subtitle: "nvme-WD_BLACK_SN850X_1TB\nThis PC is using it: / is mounted from it.".into(),
                can_pick: false,
            },
        ];
        app.areas.storage.asking = Some(("w11".into(), StorageAsk::AddDrive { offered: Some(offered) }));
    }),
    ("storage-overview", |app| {
        made_up(app);
        let question = StorageAsk::Duplicate {
            name: "Windows 11 (copy)".into(),
            cost: Some(
                "Its disk of 21.4 GiB shares its blocks with the original's, so this is quick.".into(),
            ),
            throwaway: true,
            throwaway_locked: false,
            delete: false,
        };
        app.areas.storage.asking = Some(("w11".into(), question));
    }),
    ("storage-plain", |app| {
        app.tab = TabId::Storage;
        app.selected = Some("plain".into());
        if let Some(entry) = app.entry_mut("plain") {
            entry.machine.iso = "/home/me/Downloads/FreeBSD-14.2-RELEASE-amd64-disc1.iso".into();
        }
        app.areas
            .storage
            .reads
            .insert("plain".into(), Read { disk: Some(Ok(32.0)), can_hold: true, ..Read::default() });
    }),
];

/// What a read of the Windows machine would find: a disk, an extra disk, a drive this user can't open,
/// and two snapshots, one of them Guesthouse's own.
fn made_up(app: &mut App) {
    let Some(entry) = app.entry_mut("w11") else { return };
    entry.machine.extra_disks = vec![ExtraDisk { path: EXTRA.into() }];
    entry.machine.drives = vec![Drive { id: DRIVE.into() }];
    entry.machine.disk_folder = "/mnt/fast/vms".into();
    let snapshot = |tag: &str, name: &str, automatic| Snapshot {
        tag: tag.into(),
        name: name.into(),
        taken: 0,
        automatic,
    };
    let read = Read {
        disk: Some(Ok(128.0)),
        extra: [(EXTRA.to_owned(), Some(50.0))].into(),
        snapshots: vec![
            // 1 and 6 December 2026 (UTC), as the read would say them in this PC's zone.
            (snapshot("a", "Clean install", false), taken_text(1_796_149_200)),
            (snapshot("b", "Before the driver update", true), taken_text(1_796_547_720)),
        ],
        can_hold: true,
        listed: vec![HostDrive {
            id: DRIVE.into(),
            kernel_name: "nvme1n1".into(),
            bytes: 2_000_398_934_016,
            model: "Samsung SSD 990 PRO 2TB".into(),
            removable: false,
            in_use: None,
            serial: "S7KHNJ0X123456".into(),
        }],
        closed: [DRIVE.to_owned()].into(),
        ..Read::default()
    };
    app.areas.storage.reads.insert("w11".into(), read);
}
