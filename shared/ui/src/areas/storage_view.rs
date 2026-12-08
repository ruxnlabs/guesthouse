//! The Storage area, drawn: the cards it puts on a machine's tabs. The disk's size and the copies go on
//! Overview, where the GTK app has them; the rest on Storage. The questions are `storage_view/ask.rs`.

mod ask;

use super::PageCx;
use super::storage::{StorageAction, StorageArea, StorageAsk};
use crate::components::{BtnKind, card, card_header, clickable_btn, setting_row, toggle_switch};
use crate::model::{TabId, UiAction};
use gpui::{AnyElement, Div, FontWeight, IntoElement, ParentElement, SharedString, Styled, div, px};

/// Adds the area's cards for `tab` to `out`, below the tab's own.
pub(crate) fn sections(tab: TabId, area: &StorageArea, cx: &PageCx, out: &mut Vec<AnyElement>) {
    let asking = area.asking.as_ref();
    match tab {
        TabId::Overview => {
            if let Some(disk) = &area.disk {
                out.push(disk_card(disk, asking, cx).into_any_element());
            }
            if let Some(copies) = &area.copies {
                out.push(copies_card(copies, asking, cx).into_any_element());
            }
        }
        TabId::Storage => {
            if let Some(disc) = &area.disc {
                out.push(disc_card(disc, cx).into_any_element());
            }
            if let Some(drives) = &area.drives {
                out.push(drives_card(drives, asking, cx).into_any_element());
            }
            if let Some(disks) = &area.extra_disks {
                out.push(extra_disks_card(disks, asking, cx).into_any_element());
            }
            if let Some(snapshots) = &area.snapshots {
                out.push(snapshots_card(snapshots, asking, cx).into_any_element());
            }
        }
        _ => {}
    }
}

fn act(action: StorageAction) -> UiAction {
    UiAction::Storage(action)
}

/// A button that sends `action`, greyed unless `enabled`.
fn button(
    cx: &PageCx,
    id: impl Into<SharedString>,
    label: &str,
    kind: BtnKind,
    enabled: bool,
    action: StorageAction,
) -> Div {
    div().child(clickable_btn(id, label, kind, enabled, cx.p, cx.on(act(action))))
}

/// Buttons side by side, for a row's end.
fn buttons(items: impl IntoIterator<Item = Div>) -> AnyElement {
    div().flex().items_center().gap(px(6.0)).children(items).into_any_element()
}

/// A card's title with its buttons at the right.
fn header_with(title: &str, cx: &PageCx, items: impl IntoIterator<Item = Div>) -> Div {
    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .child(card_header(title, None, cx.p))
        .child(buttons(items))
}

/// The line under a card's title: what the group is, or why it can't change now.
fn note(text: &str, cx: &PageCx) -> Div {
    div().text_size(px(12.0)).text_color(cx.p.subtext).child(text.to_owned())
}

/// Why something is greyed, in the card, as the GTK app says it in a tooltip.
fn why(text: &Option<String>, cx: &PageCx) -> Option<Div> {
    text.as_ref().map(|text| div().text_size(px(11.5)).text_color(cx.p.muted).child(text.clone()))
}

fn disk_card(disk: &super::storage::DiskVm, asking: Option<&StorageAsk>, cx: &PageCx) -> Div {
    let grow = disk.grow_shown.then(|| {
        button(cx, "st-grow-disk", "Grow", BtnKind::Secondary, disk.can_grow, StorageAction::AskGrowDisk)
    });
    // GTK has the row among the machine's figures, under its name: one row, with no title of its own.
    let mut card = card(cx.p)
        .child(setting_row(&disk.title, &disk.subtitle, buttons(grow), cx.p).border_t_0().pt_0())
        .children(why(&disk.why_not, cx));
    if let Some(StorageAsk::Grow { path: None, smallest, size }) = asking {
        card = card.child(ask::grow(None, *smallest, size, cx));
    }
    card
}

