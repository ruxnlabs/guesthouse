//! Storage tab: Disk resize/move, Shared Folders with Browse/Read-Only, Snapshots, and Drive setup.

use crate::components::{
    BtnKind, card, card_header, clickable_btn, notice_banner, pill_badge, setting_row, stepper,
    text_field_box, toggle_switch,
};
use crate::model::{MachineVm, UiAction};
use crate::text_input::{FieldFocus, TextFieldId};
use crate::theme::Palette;
use gpui::{Div, IntoElement, ParentElement, SharedString, Styled, div, px};

/// Renders the Storage tab without misplaced installer or machine lifecycle actions.
pub fn render_storage(
    m: &MachineVm,
    focus: FieldFocus,
    p: &Palette,
    on_focus_field: impl Fn(TextFieldId, &mut gpui::Window, &mut gpui::App) + Clone + 'static,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let st = &m.storage;

    if m.is_drive {
        return render_drive_storage(st, p, emit_clone);
    }

    let e_disk_dec = emit_clone();
    let e_disk_inc = emit_clone();
    let e_grow = emit_clone();
    let e_move = emit_clone();
    let e_move_def = emit_clone();
    let e_add_share = emit_clone();
    let e_undo_sh = emit_clone();
    let e_save_sh = emit_clone();
    let e_take_snap = emit_clone();

    let min_disk = st.disk_current_gb.unwrap_or(24).max(16);
    let mut disk_card = card(p)
        .child(card_header("Virtual Disk & Location", None, p))
        .child(setting_row(
            "Disk capacity (GB)",
            &st.disk_current_label,
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(stepper(
                    "st-disk-step",
                    &format!("{} GB", st.disk_gb),
                    st.can_edit && st.disk_gb > min_disk,
                    st.can_edit && st.disk_gb < 2048,
                    p,
                    move |_, w, cx| e_disk_dec(UiAction::StorageDeltaDisk(-16), w, cx),
                    move |_, w, cx| e_disk_inc(UiAction::StorageDeltaDisk(16), w, cx),
                ))
                .child(clickable_btn(
                    "st-grow",
                    "Grow Disk",
                    BtnKind::Primary,
                    st.can_grow,
                    p,
                    move |_, w, cx| e_grow(UiAction::GrowDisk, w, cx),
                ))
                .into_any_element(),
            p,
        ))
        .child(setting_row(
            "Disk folder",
            &st.disk_folder,
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(clickable_btn(
                    "st-move",
                    "Move...",
                    BtnKind::Secondary,
                    st.can_move,
                    p,
                    move |_, w, cx| e_move(UiAction::MoveDisks, w, cx),
                ))
                .child(clickable_btn(
                    "st-move-default",
                    "Default Place",
                    BtnKind::Secondary,
                    st.can_move,
                    p,
                    move |_, w, cx| e_move_def(UiAction::MoveDisksDefault, w, cx),
                ))
                .into_any_element(),
            p,
        ));

    if let Some(prob) = &st.disk_problem {
        disk_card = disk_card.child(notice_banner(prob, true, p));
    }

    let mut shares_card = card(p).child(
        div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .child(card_header("Shared Folders", Some("VirtioFS"), p))
            .child(clickable_btn(
                "st-add-share",
                "Add Folder...",
                BtnKind::Secondary,
                st.can_edit,
                p,
                move |_, w, cx| e_add_share(UiAction::AddSharedFolder, w, cx),
            )),
    );

    if st.shares.is_empty() {
        shares_card = shares_card.child(
            div()
                .text_size(px(12.0))
                .text_color(p.muted)
                .child("No host folders shared with this machine."),
        );
    } else {
        for sh in &st.shares {
            let idx = sh.index;
            let e_br = emit_clone();
            let e_ro = emit_clone();
            let e_rm = emit_clone();
            shares_card = shares_card.child(setting_row(
                &sh.name,
                if sh.host_path.is_empty() { "No folder chosen yet" } else { &sh.host_path },
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(clickable_btn(
                        SharedString::from(format!("st-br-share-{idx}")),
                        "Browse...",
                        BtnKind::Secondary,
                        st.can_edit,
                        p,
                        move |_, w, cx| e_br(UiAction::BrowseShareRow(idx), w, cx),
                    ))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .child(div().text_size(px(11.5)).text_color(p.subtext).child("Read-only"))
                            .child(toggle_switch(
                                SharedString::from(format!("st-ro-share-{idx}")),
                                sh.read_only,
                                st.can_edit,
                                p,
                                move |_, w, cx| e_ro(UiAction::ToggleShareReadOnly(idx), w, cx),
                            )),
                    )
                    .child(clickable_btn(
                        SharedString::from(format!("st-rm-share-{idx}")),
                        "Remove",
                        BtnKind::Ghost,
                        st.can_edit,
                        p,
                        move |_, w, cx| e_rm(UiAction::RemoveSharedFolder(idx.to_string()), w, cx),
                    ))
                    .into_any_element(),
                p,
            ));
        }
    }

    if let Some(prob) = &st.shares_problem {
        shares_card = shares_card.child(notice_banner(prob, true, p));
    }

    shares_card = shares_card.child(
        div()
            .w_full()
            .flex()
            .justify_end()
            .gap(px(8.0))
            .child(clickable_btn(
                "st-undo",
                "Undo",
                BtnKind::Secondary,
                st.dirty && st.can_edit && !st.saving,
                p,
                move |_, w, cx| e_undo_sh(UiAction::UndoMachineSettings, w, cx),
            ))
            .child(clickable_btn(
                "st-save",
                if st.saving { "Saving..." } else { "Save Folders" },
                BtnKind::Primary,
                st.dirty && st.can_edit && !st.saving,
                p,
                move |_, w, cx| e_save_sh(UiAction::SaveStorage, w, cx),
            )),
    );

    let mut snap_card = card(p).child(card_header("Snapshots", Some("Saved disk states"), p)).child(
        div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(
                div().flex_1().child(text_field_box(
                    "st-snap-name",
                    TextFieldId::SnapshotName,
                    &st.snapshot_name_input,
                    "Snapshot label (e.g. Clean state)",
                    focus,
                    p,
                    on_focus_field,
                )),
            )
            .child(clickable_btn(
                "st-take-snap",
                if st.snapshot_busy { "Saving..." } else { "Save Snapshot" },
                BtnKind::Primary,
                st.can_snapshot && !st.snapshot_busy,
                p,
                move |_, w, cx| e_take_snap(UiAction::TakeSnapshot, w, cx),
            )),
    );

    for snap in &st.snapshots {
        let s_restore = snap.name.clone();
        let s_del = snap.name.clone();
        let e_res = emit_clone();
        let e_del = emit_clone();
        snap_card = snap_card.child(setting_row(
            &snap.name,
            &format!("{} · {}", snap.created_label, snap.size_label),
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(clickable_btn(
                    SharedString::from(format!("st-restore-{}", snap.name)),
                    "Restore",
                    BtnKind::Secondary,
                    st.can_rollback && !st.snapshot_busy,
                    p,
                    move |_, w, cx| e_res(UiAction::RestoreSnapshot(s_restore.clone()), w, cx),
                ))
                .child(clickable_btn(
                    SharedString::from(format!("st-del-snap-{}", snap.name)),
                    "Delete",
                    BtnKind::Danger,
                    !st.snapshot_busy,
                    p,
                    move |_, w, cx| e_del(UiAction::DeleteSnapshot(s_del.clone()), w, cx),
                ))
                .into_any_element(),
            p,
        ));
    }

    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(disk_card)
        .child(shares_card)
        .child(snap_card)
}

