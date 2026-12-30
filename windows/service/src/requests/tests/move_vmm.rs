//! Moving a Hyper-V machine to Guesthouse's own VMM, reverting back, and removing rollback files.

use super::snapshots::wait_idle;
use super::*;
use guesthouse_host_windows::firmware_state::of_hyper_v;
use guesthouse_host_windows::moving_over::{self, New};

fn hyper_v_machine(test: &str, name: &str) -> Setup {
    let work = Pretend {
        native_vmm: platform_stands(HyperV::On).into(),
        moves: Some(Box::new(move |settings, ready, now| {
            let new = New {
                variables: b"empty-vars".to_vec(),
                make_tpm: &|path| fs::write(path, b"new-tpm").map_err(|e| e.to_string()),
                prepare_disk: None,
            };
            moving_over::move_over(&settings.disk, false, ready, new, now, &FileDisks::default())
        })),
        ..Pretend::default()
    };
    let setup = setup(test, work);
    let machine = NewMachine { name: name.into(), card: Some(Card::None), ..new_machine(&setup, name) };
    let made = ask(&setup.service, Request::Create { machine });
    assert_eq!(made.last(), Some(&Answer::Done { reason: None }));
    let disk = setup.service.machines().store.disk(name);
    fs::write(of_hyper_v(&disk), b"hyper-v-state").unwrap();
    let record = Record::load(&disk).unwrap();
    Record { installed: true, ..record }.save(&disk).unwrap();
    setup
}

fn status_of(service: &Arc<Service<Pretend>>, name: &str) -> Machine {
    status(service).into_iter().find(|m| m.name == name).unwrap()
}

#[test]
fn move_to_native_back_to_hyper_v_and_keep_update_backend_and_flags() {
    let setup = hyper_v_machine("move-vmm-cycle", "win");
    let service = &setup.service;
    let before = status_of(service, "win");
    assert!(before.can_move_to_native);
    assert!(!before.can_move_back_to_hyper_v);
    assert_eq!(before.vmm_backend, VmmBackend::HyperV);

    assert_eq!(ask(service, Request::MoveToNative { name: "win".into(), ready: true }), [Answer::Ok]);
    wait_idle(service, "win");
    let moved = status_of(service, "win");
    assert_eq!(moved.vmm_backend, VmmBackend::Native);
    assert!(!moved.can_move_to_native);
    assert!(moved.can_move_back_to_hyper_v);

    assert_eq!(ask(service, Request::MoveBackToHyperV { name: "win".into() }), [Answer::Ok]);
    wait_idle(service, "win");
    let back = status_of(service, "win");
    assert_eq!(back.vmm_backend, VmmBackend::HyperV);
    assert!(back.can_move_to_native);
    assert!(!back.can_move_back_to_hyper_v);

    // Move again and confirm KeepOnNative drops rollback state permanently.
    assert_eq!(ask(service, Request::MoveToNative { name: "win".into(), ready: true }), [Answer::Ok]);
    wait_idle(service, "win");
    assert_eq!(ask(service, Request::KeepOnNative { name: "win".into() }), [Answer::Ok]);
    wait_idle(service, "win");
    let kept = status_of(service, "win");
    assert_eq!(kept.vmm_backend, VmmBackend::Native);
    assert!(!kept.can_move_to_native);
    assert!(!kept.can_move_back_to_hyper_v);
}

#[test]
fn move_to_native_refuses_when_running_or_unavailable() {
    let setup = hyper_v_machine("move-vmm-refuse", "win");
    let service = &setup.service;
    service.machines().lock().get_mut("win").unwrap().state = State::Running;
    assert!(matches!(
        &ask(service, Request::MoveToNative { name: "win".into(), ready: true })[..],
        [Answer::Refused { .. }]
    ));
    service.machines().lock().get_mut("win").unwrap().state = State::Off;
    *service.work.native_vmm.lock().unwrap() = NativeVmm::default();
    assert!(matches!(
        &ask(service, Request::MoveToNative { name: "win".into(), ready: true })[..],
        [Answer::Refused { .. }]
    ));
}
