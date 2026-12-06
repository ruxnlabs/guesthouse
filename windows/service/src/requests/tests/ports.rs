//! Each Linux guest's SSH port on this PC's loopback: its own, kept between starts, and chosen again
//! when it's found busy.

use super::*;

/// A setup whose machines are all Ubuntu guests, with ports in `busy` taken by other programs.
pub(super) fn linux_setup(test: &str, busy: &[u16]) -> Setup {
    let root = std::env::temp_dir().join(format!("gh-requests-{test}-{}", std::process::id()));
    let pretend = Pretend {
        linux_installer: Some(root.join("ubuntu.iso")),
        busy_ports: Mutex::new(busy.to_vec()),
        ..Pretend::default()
    };
    let setup = setup(test, pretend);
    fs::write(root.join("ubuntu.iso"), b"ubuntu").unwrap();
    setup
}

fn ports(service: &Arc<Service<Pretend>>) -> Vec<(String, Option<u16>)> {
    status(service).into_iter().map(|machine| (machine.name, machine.ssh_port)).collect()
}

#[test]
fn each_ubuntu_guest_gets_a_port_of_its_own_from_2201_and_a_windows_guest_none() {
    let linux = linux_setup("ports", &[]);
    let service = &linux.service;
    ask(service, Request::Create { machine: new_machine(&linux, "one") });
    ask(service, Request::Create { machine: new_machine(&linux, "two") });
    assert_eq!(ports(service), [("one".to_owned(), Some(2201)), ("two".to_owned(), Some(2202))]);
    let kept = service.machines().store.load();
    assert_eq!(
        kept.iter().map(|(_, settings)| settings.ssh_port).collect::<Vec<_>>(),
        [Some(2201), Some(2202)]
    );

    let other = setup("ports-windows", Pretend::default());
    ask(&other.service, Request::Create { machine: new_machine(&other, "win") });
    assert_eq!(ports(&other.service), [("win".to_owned(), None)]);
}

#[test]
fn a_port_is_kept_between_starts_and_booted_with() {
    let linux = linux_setup("ports-boot", &[]);
    let service = &linux.service;
    ask(service, Request::Create { machine: new_machine(&linux, "one") });
    for _ in 0..2 {
        assert_eq!(ask(service, Request::Start { name: "one".into() }), [Answer::Ok]);
        wait_for(service, "one", State::Running);
        ask(service, Request::Stop { name: "one".into() });
        wait_for(service, "one", State::Off);
    }
    let booted = service.work.booted.lock().unwrap();
    assert_eq!(booted.iter().map(|boot| boot.ssh_port).collect::<Vec<_>>(), [Some(2201), Some(2201)]);
}

#[test]
fn a_port_found_busy_at_a_start_is_chosen_again_and_said() {
    let linux = linux_setup("ports-busy", &[]);
    let service = &linux.service;
    ask(service, Request::Create { machine: new_machine(&linux, "one") });
    ask(service, Request::Create { machine: new_machine(&linux, "two") });
    // Another program takes the first machine's port, and the next one is the second machine's.
    service.work.busy_ports.lock().unwrap().push(2201);
    let (_, events) = service.machines().watch("one").unwrap();
    assert_eq!(ask(service, Request::Start { name: "one".into() }), [Answer::Ok]);
    wait_for(service, "one", State::Running);
    assert_eq!(service.work.booted.lock().unwrap()[0].ssh_port, Some(2203));
    assert_eq!(ports(service), [("one".to_owned(), Some(2203)), ("two".to_owned(), Some(2202))]);
    let said: Vec<Event> = events
        .try_iter()
        .filter(|event| matches!(event, Event::Note(text) if text.contains("2201")))
        .collect();
    assert_eq!(said.len(), 1, "{said:?}");
    ask(service, Request::Stop { name: "one".into() });
    wait_for(service, "one", State::Off);
    // Read once it's off: as it starts running, the guest's address is written to the same file, and
    // a file read half written is no machine to `load` (seen: the second machine's 2202 read here).
    assert_eq!(service.machines().store.load()[0].1.ssh_port, Some(2203), "kept");
}

#[test]
fn a_free_port_is_never_taken_from_another_machine() {
    let linux = linux_setup("ports-shared", &[2201]);
    let service = &linux.service;
    ask(service, Request::Create { machine: new_machine(&linux, "one") });
    ask(service, Request::Create { machine: new_machine(&linux, "two") });
    assert_eq!(ports(service), [("one".to_owned(), Some(2202)), ("two".to_owned(), Some(2203))]);
    // With 2201 free again, "two" still has its own, and a machine made now gets the lowest free.
    service.work.busy_ports.lock().unwrap().clear();
    ask(service, Request::Create { machine: new_machine(&linux, "three") });
    assert_eq!(
        ports(service),
        [("one".to_owned(), Some(2202)), ("three".to_owned(), Some(2201)), ("two".to_owned(), Some(2203))]
    );
}

#[test]
fn an_ubuntu_guest_from_before_the_port_is_given_one_when_the_service_starts() {
    let linux = linux_setup("ports-old", &[]);
    ask(&linux.service, Request::Create { machine: new_machine(&linux, "old") });
    let store = linux.service.machines().store.clone();
    let mut settings = store.load().remove(0).1;
    settings.ssh_port = None;
    store.save("old", &settings).unwrap();
    let again = Service::new(store, Pretend::default());
    assert_eq!(ports(&again), [("old".to_owned(), Some(2201))]);
}