fn render_drive_storage(
    st: &crate::model::StorageVm,
    p: &Palette,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let e_setup = emit_clone();
    let e_remove = emit_clone();
    let e_recheck = emit_clone();

    let summary_card = card(p)
        .child(card_header("Physical Drive Partitions", None, p))
        .child(
            div()
                .text_size(px(13.0))
                .text_color(p.text)
                .child(st.drive_summary.clone().unwrap_or_default()),
        )
        .child(
            div()
                .text_size(px(12.0))
                .text_color(p.subtext)
                .child("No virtual disk, snapshots, or shared folders."),
        );

    let (fg, bg) = match st.drive_check_tone {
        1 => (p.green, p.green_bg),
        2 => (p.amber, p.amber_bg),
        3 => (p.red, p.red_bg),
        _ => (p.subtext, p.surface0),
    };

    let mut setup_card = card(p).child(card_header("Guesthouse in its system", None, p));
    if let Some(badge) = &st.drive_check_badge {
        setup_card = setup_card.child(pill_badge(badge, fg, bg, true));
    }
    if let Some(line) = &st.drive_check_line {
        setup_card = setup_card.child(div().text_size(px(12.5)).text_color(p.subtext).child(line.clone()));
    }
    setup_card = setup_card.child(
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .child(clickable_btn(
                "st-drv-setup",
                "Set up for Guesthouse...",
                BtnKind::Primary,
                st.drive_can_setup,
                p,
                move |_, w, cx| e_setup(UiAction::AskDriveSetup { remove: false }, w, cx),
            ))
            .child(clickable_btn(
                "st-drv-remove",
                "Remove Guesthouse...",
                BtnKind::Secondary,
                st.drive_can_remove,
                p,
                move |_, w, cx| e_remove(UiAction::AskDriveSetup { remove: true }, w, cx),
            ))
            .child(clickable_btn(
                "st-drv-recheck",
                "Look Again",
                BtnKind::Secondary,
                st.drive_can_recheck,
                p,
                move |_, w, cx| e_recheck(UiAction::RecheckDrive, w, cx),
            )),
    );

    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(summary_card)
        .child(setup_card)
}
