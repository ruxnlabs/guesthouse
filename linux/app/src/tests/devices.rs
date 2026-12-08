//! The Devices area's model tests: feed its `UiAction`s to `super::app_with`, look at
//! `view_model::build`. `display.rs` is the pattern.

use super::{act, app_with, machines, run_jobs};
use crate::actions::devices::facts::{DevicesFacts, RecipeFacts};
use crate::app::{App, Message};
use guesthouse_app_core::machine::load;
use guesthouse_app_core::tasks::State;
use guesthouse_app_core::testing::Scratch;
use guesthouse_ui::areas::devices::{
    CardVm, DevicesAction, DevicesArea, DevicesRow, DevicesStepper, DevicesSwitch, NoteVm, StepperVm,
};
use guesthouse_ui::{TabId, UiAction};

fn area(app: &App, n: usize) -> DevicesArea {
    crate::view_model::build(app).machines[n].areas.devices.clone()
}

fn devices(action: DevicesAction) -> UiAction {
    UiAction::Devices(action)
}

fn stepper(card: &CardVm<DevicesRow>, key: DevicesStepper) -> StepperVm {
    card.rows
        .iter()
        .find_map(|row| match row {
            DevicesRow::Stepper(vm) if vm.key == key => Some(vm.clone()),
            _ => None,
        })
        .expect("the stepper")
}

fn switch(card: &CardVm<DevicesRow>, key: DevicesSwitch) -> Option<(bool, bool)> {
    card.rows.iter().find_map(|row| match row {
        DevicesRow::Switch(vm) if vm.key == key => Some((vm.on, vm.can_edit)),
        _ => None,
    })
}

fn note(card: &CardVm<DevicesRow>, id: &str) -> Option<NoteVm<DevicesAction>> {
    card.rows.iter().find_map(|row| match row {
        DevicesRow::Note(vm) if vm.id == id => Some(vm.clone()),
        _ => None,
    })
}

#[test]
fn cores_and_ram_wait_for_what_this_pc_allows_then_step_within_it() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let figures = area(&app, 0).figures.unwrap();
    assert_eq!(figures.title, "Windows 11");
    let cores = stepper(&figures, DevicesStepper::Cores);
    assert!(!cores.can_less && !cores.can_more, "nothing to step within until the facts are read");
    let cores_now = app.entry("w11").unwrap().machine.cores;
    let mut facts = DevicesFacts::unknown("w11");
    facts.most_cores = cores_now + 1;
    app.areas.devices.facts = Some(facts);
    let cores = stepper(&area(&app, 0).figures.unwrap(), DevicesStepper::Cores);
    assert!(cores.can_less && cores.can_more);
    assert_eq!(cores.subtitle, "This PC has 16");
    act(&mut app, devices(DevicesAction::Step(DevicesStepper::Cores, 1)));
    run_jobs(&mut app);
    assert_eq!(load(&app.context, "w11").unwrap().cores, cores_now + 1);
    // At the top, a step more does nothing.
    act(&mut app, devices(DevicesAction::Step(DevicesStepper::Cores, 1)));
    assert!(app.jobs.whats().is_empty());
    act(&mut app, devices(DevicesAction::Step(DevicesStepper::Ram, -1)));
    run_jobs(&mut app);
    assert_eq!(load(&app.context, "w11").unwrap().ram_gib, machines(&scratch)[0].ram_gib - 1);
}

#[test]
fn a_running_machine_s_figures_cannot_change_and_say_so() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    app.areas.devices.facts = Some(DevicesFacts::unknown("w11"));
    app.entry_mut("w11").unwrap().status.state = State::Running;
    let figures = area(&app, 0).figures.unwrap();
    assert_eq!(figures.note, "The VM must be off to change these.");
    let ram = stepper(&figures, DevicesStepper::Ram);
    assert!(!ram.can_less && !ram.can_more);
    assert_eq!(switch(&figures, DevicesSwitch::Sound).map(|(_, edit)| edit), Some(false));
    act(&mut app, devices(DevicesAction::Step(DevicesStepper::Ram, -1)));
    act(&mut app, devices(DevicesAction::Toggle(DevicesSwitch::Sound)));
    assert!(app.jobs.whats().is_empty(), "nothing is saved while it runs");
    // Starting with the PC can change whenever.
    assert_eq!(switch(&figures, DevicesSwitch::StartWithPc).map(|(_, edit)| edit), Some(true));
}

