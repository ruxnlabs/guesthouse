//! Guesthouse's own viewer: opened only for a running machine, which the service says is a Linux
//! guest or not (only a Windows guest has a session helper to wait for).

use super::*;

#[test]
fn a_machines_own_viewer_opens_only_while_it_runs() {
    let setup = setup("view", Pretend::default());
    let service = &setup.service;
    ask(service, Request::Create { machine: new_machine(&setup, "win") });
    assert!(matches!(
        ask(service, Request::View { name: "win".into() }).as_slice(),
        [Answer::Refused { .. }]
    ));
    assert!(service.work.viewers.lock().unwrap().is_empty());
    ask(service, Request::Start { name: "win".into() });
    wait_for(service, "win", State::Running);
    // Its first boot sets it up with no card, so there is nothing to show yet.
    let refused = ask(service, Request::View { name: "win".into() });
    assert!(
        matches!(refused.as_slice(), [Answer::Refused { reason }] if reason.contains("setting Windows up")),
        "{refused:?}"
    );
    assert!(service.work.viewers.lock().unwrap().is_empty());
    let disk = service.machines().store.disk("win");
    Record { installed: true, ..Record::load(&disk).unwrap() }.save(&disk).unwrap();
    assert_eq!(ask(service, Request::View { name: "win".into() }), [Answer::Ok]);
    assert_eq!(*service.work.viewers.lock().unwrap(), [("guesthouse-win".to_owned(), false)]);
    ask(service, Request::Stop { name: "win".into() });
    wait_for(service, "win", State::Off);
}

#[test]
fn a_linux_guests_viewer_is_told_it_is_one() {
    let setup = linux_setup("view-linux", &[]);
    let service = &setup.service;
    ask(service, Request::Create { machine: new_machine(&setup, "ubuntu") });
    ask(service, Request::Start { name: "ubuntu".into() });
    wait_for(service, "ubuntu", State::Running);
    assert_eq!(ask(service, Request::View { name: "ubuntu".into() }), [Answer::Ok]);
    assert_eq!(*service.work.viewers.lock().unwrap(), [("guesthouse-ubuntu".to_owned(), true)]);
    ask(service, Request::Stop { name: "ubuntu".into() });
    wait_for(service, "ubuntu", State::Off);
}
