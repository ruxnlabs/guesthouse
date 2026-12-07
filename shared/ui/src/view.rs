//! Root GPUI view uniting titlebar, sidebar, machine tabs, service banners, and modals.

use crate::components::{BtnKind, DivWhenExt, card, clickable_btn, notice_banner};
use crate::modals::{
    render_confirm_dialog, render_more_menu, render_palette_modal, render_settings_modal,
};
use crate::model::{AppModel, ServiceView, TabId, UiAction};
use crate::new_machine_modal::render_new_machine_modal;
use crate::overview::render_overview;
use crate::report_modal::render_report_modal;
use crate::sidebar::render_sidebar;
use crate::tabs::{render_hardware, render_network, render_sharing, render_storage};
use crate::text_input::{FieldFocus, KeyEditOutcome, TextFieldId, apply_key_edit};
use crate::theme::{BackdropMode, Palette};
use crate::titlebar::render_titlebar;
use gpui::{
    Context, Div, FocusHandle, Focusable, FontWeight, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Render, StatefulInteractiveElement, Styled, Window, div, px,
};
use std::collections::HashMap;
use std::sync::Arc;

/// Main root entity rendered inside the GPUI window.
pub struct GuesthouseView {
    pub(crate) model: AppModel,
    on_action: Arc<dyn Fn(UiAction) + Send + Sync>,
    focus_handle: FocusHandle,
    active_field: Option<TextFieldId>,
    select_all: bool,
    local_texts: HashMap<TextFieldId, String>,
    last_backdrop: BackdropMode,
}

impl GuesthouseView {
    /// Creates the view bound to an initial `AppModel` and action sink.
    pub fn new(
        initial: AppModel,
        on_action: Arc<dyn Fn(UiAction) + Send + Sync>,
        cx: &mut Context<Self>,
    ) -> Self {
        let last_backdrop = initial.backdrop;
        Self {
            model: initial,
            on_action,
            focus_handle: cx.focus_handle(),
            active_field: None,
            select_all: false,
            local_texts: HashMap::new(),
            last_backdrop,
        }
    }

    /// Replaces the displayed snapshot while preserving in-progress text field buffers.
    pub fn apply_model(&mut self, mut next: AppModel, window: &mut Window) {
        if next.should_close {
            window.remove_window();
            return;
        }
        if next.backdrop != self.last_backdrop {
            self.last_backdrop = next.backdrop;
            window.set_background_appearance(next.backdrop.window_background());
        }

        if let Some(field) = self.active_field
            && let Some(local) = self.local_texts.get(&field)
        {
            write_field_in_model(&mut next, field, local.clone());
        } else {
            self.local_texts.clear();
        }

        if next.palette.open && !self.model.palette.open {
            self.active_field = Some(TextFieldId::PaletteSearch);
            self.select_all = false;
        } else if next.new_machine.open && !self.model.new_machine.open {
            self.active_field = Some(TextFieldId::NewMachineName);
            self.select_all = false;
        } else if !next.palette.open
            && !next.new_machine.open
            && !next.report.open
            && matches!(
                self.active_field,
                Some(
                    TextFieldId::PaletteSearch
                        | TextFieldId::NewMachineName
                        | TextFieldId::NewMachineInstaller
                        | TextFieldId::NewMachineUser
                        | TextFieldId::NewMachineLocation
                        | TextFieldId::NewMachineShareFolder
                        | TextFieldId::ReportNote
                        | TextFieldId::ReportContact
                        | TextFieldId::CustomBgColor
                        | TextFieldId::CustomSurfaceColor
                        | TextFieldId::CustomTextColor
                        | TextFieldId::CustomAccentColor
                )
            )
        {
            self.active_field = None;
            self.select_all = false;
            self.local_texts.clear();
        }

        self.model = next;
    }

