//! Updates against a stand-in `install.sh` in the scratch program folder, as an install.sh install
//! has it: it answers the check and the update, and nothing is fetched.

use super::{act, app_with, machines, run_jobs};
use crate::app::updates::offer;
use guesthouse_app_core::testing::Scratch;
use guesthouse_app_core::updates::VERSION;
use guesthouse_ui::UiAction;

/// A release feed that says 9.9 is out, and an update that stops with a reason.
const STAND_IN: &str = "case \"$1\" in\n--check-update) echo update-available 0.16.2 9.9; exit 10;;\n\
    --update) echo 'install.sh: the stand-in stops here.' >&2; exit 1;;\nesac\nexit 2\n";

#[test]
fn a_newer_release_shows_a_banner_with_update_which_says_so_while_it_runs() {
    let scratch = Scratch::new();
    scratch.write("program/install.sh", STAND_IN);
    let mut app = app_with(&scratch, Vec::new());
    app.check_for_updates(false);
    run_jobs(&mut app);
    let model = crate::view_model::build(&app);
    assert_eq!(model.news.as_deref(), Some(format!("Guesthouse 9.9 is out. You have {VERSION}.").as_str()));
    assert_eq!(model.news_button.as_deref(), Some("Update"));
    assert!(!model.news_busy);
    // The banner's button asks first, in the GTK app's words.
    let asked = act(&mut app, UiAction::ApplyUpdate).dialog.expect("the question");
    assert_eq!((asked.title.as_str(), asked.confirm_label.as_str()), ("Update to 9.9?", "Update"));
    let model = act(&mut app, UiAction::ConfirmDialog);
    assert!(model.news.as_deref().is_some_and(|news| news.starts_with("Updating to 9.9")));
    assert!(model.news_busy && model.news_button.is_none(), "it can't be dismissed while it runs");
    run_jobs(&mut app);
    let model = crate::view_model::build(&app);
    assert_eq!(model.news, Some(offer("9.9")), "back to the offer once it stopped");
    assert_eq!(
        model.toast.map(|toast| toast.message).as_deref(),
        Some("The update stopped: the stand-in stops here.")
    );
}

#[test]
fn the_update_waits_for_every_machine_to_be_off() {
    let scratch = Scratch::new();
    scratch.write("program/install.sh", STAND_IN);
    let mut app = app_with(&scratch, machines(&scratch));
    app.check_for_updates(false);
    run_jobs(&mut app);
    app.machines[0].status.state = guesthouse_app_core::tasks::State::Running;
    let model = act(&mut app, UiAction::ApplyUpdate);
    assert!(model.toast.is_some_and(|toast| toast.message.starts_with("Shut your VMs down first")));
    assert_eq!(model.news, Some(offer("9.9")));
}