#[test]
fn the_switches_save_and_only_a_gpu_machine_has_sound() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    assert!(switch(&area(&app, 1).figures.unwrap(), DevicesSwitch::Sound).is_none(), "Ubuntu has none");
    act(&mut app, devices(DevicesAction::Toggle(DevicesSwitch::StartWithPc)));
    act(&mut app, devices(DevicesAction::Toggle(DevicesSwitch::NoJail)));
    run_jobs(&mut app);
    let machine = load(&app.context, "w11").unwrap();
    assert!(machine.start_with_pc);
    assert!(machine.start_without_jail);
    let processor = area(&app, 0).processor.unwrap();
    assert!(!switch(&processor, DevicesSwitch::VcachePin).unwrap().1, "no V-Cache cores were found");
    assert_eq!(stepper(&processor, DevicesStepper::Vram).subtitle, "In GiB, 0 for none");
}

#[test]
fn the_account_row_names_the_password_file_and_copies_its_path() {
    let scratch = Scratch::new();
    let app = app_with(&scratch, machines(&scratch));
    let account = note(&area(&app, 0).guest.unwrap(), "account").unwrap();
    let file = app.entry("w11").unwrap().machine.password_file(&app.context);
    assert!(account.subtitle.ends_with(&format!("with its password in {}", file.display())));
    assert_eq!(account.buttons[0].action, DevicesAction::Copy(file.display().to_string()));
}

#[test]
fn run_again_needs_a_machine_that_runs() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let mut facts = DevicesFacts::unknown("w11");
    facts.recipe =
        Some(RecipeFacts { name: "Steam".into(), said: "From the shelf".into(), runs: "steam".into() });
    app.areas.devices.facts = Some(facts);
    let guest = area(&app, 0).guest.unwrap();
    assert!(!note(&guest, "recipe").unwrap().buttons[1].enabled);
    assert_eq!(guest.note, "The machine has to be running for these: they run in the guest.");
    act(&mut app, devices(DevicesAction::RunRecipeAgain));
    assert!(app.jobs.whats().is_empty());
    app.entry_mut("w11").unwrap().status.state = State::Running;
    act(&mut app, devices(DevicesAction::RunRecipeAgain));
    assert_eq!(app.jobs.whats(), ["recipe w11", "look"]);
}

#[test]
fn remove_asks_in_its_card_and_then_the_machine_leaves_the_library() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::SelectTab(TabId::Overview));
    app.update(Message::Tick);
    assert!(app.jobs.whats().contains(&"devices facts w11".to_owned()), "{:?}", app.jobs.whats());
    run_jobs(&mut app);
    let card = area(&app, 0).machine.expect("the Machine card once the facts are read");
    // The test's disks are outside the machines' folders: only the entry can go.
    assert_eq!(note(&card, "remove").unwrap().title, "Remove From Library");
    act(&mut app, devices(DevicesAction::Remove));
    let card = area(&app, 0).machine.unwrap();
    assert!(card.rows.iter().any(|row| matches!(row, DevicesRow::Question(_))));
    act(&mut app, devices(DevicesAction::Answer(false)));
    assert!(area(&app, 0).machine.unwrap().rows.len() == 1);
    act(&mut app, devices(DevicesAction::Remove));
    act(&mut app, devices(DevicesAction::Answer(true)));
    assert_eq!(app.jobs.whats(), ["remove w11"]);
    run_jobs(&mut app);
    assert!(app.entry("w11").is_none());
    assert!(load(&app.context, "w11").is_err());
}