    fn emit_action(&mut self, action: UiAction, window: &mut Window, cx: &mut Context<Self>) {
        match &action {
            UiAction::CloseWindow => window.remove_window(),
            UiAction::MinimizeWindow => window.minimize_window(),
            UiAction::MaximizeOrRestoreWindow => window.zoom_window(),
            UiAction::ToggleSidebar => {
                self.model.sidebar_open = !self.model.sidebar_open;
                cx.notify();
            }
            UiAction::SelectMachine(name) => {
                self.model.selected_machine = Some(name.clone());
                self.model.more_menu_open = false;
                cx.notify();
            }
            UiAction::SelectTab(tab) => {
                self.model.active_tab = *tab;
                self.model.more_menu_open = false;
                cx.notify();
            }
            UiAction::SetTheme(t) => {
                self.model.theme = *t;
                cx.notify();
            }
            UiAction::SetAccent(a) => {
                self.model.accent = *a;
                cx.notify();
            }
            UiAction::SetBackdrop(b) => {
                self.model.backdrop = *b;
                self.last_backdrop = *b;
                window.set_background_appearance(b.window_background());
                cx.notify();
            }
            UiAction::OpenPalette => {
                self.model.palette.open = true;
                self.active_field = Some(TextFieldId::PaletteSearch);
                self.select_all = false;
                window.focus(&self.focus_handle);
                cx.notify();
            }
            UiAction::CloseModal => {
                self.model.palette.open = false;
                self.model.new_machine.open = false;
                self.model.settings.open = false;
                self.model.report.open = false;
                self.model.dialog = None;
                self.model.more_menu_open = false;
                self.active_field = None;
                self.select_all = false;
                self.local_texts.clear();
                cx.notify();
            }
            _ => {}
        }
        (self.on_action)(action);
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let ctrl = event.keystroke.modifiers.control;
        let alt = event.keystroke.modifiers.alt;

        if ctrl && !alt && key == "k" {
            self.emit_action(UiAction::OpenPalette, window, cx);
            return;
        }

        if self.model.palette.open {
            if key == "up" || key == "down" {
                let delta = if key == "up" { -1 } else { 1 };
                self.emit_action(UiAction::PaletteMove(delta), window, cx);
                return;
            }
            if key == "enter" {
                self.emit_action(UiAction::PaletteRunSelected, window, cx);
                return;
            }
        }

        if let Some(field) = self.active_field {
            let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
            let mut buf = read_field_from_model(&self.model, field);
            match apply_key_edit(
                &mut buf,
                &mut self.select_all,
                key,
                event.keystroke.key_char.as_deref(),
                ctrl,
                alt,
                clipboard.as_deref(),
            ) {
                KeyEditOutcome::Changed => {
                    self.local_texts.insert(field, buf.clone());
                    write_field_in_model(&mut self.model, field, buf.clone());
                    (self.on_action)(UiAction::TextChanged { field, value: buf });
                    cx.notify();
                }
                KeyEditOutcome::Handled => {
                    cx.notify();
                }
                KeyEditOutcome::Submit => {
                    if field == TextFieldId::SnapshotName {
                        self.emit_action(UiAction::TakeSnapshot, window, cx);
                    } else if field == TextFieldId::NewMachineName {
                        self.emit_action(UiAction::SubmitNewMachine, window, cx);
                    }
                }
                KeyEditOutcome::Escape => {
                    self.emit_action(UiAction::CloseModal, window, cx);
                }
                KeyEditOutcome::Ignored => {}
            }
        } else if key == "escape" {
            self.emit_action(UiAction::CloseModal, window, cx);
        }
    }
}

