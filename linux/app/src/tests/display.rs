//! The Display area: the Screen Size row, from the machine's file to the file again.

use super::{act, app_with, machines, run_jobs};
use guesthouse_app_core::machine::load;
use guesthouse_app_core::testing::Scratch;
use guesthouse_ui::UiAction;
use guesthouse_ui::areas::display::DisplayAction;

#[test]
fn a_windows_machine_has_the_screen_size_row_with_its_size() {
    let scratch = Scratch::new();
    let app = app_with(&scratch, machines(&scratch));
    let model = crate::view_model::build(&app);
    let screen = model.machines[0].areas.display.screen.clone().expect("the row");
    assert_eq!(screen.sizes, ["1920x1080", "2560x1440", "3840x2160"]);
    assert_eq!(screen.sizes[screen.chosen], app.entry("w11").unwrap().machine.screen);
    assert!(screen.can_edit);
    // The GTK app has the row for Windows machines only.
    assert_eq!(model.machines[1].areas.display.screen, None);
}

#[test]
fn choosing_a_size_saves_it_to_the_machine_s_file() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::Display(DisplayAction::ChooseScreenSize(2)));
    assert_eq!(app.jobs.whats(), ["screen size w11"]);
    run_jobs(&mut app);
    assert_eq!(load(&app.context, "w11").unwrap().screen, "3840x2160");
    let model = crate::view_model::build(&app);
    assert_eq!(model.machines[0].areas.display.screen.as_ref().unwrap().chosen, 2);
}

#[test]
fn the_size_cannot_change_while_a_task_runs() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    app.entry_mut("w11").unwrap().status.busy = true;
    let model = crate::view_model::build(&app);
    assert!(!model.machines[0].areas.display.screen.as_ref().unwrap().can_edit);
}
