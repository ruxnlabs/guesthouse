//! The start over after a lost GPU, as the new process has it: the machine shown before, and the GTK
//! app's words for what happened.

use super::machines;
use crate::app::{App, Jobs, Message, Start};
use guesthouse_app_core::testing::{Scratch, scratch_context};
use std::sync::Arc;

#[test]
fn a_start_over_shows_the_machine_it_showed_and_says_the_card_was_reset() {
    let scratch = Scratch::new();
    let mut app = App::new(Start {
        context: Arc::new(scratch_context(&scratch)),
        jobs: Jobs::held(),
        at_login: false,
        look_only: false,
        machine: Some("ubuntu".to_owned()),
        started_over: true,
        main: None,
        shown: Arc::default(),
    });
    app.update(Message::Loaded(machines(&scratch), Vec::new()));
    let model = crate::view_model::build(&app);
    assert_eq!(model.selected_machine.as_deref(), Some("ubuntu"));
    let toast = model.toast.expect("a toast");
    assert_eq!(toast.message, "The graphics card was reset, so Guesthouse started over");
    assert!(!toast.is_error);
}
