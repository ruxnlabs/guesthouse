//! The Windows app's Hardware page: memory and processors, the graphics card, and what the machine's
//! firmware has. What is changed here waits in the window's note of unsaved changes, which saves it.
//!
//! What the window's own pages share is here too: their column, and how a control reaches the host.

use crate::areas::Emit;
use crate::components::{
    Section, notice_banner, section, segmented, setting_block, setting_row, stepper, toggle_switch,
};
use crate::model::{HardwareDraftVm, MachineVm, UiAction};
use crate::theme::Palette;
use gpui::{AnyElement, App, ClickEvent, Div, IntoElement, ParentElement, Styled, Window, div, px};

/// The space between a page's sections, as Settings has it.
const BETWEEN: f32 = 18.0;
/// What the note of unsaved changes covers of the page's end, with a little space over it.
const UNDER_NOTE: f32 = 56.0;

/// A click handler that sends `action` to the host.
pub(crate) fn on(
    emit: &dyn Fn() -> Emit,
    action: UiAction,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let emit = emit();
    move |_, window, cx| emit(action.clone(), window, cx)
}

/// A page's sections under each other. While the note of unsaved changes shows (`staged`), the page
/// ends higher, so that its last row can be scrolled clear of the note.
pub(crate) fn page_column(staged: bool) -> Div {
    let column = div().w_full().min_w_0().flex().flex_col().gap(px(BETWEEN));
    if staged { column.pb(px(UNDER_NOTE)) } else { column }
}

/// Draws the Hardware page.
pub fn render_hardware(m: &MachineVm, p: &Palette, emit: &dyn Fn() -> Emit) -> Div {
    let hw = &m.hardware;
    // Beside changes the hint is why the service refused them, which the note at the page's foot has
    // no room to say in full. Otherwise it is why nothing here can be changed now.
    let (refused, locked) = match &hw.apply_hint {
        Some(hint) if hw.dirty => (Some(hint), ""),
        hint => (None, hint.as_deref().unwrap_or_default()),
    };
    page_column(hw.dirty || hw.saving)
        .children(refused.map(|why| notice_banner(why, false, p)))
        .child(processor(hw, locked, p, emit))
        .child(graphics(hw, p, emit))
        .children(hw.show_tpm.then(|| security(hw, p, emit)))
}

fn switch(
    id: &'static str,
    (title, about): (&str, &str),
    now: bool,
    action: UiAction,
    hw: &HardwareDraftVm,
    p: &Palette,
    emit: &dyn Fn() -> Emit,
) -> Div {
    let control = toggle_switch(id, now, hw.can_edit, p, on(emit, action));
    setting_row(title, about, control.into_any_element(), p)
}

fn processor(hw: &HardwareDraftVm, locked: &str, p: &Palette, emit: &dyn Fn() -> Emit) -> Section {
    let step = |id: &str, value: String, now, (least, most), change: fn(i32) -> UiAction| -> AnyElement {
        stepper(
            id,
            &value,
            hw.can_edit && now > least,
            hw.can_edit && now < most,
            p,
            on(emit, change(-1)),
            on(emit, change(1)),
        )
        .into_any_element()
    };
    let memory = step(
        "hw-mem",
        format!("{} GB", hw.memory_gb),
        hw.memory_gb,
        (hw.memory_min_gb, hw.memory_max_gb),
        UiAction::HardwareDeltaMemory,
    );
    let cpus = step(
        "hw-cpu",
        format!("{} vCPUs", hw.cpus),
        hw.cpus,
        (hw.cpus_min, hw.cpus_max),
        UiAction::HardwareDeltaCpu,
    );
    section("Processor and Memory", p)
        .note(locked)
        .child(setting_row(
            "Memory",
            &format!("From {} to {} GB", hw.memory_min_gb, hw.memory_max_gb),
            memory,
            p,
        ))
        .child(setting_row("Processors", &format!("From {} to {} vCPUs", hw.cpus_min, hw.cpus_max), cpus, p))
        .child(switch(
            "hw-nested",
            (
                "Nested Virtualization",
                "Lets the machine run hypervisors or WSL2 of its own, if this CPU can.",
            ),
            hw.nested_virtualization,
            UiAction::HardwareToggleNested,
            hw,
            p,
            emit,
        ))
}

fn graphics(hw: &HardwareDraftVm, p: &Palette, emit: &dyn Fn() -> Emit) -> Section {
    let chosen = hw.gpu_modes.iter().position(|mode| *mode == hw.gpu_mode);
    let modes = segmented("hw-gpu", &hw.gpu_modes, chosen, hw.can_edit, p, |n| {
        on(emit, UiAction::HardwareSelectGpuMode(hw.gpu_modes[n].clone()))
    });
    section("Graphics", p)
        // As many choices as this PC has cards, so they go under the words.
        .child(setting_block("Graphics Acceleration", &hw.gpu_name, start(modes), p))
        .children(hw.show_dlss.then(|| {
            switch(
                "hw-dlss",
                ("DLSS / NVAPI Wrapper", "Exposes DLSS and NVIDIA APIs inside supported Windows guests."),
                hw.dlss,
                UiAction::HardwareToggleDlss,
                hw,
                p,
                emit,
            )
        }))
}

fn security(hw: &HardwareDraftVm, p: &Palette, emit: &dyn Fn() -> Emit) -> Section {
    section("Security", p).child(switch(
        "hw-tpm",
        ("Virtual TPM 2.0", "The Trusted Platform Module that Windows 11 and BitLocker require."),
        hw.tpm,
        UiAction::HardwareToggleTpm,
        hw,
        p,
        emit,
    ))
}

/// `control` at the start of its line and no wider than it is, where a column would stretch it.
pub(crate) fn start(control: Div) -> AnyElement {
    div().w_full().flex().child(control).into_any_element()
}