impl Focusable for GuesthouseView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for GuesthouseView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let os_appearance = window.appearance();
        let p = Palette::build(
            self.model.theme,
            self.model.accent,
            self.model.backdrop,
            &self.model.custom_theme,
            os_appearance,
        );
        let entity = cx.entity().clone();
        let entity_focus = entity.clone();

        let emit_factory = || {
            let ent = entity.clone();
            Box::new(move |action: UiAction, win: &mut Window, app: &mut gpui::App| {
                ent.update(app, |view, view_cx| view.emit_action(action, win, view_cx));
            }) as Box<dyn Fn(UiAction, &mut Window, &mut gpui::App)>
        };

        let focus = FieldFocus {
            active: self.active_field,
            select_all: self.select_all,
        };
        let on_focus_field = Arc::new({
            let ent = entity_focus.clone();
            move |field: TextFieldId, win: &mut Window, app: &mut gpui::App| {
                ent.update(app, |view, view_cx| {
                    view.active_field = Some(field);
                    view.select_all = false;
                    win.focus(&view.focus_handle);
                    view_cx.notify();
                });
            }
        });
        let focus_cb = {
            let f = Arc::clone(&on_focus_field);
            move |field: TextFieldId, win: &mut Window, app: &mut gpui::App| f(field, win, app)
        };

        let titlebar = render_titlebar(&self.model, &p, &|_, _, _| {}, emit_factory);

        let mut content = div()
            .id("main-scroll")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .bg(p.main_bg)
            .overflow_y_scroll()
            .overflow_x_hidden()
            .p(px(20.0))
            .flex()
            .flex_col()
            .gap(px(14.0));

        if let Some(news) = &self.model.news {
            let e_news = emit_factory();
            content = content.child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .rounded(px(10.0))
                    .bg(p.accent_bg)
                    .border_1()
                    .border_color(p.accent)
                    .px(px(14.0))
                    .py(px(10.0))
                    .child(div().text_size(px(12.5)).text_color(p.text).child(news.clone()))
                    .child(clickable_btn("news-dismiss", "Dismiss", BtnKind::Secondary, true, &p, move |_, w, cx| {
                        e_news(UiAction::DismissNews, w, cx)
                    })),
            );
        }

        content = match &self.model.service {
            ServiceView::Connecting => content.child(
                card(&p).child(
                    div()
                        .text_size(px(13.5))
                        .text_color(p.subtext)
                        .child("Connecting to the Guesthouse background service..."),
                ),
            ),
            ServiceView::NeedsOwner {
                note,
                action_label,
                busy,
            } => {
                let e_owner = emit_factory();
                content.child(
                    card(&p)
                        .child(notice_banner(note, false, &p))
                        .child(clickable_btn(
                            "svc-owner-btn",
                            action_label,
                            BtnKind::Primary,
                            !*busy,
                            &p,
                            move |_, w, cx| e_owner(UiAction::RunAssignOwner, w, cx),
                        )),
                )
            }
            ServiceView::ServiceAway {
                reason,
                retry_label,
            } => {
                let e_retry = emit_factory();
                content.child(
                    card(&p)
                        .child(notice_banner(reason, true, &p))
                        .child(clickable_btn(
                            "svc-retry-btn",
                            retry_label,
                            BtnKind::Primary,
                            true,
                            &p,
                            move |_, w, cx| e_retry(UiAction::RetryService, w, cx),
                        )),
                )
            }
            ServiceView::Ready => {
                if let Some(m) = self.model.current_machine() {
                    let tab_el = match self.model.active_tab {
                        TabId::Overview => render_overview(&self.model, m, &p, emit_factory),
                        TabId::Sharing => render_sharing(m, &p, emit_factory),
                        TabId::Hardware => render_hardware(m, &p, emit_factory),
                        TabId::Network => render_network(
                            &self.model,
                            m,
                            focus,
                            &p,
                            focus_cb.clone(),
                            emit_factory,
                        ),
                        TabId::Storage => render_storage(
                            m,
                            focus,
                            &p,
                            focus_cb.clone(),
                            emit_factory,
                        ),
                    };
                    content.child(tab_el)
                } else {
                    let e_new = emit_factory();
                    content.child(
                        card(&p)
                            .child(
                                div()
                                    .text_size(px(16.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child("Welcome to Guesthouse"),
                            )
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .text_color(p.subtext)
                                    .child("Create a virtual machine to get started."),
                            )
                            .child(clickable_btn(
                                "empty-new-vm",
                                "+ New Machine",
                                BtnKind::Primary,
                                true,
                                &p,
                                move |_, w, cx| e_new(UiAction::OpenNewMachine, w, cx),
                            )),
                    )
                }
            }
        };

        let modal_node: Option<Div> = if let Some(dlg) = &self.model.dialog {
            Some(render_confirm_dialog(dlg, &p, emit_factory))
        } else if self.model.palette.open {
            Some(render_palette_modal(
                &self.model.palette,
                focus,
                &p,
                focus_cb.clone(),
                emit_factory,
            ))
        } else if self.model.new_machine.open {
            Some(render_new_machine_modal(
                &self.model.new_machine,
                focus,
                &p,
                focus_cb.clone(),
                emit_factory,
            ))
        } else if self.model.settings.open {
            Some(render_settings_modal(
                &self.model,
                &self.model.settings,
                focus,
                &p,
                focus_cb,
                emit_factory,
            ))
        } else if self.model.report.open {
            Some(render_report_modal(
                &self.model.report,
                focus,
                &p,
                focus_cb,
                emit_factory,
            ))
        } else {
            None
        };

        let body = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .w_full()
            .flex()
            .overflow_hidden()
            .when(self.model.sidebar_open, |d| {
                d.child(render_sidebar(&self.model, &p, emit_factory))
            })
            .child(content);

        // Keep `titlebar` outside `track_focus` so GPUI does not mark titlebar clicks handled.
        let mut workspace = div()
            .id("workspace-area")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .w_full()
            .relative()
            .flex()
            .child(body);

        if self.model.more_menu_open {
            let e_bg = emit_factory();
            workspace = workspace.child(
                div()
                    .id("more-scrim")
                    .absolute()
                    .inset_0()
                    .on_click(move |_, w, cx| e_bg(UiAction::CloseMoreMenu, w, cx))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .justify_end()
                            .pr(px(116.0))
                            .pt(px(6.0))
                            .child(render_more_menu(&self.model, &p, emit_factory)),
                    ),
            );
        }

        if let Some(sheet) = modal_node {
            let e_scrim = emit_factory();
            workspace = workspace.child(
                div()
                    .id("modal-scrim")
                    .absolute()
                    .inset_0()
                    .bg(p.modal_scrim)
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_click(move |_, w, cx| e_scrim(UiAction::CloseModal, w, cx))
                    .child(sheet),
            );
        }

        if let Some(toast) = &self.model.toast {
            let e_toast = emit_factory();
            workspace = workspace.child(
                div()
                    .id("toast-banner")
                    .absolute()
                    .bottom(px(18.0))
                    .right(px(18.0))
                    .max_w(px(420.0))
                    .rounded(px(10.0))
                    .bg(if toast.is_error { p.red_bg } else { p.surface0 })
                    .border_1()
                    .border_color(if toast.is_error { p.red } else { p.border_strong })
                    .px(px(14.0))
                    .py(px(10.0))
                    .text_size(px(12.5))
                    .text_color(p.text)
                    .on_click(move |_, w, cx| e_toast(UiAction::DismissToast, w, cx))
                    .child(toast.message.clone()),
            );
        }

        div()
            .size_full()
            .flex()
            .flex_col()
            .text_color(p.text)
            .child(titlebar)
            .child(workspace)
    }
}