fn disc_card(disc: &super::storage::DiscVm, cx: &PageCx) -> Div {
    let choose = disc.choose_shown.then(|| {
        button(cx, "st-choose-iso", "Choose", BtnKind::Secondary, disc.can_choose, StorageAction::ChooseIso)
    });
    let eject =
        button(cx, "st-eject", &disc.eject_label, BtnKind::Secondary, disc.can_eject, StorageAction::Eject);
    card(cx.p)
        .child(card_header("Disc", None, cx.p))
        .child(setting_row(&disc.title, &disc.subtitle, buttons(choose.into_iter().chain([eject])), cx.p))
        .children(why(&disc.why_not, cx))
}

fn drives_card(drives: &super::storage::DrivesVm, asking: Option<&StorageAsk>, cx: &PageCx) -> Div {
    let add =
        button(cx, "st-add-drive", "Add Drive", BtnKind::Secondary, drives.can_add, StorageAction::AddDrive);
    let mut card = card(cx.p)
        .child(header_with("Drives of This PC", cx, [add]))
        .child(note(&drives.note, cx))
        .children(why(&drives.why_not, cx));
    for (n, drive) in drives.drives.iter().enumerate() {
        let access = drive.needs_access.then(|| {
            let id = drive.id.clone();
            button(
                cx,
                format!("st-drive-access-{n}"),
                "Give Access",
                BtnKind::Secondary,
                true,
                StorageAction::GiveAccess(id),
            )
        });
        let remove = button(
            cx,
            format!("st-drive-remove-{n}"),
            "Remove",
            BtnKind::Ghost,
            true,
            StorageAction::RemoveDrive(drive.id.clone()),
        );
        card = card.child(setting_row(
            &drive.title,
            &drive.subtitle,
            buttons(access.into_iter().chain([remove])),
            cx.p,
        ));
    }
    match asking {
        Some(StorageAsk::AddDrive { offered }) => card.child(ask::add_drive(offered.as_deref(), cx)),
        Some(StorageAsk::DriveAccess { body, command }) => card.child(ask::drive_access(body, command, cx)),
        _ => card,
    }
}

fn extra_disks_card(disks: &super::storage::ExtraDisksVm, asking: Option<&StorageAsk>, cx: &PageCx) -> Div {
    let add =
        button(cx, "st-add-disk", "Add Disk", BtnKind::Secondary, disks.can_add, StorageAction::AddDisk);
    let mut card = card(cx.p)
        .child(header_with("Virtual Disks", cx, [add]))
        .child(note(&disks.note, cx))
        .children(why(&disks.why_not, cx));
    for (n, disk) in disks.disks.iter().enumerate() {
        let grow = button(
            cx,
            format!("st-extra-grow-{n}"),
            "Grow",
            BtnKind::Secondary,
            disk.can_grow,
            StorageAction::AskGrowExtra(disk.path.clone()),
        );
        let remove = button(
            cx,
            format!("st-extra-remove-{n}"),
            "Remove",
            BtnKind::Ghost,
            disk.can_remove,
            StorageAction::AskRemoveDisk(disk.path.clone()),
        );
        card = card.child(setting_row(&disk.title, &disk.path, buttons([grow, remove]), cx.p));
    }
    match asking {
        Some(StorageAsk::Grow { path: Some(path), smallest, size }) => {
            card.child(ask::grow(Some(path), *smallest, size, cx))
        }
        Some(StorageAsk::AddDisk { size, folder }) => card.child(ask::add_disk(size, folder, cx)),
        Some(StorageAsk::RemoveDisk { path }) => card.child(ask::remove_disk(path, cx)),
        _ => card,
    }
}

