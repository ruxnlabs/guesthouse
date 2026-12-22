//! What Overview's cards beside the screen say a machine is made of, and what they leave out.

use super::{app_with, machines};
use crate::actions::storage::Read;
use crate::app::App;
use guesthouse_app_core::machine_use::Use;
use guesthouse_app_core::network::Mode;
use guesthouse_app_core::tasks::State;
use guesthouse_app_core::testing::Scratch;
use guesthouse_ui::MachineVm;
use guesthouse_ui::model::SpecsVm;

fn windows(app: &App) -> MachineVm {
    crate::view_model::build(app).machines[0].clone()
}

#[test]
fn the_specs_are_the_machine_s_settings_in_short() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let machine = &mut app.entry_mut("w11").unwrap().machine;
    (machine.cores, machine.ram_gib, machine.automatic_ram) = (8, 16, false);
    let said = SpecsVm {
        graphics: "GPU-PV".into(),
        processor: "8 cores".into(),
        memory: "16 GB".into(),
        // Not read yet: left out, and never guessed.
        disk: String::new(),
        network: "Shared".into(),
    };
    assert_eq!(windows(&app).specs, said);

    let machine = &mut app.entry_mut("w11").unwrap().machine;
    (machine.cores, machine.automatic_ram, machine.network_mode) = (1, true, Mode::None);
    let specs = windows(&app).specs;
    assert_eq!((specs.processor.as_str(), specs.memory.as_str()), ("1 core", "Automatic"));
    assert_eq!(specs.network, "Off");
    // It follows this PC, so the count saved is not what it has.
    app.entry_mut("w11").unwrap().machine.cpu_placement.entire_cpu = true;
    assert_eq!(windows(&app).specs.processor, "Entire CPU");
}

#[test]
fn the_disk_s_size_is_said_once_it_is_read() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let read = |disk| Read { disk, ..Read::default() };
    app.areas.storage.reads.insert("w11".into(), read(Some(Ok(64.0))));
    let model = crate::view_model::build(&app);
    assert_eq!(model.machines[0].specs.disk, "64 GB");
    assert_eq!(model.machines[1].specs.disk, "", "the other machine's isn't");
    // Storage says what is wrong with a disk that can't be read; here there is only no size.
    app.areas.storage.reads.insert("w11".into(), read(Some(Err("Could not read the disk".into()))));
    assert_eq!(windows(&app).specs.disk, "");
}

/// The memory card weighs a machine against the rest of this PC, and the app reads only what each
/// machine holds: with no figure for the rest there is no card, running or off.
#[test]
fn the_memory_card_is_left_out() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    assert_eq!(windows(&app).memory, None);
    let entry = app.entry_mut("w11").unwrap();
    entry.status.state = State::Running;
    entry.taking = Some(Use { memory_bytes: Some(6 << 30), ..Use::default() });
    let running = windows(&app);
    assert_eq!(running.memory, None);
    assert!(running.use_rows.iter().any(|row| row.label == "Memory"), "what it holds is said there");
}
