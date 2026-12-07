//! Hardware tab: memory, CPUs, GPU-PV card selection, DLSS/NVAPI, TPM 2.0, and Nested Virtualization.

use crate::components::{
    BtnKind, DivWhenExt, card, card_header, clickable_btn, notice_banner, setting_row, stepper,
    toggle_switch,
};
use crate::model::{MachineVm, UiAction};
use crate::theme::Palette;
use gpui::{
    CursorStyle, Div, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};

/// Renders the Hardware tab.
pub fn render_hardware(
    m: &MachineVm,
    p: &Palette,
    emit_clone: impl Fn() -> Box<dyn Fn(UiAction, &mut gpui::Window, &mut gpui::App)> + Copy,
) -> Div {
    let hw = &m.hardware;
    let e_mem_dec = emit_clone();
    let e_mem_inc = emit_clone();
    let e_cpu_dec = emit_clone();
    let e_cpu_inc = emit_clone();
    let e_dlss = emit_clone();
    let e_tpm = emit_clone();
    let e_nested = emit_clone();
    let e_undo = emit_clone();
    let e_save = emit_clone();

    let mut gpu_row = div().w_full().flex().flex_wrap().items_center().gap(px(6.0));
    for mode in &hw.gpu_modes {
        let active = *mode == hw.gpu_mode;
        let m_val = mode.clone();
        let e_gpu = emit_clone();
        let mut chip = div()
            .id(SharedString::from(format!("hw-gpu-{}", mode)))
            .px(px(10.0))
            .py(px(5.0))
            .rounded(px(6.0))
            .border_1()
            .text_size(px(12.0))
            .when(active, |d| d.bg(p.accent_bg).border_color(p.accent).text_color(p.text))
            .when(!active, |d| d.bg(p.surface0).border_color(p.border).text_color(p.subtext))
            .child(mode.clone());
        if hw.can_edit {
            chip = chip
                .cursor(CursorStyle::PointingHand)
                .on_click(move |_, w, cx| e_gpu(UiAction::HardwareSelectGpuMode(m_val.clone()), w, cx));
        }
        gpu_row = gpu_row.child(chip);
    }

    let mut main_card = card(p)
        .child(card_header(
            "Compute & Graphics",
            Some(if hw.dirty { "Unsaved changes" } else { &hw.gpu_name }),
            p,
        ))
        .child(setting_row(
            "Memory",
            &format!("{} to {} GB allowed", hw.memory_min_gb, hw.memory_max_gb),
            stepper(
                "hw-mem",
                &format!("{} GB", hw.memory_gb),
                hw.can_edit && hw.memory_gb > hw.memory_min_gb,
                hw.can_edit && hw.memory_gb < hw.memory_max_gb,
                p,
                move |_, w, cx| e_mem_dec(UiAction::HardwareDeltaMemory(-1), w, cx),
                move |_, w, cx| e_mem_inc(UiAction::HardwareDeltaMemory(1), w, cx),
            )
            .into_any_element(),
            p,
        ))
        .child(setting_row(
            "Processors",
            &format!("{} to {} vCPUs allowed", hw.cpus_min, hw.cpus_max),
            stepper(
                "hw-cpu",
                &format!("{} vCPU", hw.cpus),
                hw.can_edit && hw.cpus > hw.cpus_min,
                hw.can_edit && hw.cpus < hw.cpus_max,
                p,
                move |_, w, cx| e_cpu_dec(UiAction::HardwareDeltaCpu(-1), w, cx),
                move |_, w, cx| e_cpu_inc(UiAction::HardwareDeltaCpu(1), w, cx),
            )
            .into_any_element(),
            p,
        ))
        .child(
            div()
                .w_full()
                .py(px(8.0))
                .border_t_1()
                .border_color(p.border)
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text)
                                .child("Graphics acceleration"),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(p.subtext)
                                .child(hw.gpu_name.clone()),
                        ),
                )
                .child(gpu_row),
        );

    if hw.show_dlss {
        main_card = main_card.child(setting_row(
            "DLSS / NVAPI wrapper",
            "Exposes DLSS and NVIDIA APIs inside supported Windows guests.",
            toggle_switch("hw-dlss", hw.dlss, hw.can_edit, p, move |_, w, cx| {
                e_dlss(UiAction::HardwareToggleDlss, w, cx)
            })
            .into_any_element(),
            p,
        ));
    }
    if hw.show_tpm {
        main_card = main_card.child(setting_row(
            "TPM 2.0",
            "Virtual Trusted Platform Module required by Windows 11 and BitLocker.",
            toggle_switch("hw-tpm", hw.tpm, hw.can_edit, p, move |_, w, cx| {
                e_tpm(UiAction::HardwareToggleTpm, w, cx)
            })
            .into_any_element(),
            p,
        ));
    }
    main_card = main_card.child(setting_row(
        "Nested virtualization",
        "Allow hypervisors or WSL2 inside the guest (CPU-dependent).",
        toggle_switch(
            "hw-nested",
            hw.nested_virtualization,
            hw.can_edit,
            p,
            move |_, w, cx| e_nested(UiAction::HardwareToggleNested, w, cx),
        )
        .into_any_element(),
        p,
    ));

    if let Some(hint) = &hw.apply_hint {
        main_card = main_card.child(notice_banner(hint, false, p));
    }

    main_card = main_card.child(
        div()
            .w_full()
            .pt(px(4.0))
            .flex()
            .justify_end()
            .gap(px(8.0))
            .child(clickable_btn(
                "hw-undo",
                "Undo",
                BtnKind::Secondary,
                hw.dirty && hw.can_edit && !hw.saving,
                p,
                move |_, w, cx| e_undo(UiAction::UndoMachineSettings, w, cx),
            ))
            .child(clickable_btn(
                "hw-save",
                if hw.saving { "Applying..." } else { "Save Changes" },
                BtnKind::Primary,
                hw.dirty && hw.can_edit && !hw.saving,
                p,
                move |_, w, cx| e_save(UiAction::SaveHardware, w, cx),
            )),
    );

    div().w_full().min_w_0().flex().flex_col().gap(px(12.0)).child(main_card)
}
