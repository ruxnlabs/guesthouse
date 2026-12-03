//! Guesthouse's own viewer: opened only for a running machine, and for a Linux guest even before
//! its screen is up (its presenter starts late in its boot), where a Windows guest's display driver
//! that doesn't answer leaves the app to show it in remoteman's viewer.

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
    assert_eq!(ask(service, Request::View { name: "win".into() }), [Answer::Ok]);
    assert_eq!(*service.work.viewers.lock().unwrap(), [("guesthouse-win".to_owned(), false)]);
    ask(service, Request::Stop { name: "win".into() });
    wait_for(service, "win", State::Off);
}

#[test]
fn a_linux_guests_viewer_waits_for_its_screen() {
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
