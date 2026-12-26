// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Display tab layout, per-VM HDR override, VSync sync, and separated Input card tests.

use std::sync::Arc;

use guesthouse_ui::UiAction;
use guesthouse_ui::areas::display::{DisplayAction, DisplayChoice, DisplayRow, DisplaySwitch};

use super::{App, AppMsg, MockShell, make_test_app, write_test_machine};

#[test]
fn display_hdr_vsync_and_input_card_behave_as_expected() {
    let tmp = tempfile::tempdir().unwrap();
    write_test_machine(tmp.path(), "win11", "Windows 11", "windows");
    let shell = Arc::new(MockShell::new());
    let mut app = make_test_app(tmp.path(), shell.clone());

    let hdr_sub = |app: &App| -> (usize, String) {
        let model = app.build_model();
        let area = &model.machines[0].areas.display;
        area.display_rows
            .iter()
            .find_map(|r| match r {
                DisplayRow::Choice(c) if c.key == DisplayChoice::HdrMode => {
                    Some((c.chosen, c.subtitle.clone()))
                }
                _ => None,
            })
            .expect("HDR choice row")
    };

    assert_eq!(hdr_sub(&app), (0, "Following Mac display (SDR)".into()));
    *shell.hdr_supported.lock().unwrap() = true;
    assert_eq!(hdr_sub(&app), (0, "Following Mac display (HDR active)".into()));

    app.handle_message(AppMsg::Ui(UiAction::Display(DisplayAction::Choose(DisplayChoice::HdrMode, 1))));
    assert_eq!(app.current().unwrap().machine.hdr, Some(true));
    assert_eq!(hdr_sub(&app).0, 1);

    app.handle_message(AppMsg::Ui(UiAction::Display(DisplayAction::Choose(DisplayChoice::HdrMode, 2))));
    assert_eq!(app.current().unwrap().machine.hdr, Some(false));
    assert_eq!(hdr_sub(&app).0, 2);

    app.handle_message(AppMsg::Ui(UiAction::Display(DisplayAction::Choose(DisplayChoice::HdrMode, 0))));
    assert_eq!(app.current().unwrap().machine.hdr, None);

    app.handle_message(AppMsg::Ui(UiAction::Display(DisplayAction::Toggle(DisplaySwitch::Vsync))));
    assert!(app.prefs.viewer_vsync);
    assert!(*shell.defaults_bool.lock().unwrap().get("viewerVsync").unwrap());

    let disp = &app.build_model().machines[0].areas.display;
    let input_card = disp.input.as_ref().expect("Input card separated from Viewer");
    assert_eq!(input_card.title, "Input");
    assert_eq!(input_card.rows.len(), 5);
    assert_eq!(disp.viewer.as_ref().unwrap().rows.len(), 6);
}