fn snapshots_card(snaps: &super::storage::SnapshotsVm, asking: Option<&StorageAsk>, cx: &PageCx) -> Div {
    let take = button(
        cx,
        "st-take-snapshot",
        "Take Snapshot",
        BtnKind::Secondary,
        snaps.can_take,
        StorageAction::TakeSnapshot,
    );
    let mut card = card(cx.p)
        .child(header_with("Snapshots", cx, [take]))
        .child(note(&snaps.note, cx))
        .children(why(&snaps.why_not, cx));
    if let Some(auto) = &snaps.auto {
        let switch = toggle_switch(
            "st-auto-snapshot",
            auto.on,
            auto.can_change,
            cx.p,
            cx.on(act(StorageAction::ToggleAutoSnapshot)),
        );
        card = card.child(setting_row(
            "Snapshot Before Risky Changes",
            &auto.subtitle,
            switch.into_any_element(),
            cx.p,
        ));
    }
    match &snaps.snapshots {
        None => card = card.child(setting_row("Reading the disk", "", div().into_any_element(), cx.p)),
        Some(list) if list.is_empty() => {
            card = card.child(setting_row("None yet", "", div().into_any_element(), cx.p));
        }
        Some(list) => {
            for (n, snap) in list.iter().enumerate() {
                let back = button(
                    cx,
                    format!("st-snap-back-{n}"),
                    "Go Back",
                    BtnKind::Secondary,
                    snaps.can_take,
                    StorageAction::AskGoBack(snap.tag.clone()),
                );
                let delete = button(
                    cx,
                    format!("st-snap-delete-{n}"),
                    "Delete",
                    BtnKind::Ghost,
                    snaps.can_take,
                    StorageAction::AskDeleteSnapshot(snap.tag.clone()),
                );
                let title =
                    if snap.automatic { format!("{} (Guesthouse's)", snap.name) } else { snap.name.clone() };
                card = card.child(setting_row(&title, &snap.subtitle, buttons([back, delete]), cx.p));
            }
        }
    }
    match asking {
        Some(StorageAsk::TakeSnapshot { name }) => card.child(ask::take_snapshot(name, cx)),
        Some(StorageAsk::GoBack { title, body, .. }) => card.child(ask::yes_no(title, body, "Go Back", cx)),
        Some(StorageAsk::DeleteSnapshot { title, body, .. }) => {
            card.child(ask::yes_no(title, body, "Delete", cx))
        }
        _ => card,
    }
}

fn copies_card(copies: &super::storage::CopiesVm, asking: Option<&StorageAsk>, cx: &PageCx) -> Div {
    let duplicate =
        button(cx, "st-duplicate", "Duplicate…", BtnKind::Secondary, copies.can, StorageAction::Duplicate);
    let throwaway = toggle_switch(
        "st-throwaway",
        copies.throwaway,
        copies.can,
        cx.p,
        cx.on(act(StorageAction::ToggleThrowaway)),
    );
    let export = button(cx, "st-export", "Export…", BtnKind::Secondary, copies.can, StorageAction::Export);
    let mut card = card(cx.p)
        .child(card_header("Machine", None, cx.p))
        .children(why(&copies.why_not, cx))
        .child(setting_row("Duplicate", "A copy with a disk of its own", buttons([duplicate]), cx.p));
    if let Some(StorageAsk::Duplicate { name, cost, throwaway, throwaway_locked, delete }) = asking {
        card = card.child(ask::duplicate(name, cost.as_deref(), *throwaway, *throwaway_locked, *delete, cx));
    }
    card = card.child(setting_row("Throwaway", THROWAWAY_TEXT, throwaway.into_any_element(), cx.p));
    if let Some(behind) = &copies.clean_state_behind {
        let refresh = button(
            cx,
            "st-refresh-clean",
            "Refresh Clean State",
            BtnKind::Secondary,
            copies.can,
            StorageAction::RefreshCleanState,
        );
        card = card.child(setting_row("Clean State", behind, buttons([refresh]), cx.p));
    }
    card.child(setting_row("Export", EXPORT_NOTE, buttons([export]), cx.p))
}

/// The GTK app's longer words for Throwaway and Export, which it shows behind an info button.
pub(crate) const THROWAWAY_TEXT: &str = "Starts clean every time, and what it writes to its disk is gone when it \
                                         shuts down. Its shared folder and host drives keep what is written to them.";
const EXPORT_NOTE: &str = "One file with its disk and settings, for Guesthouse on another PC. It holds the guest's \
                           password and agent token, so keep it as safe as the machine.";

/// A small bold line, for a question's title.
pub(crate) fn strong(text: &str, cx: &PageCx) -> Div {
    div().text_size(px(13.0)).font_weight(FontWeight::SEMIBOLD).text_color(cx.p.text).child(text.to_owned())
}