fn read_field_from_model(model: &AppModel, field: TextFieldId) -> String {
    match field {
        TextFieldId::PaletteSearch => model.palette.query.clone(),
        TextFieldId::NewMachineName => model.new_machine.name.clone(),
        TextFieldId::NewMachineInstaller => model.new_machine.installer_path.clone(),
        TextFieldId::NewMachineUser => model.new_machine.user.clone(),
        TextFieldId::NewMachineLocation => model.new_machine.location.clone(),
        TextFieldId::NewMachineShareFolder => model.new_machine.share_folder.clone(),
        TextFieldId::ReportNote => model.report.note.clone(),
        TextFieldId::ReportContact => model.report.contact.clone(),
        TextFieldId::CustomBgColor => model.custom_theme.bg.clone(),
        TextFieldId::CustomSurfaceColor => model.custom_theme.surface.clone(),
        TextFieldId::CustomTextColor => model.custom_theme.text.clone(),
        TextFieldId::CustomAccentColor => model.custom_theme.accent.clone(),
        TextFieldId::SnapshotName => model
            .current_machine()
            .map(|m| m.storage.snapshot_name_input.clone())
            .unwrap_or_default(),
        TextFieldId::PortForwardHost => model
            .current_machine()
            .map(|m| m.network.new_host_port.clone())
            .unwrap_or_default(),
        TextFieldId::PortForwardGuest => model
            .current_machine()
            .map(|m| m.network.new_guest_port.clone())
            .unwrap_or_default(),
    }
}

fn write_field_in_model(model: &mut AppModel, field: TextFieldId, value: String) {
    match field {
        TextFieldId::PaletteSearch => model.palette.query = value,
        TextFieldId::NewMachineName => model.new_machine.name = value,
        TextFieldId::NewMachineInstaller => model.new_machine.installer_path = value,
        TextFieldId::NewMachineUser => model.new_machine.user = value,
        TextFieldId::NewMachineLocation => model.new_machine.location = value,
        TextFieldId::NewMachineShareFolder => model.new_machine.share_folder = value,
        TextFieldId::ReportNote => model.report.note = value,
        TextFieldId::ReportContact => model.report.contact = value,
        TextFieldId::CustomBgColor => model.custom_theme.bg = value,
        TextFieldId::CustomSurfaceColor => model.custom_theme.surface = value,
        TextFieldId::CustomTextColor => model.custom_theme.text = value,
        TextFieldId::CustomAccentColor => model.custom_theme.accent = value,
        TextFieldId::SnapshotName => {
            if let Some(m) = selected_machine_mut(model) {
                m.storage.snapshot_name_input = value;
            }
        }
        TextFieldId::PortForwardHost => {
            if let Some(m) = selected_machine_mut(model) {
                m.network.new_host_port = value;
            }
        }
        TextFieldId::PortForwardGuest => {
            if let Some(m) = selected_machine_mut(model) {
                m.network.new_guest_port = value;
            }
        }
    }
}

fn selected_machine_mut(model: &mut AppModel) -> Option<&mut crate::model::MachineVm> {
    if let Some(name) = model.selected_machine.clone()
        && let Some(idx) = model.machines.iter().position(|m| m.name == name)
    {
        return model.machines.get_mut(idx);
    }
    model.machines.first_mut()
}
