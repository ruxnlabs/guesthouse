use super::{NATIVE_SOUND_NOTE, SOUND_NOTE, sound, usb_stream_refusal, vcache_said};
use crate::actions::devices::usb::Member;
use guesthouse_app_core::machine::{Kind, Machine};
use guesthouse_app_core::process_stat::Seen;
use guesthouse_app_core::tasks::{State, Status};
use guesthouse_app_core::usb::models::{Capabilities, Gamepad};
use guesthouse_app_core::usb::{UsbDevice, UsbFunction};
use guesthouse_app_core::vmm_backend::VmmBackend;
use guesthouse_ui::areas::devices::{DevicesRow, DevicesSwitch};

#[test]
fn the_pinning_row_says_why_there_is_nowhere_to_pin() {
    assert_eq!(
        vcache_said("On the performance cores, CPUs 0-15", None),
        "On the performance cores, CPUs 0-15"
    );
    assert_eq!(vcache_said("", Some(96)), "Every core has the same 96 MiB of L3: nothing to pin to");
    assert_eq!(
        vcache_said("", Some(32)),
        "This CPU has too few cores to keep some for this PC: nothing to pin to"
    );
    assert_eq!(
        vcache_said("", None),
        "This CPU has too few cores to keep some for this PC: nothing to pin to"
    );
}

#[test]
fn sound_card_is_shown_for_native_plain_and_own_linux_without_microphone() {
    let off = Status { state: State::Off, ..Default::default() };

    for linux_gpu in [false, true] {
        let mut native_plain = Machine::new("p", "Plain", "/d/p.raw", "/d/v.fd");
        native_plain.kind = Kind::Plain;
        native_plain.vmm_backend = VmmBackend::Native;
        native_plain.linux_gpu = linux_gpu;
        let card = sound(&native_plain, &off).expect("native plain/OwnLinux shows Sound card");
        assert_eq!(card.rows.len(), 1, "no microphone row for plain/OwnLinux");
        let DevicesRow::Switch(sw) = &card.rows[0] else { panic!("expected switch") };
        assert_eq!(sw.key, DevicesSwitch::Sound);
        assert!(sw.on && sw.can_edit);
        assert_eq!(sw.info, NATIVE_SOUND_NOTE);
        assert!(!sw.info.contains("QEMU"));
    }

    let mut qemu_plain = Machine::new("qp", "QEMU Plain", "/d/qp.qcow2", "/d/v.fd");
    qemu_plain.kind = Kind::Plain;
    assert!(sound(&qemu_plain, &off).is_none());

    let mut native_win = Machine::new("w", "Win", "/d/w.raw", "/d/v.fd");
    native_win.kind = Kind::Windows;
    native_win.vmm_backend = VmmBackend::Native;
    let card = sound(&native_win, &off).expect("native Windows shows Sound card");
    assert_eq!(card.rows.len(), 2);
    let DevicesRow::Switch(sw) = &card.rows[0] else { panic!("expected switch") };
    assert_eq!(sw.info, NATIVE_SOUND_NOTE);

    let qemu_win = Machine::new("qw", "QEMU Win", "/d/qw.qcow2", "/d/v.fd");
    let card = sound(&qemu_win, &off).expect("QEMU Windows shows Sound card");
    let DevicesRow::Switch(sw) = &card.rows[0] else { panic!("expected switch") };
    assert_eq!(sw.info, SOUND_NOTE);
}

fn dummy_member(name: &str, function: UsbFunction) -> Member {
    Member {
        device: UsbDevice {
            bus: 1,
            address: 2,
            vendor: "abcd".into(),
            product: "0001".into(),
            name: name.into(),
            roles: Vec::new(),
            functions: vec![function],
            interface_classes: Vec::new(),
            instance: Some(1),
        },
        function: Some(function),
    }
}

#[test]
fn usb_stream_refusal_names_missing_inputs_and_working_ways_out() {
    let caps = Capabilities {
        process: Seen { pid: 10, started: 1 },
        attach: true,
        camera: false,
        microphone: false,
        gamepad: None,
    };
    let mut native_win = Machine::new("w", "Win", "/d/w.raw", "/d/v.fd");
    native_win.kind = Kind::Windows;
    native_win.vmm_backend = VmmBackend::Native;

    let group = [
        dummy_member("Cam", UsbFunction::Camera),
        dummy_member("Mic", UsbFunction::Microphone),
        dummy_member("Pad", UsbFunction::Gamepad),
    ];
    let text = usb_stream_refusal(&native_win, caps, &group);
    assert!(
        text.contains("The native backend can't stream camera, microphone, and gamepad")
            && text.contains("a normal release has no USB streaming.")
            && text.contains("Microphone under Sound")
            && text.contains("Your selection stays local.")
            && !text.contains("QEMU")
            && !text.contains("Attach"),
        "{text}"
    );

    let mut native_plain = Machine::new("p", "Plain", "/d/p.raw", "/d/v.fd");
    native_plain.kind = Kind::Plain;
    native_plain.vmm_backend = VmmBackend::Native;
    let plain_text = usb_stream_refusal(&native_plain, caps, &[dummy_member("Mic", UsbFunction::Microphone)]);
    assert!(
        plain_text.contains("The native backend can't stream microphone")
            && plain_text.contains("a normal release has no USB streaming.")
            && !plain_text.contains("QEMU")
            && !plain_text.contains("Microphone under Sound"),
        "{plain_text}"
    );

    let qemu_win = Machine::new("qw", "QEMU Win", "/d/qw.qcow2", "/d/v.fd");
    let release_qemu_text = usb_stream_refusal(&qemu_win, caps, &group);
    assert!(
        release_qemu_text.contains("This QEMU build can't stream camera, microphone, and gamepad")
            && release_qemu_text.contains("a normal release has no USB streaming.")
            && release_qemu_text.contains("Microphone under Sound")
            && !release_qemu_text.contains("Use Guesthouse's QEMU build")
            && release_qemu_text.contains("Your selection stays local."),
        "{release_qemu_text}"
    );

    let partial = Capabilities { camera: true, microphone: true, gamepad: None, ..caps };
    let qemu_text = usb_stream_refusal(&qemu_win, partial, &group);
    assert!(
        qemu_text.contains("This QEMU build doesn't include a USB stream model for gamepad.")
            && !qemu_text.contains("camera")
            && !qemu_text.contains("Use Guesthouse's QEMU build")
            && !qemu_text.contains("Microphone under Sound")
            && qemu_text.contains("Your selection stays local."),
        "{qemu_text}"
    );

    let full = Capabilities { camera: true, microphone: true, gamepad: Some(Gamepad::Xusb), ..caps };
    let busy_text = usb_stream_refusal(&qemu_win, full, &group);
    assert!(
        busy_text.contains("right now") && busy_text.contains("Your selection stays local."),
        "{busy_text}"
    );
}
