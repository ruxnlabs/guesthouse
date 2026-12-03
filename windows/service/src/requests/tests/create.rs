//! Making a machine: what's made, what's left when it fails, and what the service refuses of what
//! the app asks for.

use super::*;

#[test]
fn a_new_machine_is_made_with_its_events_then_done() {
    let setup = setup("create", Pretend::default());
    let answers = ask(&setup.service, Request::Create { machine: new_machine(&setup, "win") });
    assert_eq!(answers.first(), Some(&Answer::Event { event: Event::State(State::Installing) }));
    assert!(answers.contains(&Answer::Event { event: Event::Note("making the disk".into()) }));
    assert_eq!(answers.last(), Some(&Answer::Done { reason: None }));
    let machines = status(&setup.service);
    assert_eq!(machines.len(), 1);
    assert_eq!(
        (machines[0].state, machines[0].card.as_deref()),
        (State::Off, Some("NVIDIA GeForce RTX 5090"))
    );
    assert_eq!(setup.service.machines().store.load().len(), 1, "its settings are kept");
}

#[test]
fn a_machine_that_couldnt_be_made_is_gone_and_its_name_free() {
    let setup = setup("failed", Pretend { fail_prepare: true, ..Pretend::default() });
    let answers = ask(&setup.service, Request::Create { machine: new_machine(&setup, "win") });
    assert_eq!(answers.last(), Some(&Answer::Done { reason: Some("the image is broken".into()) }));
    assert!(status(&setup.service).is_empty());
    assert!(!setup.service.machines().store.folder("win").exists());
}

#[test]
fn what_the_app_asks_for_is_kept_to_the_services_rules() {
    let setup = setup("rules", Pretend::default());
    let refused = |machine: NewMachine| {
        matches!(ask(&setup.service, Request::Create { machine }).as_slice(), [Answer::Refused { .. }])
    };
    assert!(refused(NewMachine { name: "con".into(), ..new_machine(&setup, "x") }));
    assert!(refused(NewMachine { memory_mb: 1, ..new_machine(&setup, "x") }));
    assert!(refused(NewMachine {
        desktop: Some(guesthouse_control::Desktop::Gnome),
        network: false,
        ..new_machine(&setup, "x")
    }));
    assert!(refused(NewMachine { memory_mb: u64::MAX, ..new_machine(&setup, "x") }));
    assert!(refused(NewMachine { processors: 0, ..new_machine(&setup, "x") }));
    assert!(refused(NewMachine { size_gb: u64::MAX, ..new_machine(&setup, "x") }));
    assert!(refused(NewMachine { image: PathBuf::from("relative.iso"), ..new_machine(&setup, "x") }));
    assert!(refused(NewMachine {
        image: PathBuf::from(r"\\server\share\x.iso"),
        ..new_machine(&setup, "x")
    }));
    assert!(refused(NewMachine { image: setup.root.join("missing.iso"), ..new_machine(&setup, "x") }));
    assert!(status(&setup.service).is_empty());

    ask(&setup.service, Request::Create { machine: new_machine(&setup, "win") });
    assert!(refused(new_machine(&setup, "WIN")), "names are the same whatever their case");
}
