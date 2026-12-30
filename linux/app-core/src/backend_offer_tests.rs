//! What is offered beside the switch, on real disks, and that a switch then does what was offered.

use super::*;
use crate::actions::{Task, virtio_disk_state_files};
use crate::backend_switch::{FORGET_TASK, PUT_BACK_TASK, SWITCH_TASK, forget_old, put_back, switch};
use crate::disk_image::qemu_img;
use crate::library::make_disk;
use crate::machine::load;
use crate::testing::{Scratch, scratch_context, with_native_backend};
use crate::vm_host::stand_in::RecordingHost;

fn made(scratch: &Scratch, context: &Context, kind: Kind) -> Machine {
    let folder = context.paths.machines.join("vm");
    std::fs::create_dir_all(&folder).unwrap();
    let vars = scratch.write("vm.fd", "firmware").display().to_string();
    let disk = folder.join("disk.qcow2").display().to_string();
    let machine = Machine { kind, nvme: true, virtio_net: true, ..Machine::new("vm", "VM", &disk, &vars) };
    machine.save(context).unwrap();
    make_disk(context, &machine, 1).unwrap();
    machine
}

fn refusal(context: &Context, machine: &Machine) -> String {
    match offer(context, machine).unwrap().standing {
        Standing::Refused(why) => why,
        other => panic!("{other:?}"),
    }
}

#[test]
fn it_is_offered_only_where_the_machine_has_another_backend() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = made(&scratch, &context, Kind::Plain);
    assert_eq!(offer(&context, &machine), None, "this build has no guesthouse-vmm");
    // One that is on it all the same can go back.
    let native = Machine { vmm_backend: VmmBackend::Native, ..machine.clone() };
    assert!(offer(&context, &native).is_some());
    with_native_backend(&scratch, &context);
    assert_eq!(offer(&context, &machine), Some(Offer { standing: Standing::Ready, kept: None }));
    let mac = Machine { opencore: "/m/opencore.qcow2".into(), ..machine.clone() };
    assert_eq!(offer(&context, &mac), None);
}

#[test]
fn guided_ubuntu_stays_on_the_backend_whose_firmware_it_installed_for() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    with_native_backend(&scratch, &context);
    let machine = made(&scratch, &context, Kind::Linux);
    let host = RecordingHost::default();
    use crate::native_limits::UBUNTU_FIRMWARE;
    for (from, to) in [(VmmBackend::Qemu, VmmBackend::Native), (VmmBackend::Native, VmmBackend::Qemu)] {
        let ubuntu = Machine { vmm_backend: from, ..machine.clone() };
        ubuntu.save(&context).unwrap();
        assert_eq!(refusal(&context, &ubuntu), UBUNTU_FIRMWARE);
        let mut task = Task::new(&context, &host, SWITCH_TASK, ubuntu);
        assert_eq!(switch(&mut task, to).unwrap_err().0, UBUNTU_FIRMWARE);
        assert_eq!(load(&context, &machine.id).unwrap().vmm_backend, from);
    }
}

#[test]
fn what_is_in_the_way_is_said_before_the_switch_is_asked_for() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    with_native_backend(&scratch, &context);
    let machine = made(&scratch, &context, Kind::Windows);
    assert_eq!(offer(&context, &machine).unwrap().standing, Standing::Ready);
    assert!(refusal(&context, &Machine { installing: true, ..machine.clone() }).contains("not finished"));
    let no_card = Machine { virtio_net: false, ..machine.clone() };
    assert!(refusal(&context, &no_card).contains("no driver for a network card"));
    qemu_img(&["snapshot", "-c", "mine"], &[machine.disk.as_ref()]).unwrap();
    let why = refusal(&context, &machine);
    assert!(why.contains("1 internal qcow2 snapshot (1 not listed by Guesthouse)"), "{why}");
    assert!(why.contains("qemu-img snapshot -d") && !why.contains("Delete"), "{why}");
    assert_eq!(plan(&context, &machine, true).unwrap_err().0, why);
}

#[test]
fn a_windows_on_a_virtio_disk_leaves_it_first() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    with_native_backend(&scratch, &context);
    let machine = Machine { virtio_disk: true, ..made(&scratch, &context, Kind::Windows) };
    machine.save_whole(&context).unwrap();
    assert_eq!(offer(&context, &machine).unwrap().standing, Standing::OnVirtio);
    let throwaway = Machine { throwaway: true, ..machine.clone() };
    assert_eq!(refusal(&context, &throwaway), THROWAWAY_ON_VIRTIO);
    assert_eq!(leave_virtio_disk(&context, &throwaway).unwrap_err().0, THROWAWAY_ON_VIRTIO);
    leave_virtio_disk(&context, &machine).unwrap();
    assert_eq!(offer(&context, &machine).unwrap().standing, Standing::LeavingVirtio);
    // The start that moved it, which has not been seen to work yet.
    let moved = Machine { virtio_disk: false, ..machine };
    let [trial, _] = virtio_disk_state_files(&context, &moved);
    std::fs::write(&trial, "").unwrap();
    assert_eq!(refusal(&context, &moved), FIRST_START_DUE);
    std::fs::remove_file(trial).unwrap();
    assert_eq!(offer(&context, &moved).unwrap().standing, Standing::Ready);
}

#[test]
fn what_is_kept_after_a_switch_can_be_gone_back_to_or_forgotten() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    with_native_backend(&scratch, &context);
    let machine = made(&scratch, &context, Kind::Windows);
    let words = plan(&context, &machine, true).unwrap();
    assert!(words.starts_with("Its disk is written again") && words.contains("new network card"), "{words}");
    assert!(!words.contains("BitLocker"), "without a TPM nothing asks: {words}");
    let with_tpm = Machine { tpm: true, ..machine.clone() };
    with_tpm.save_whole(&context).unwrap();
    let words = plan(&context, &with_tpm, true).unwrap();
    assert!(words.contains(BITLOCKER), "{words}");
    machine.save_whole(&context).unwrap();
    let host = RecordingHost::default();
    let task = |action: &str| Task::new(&context, &host, action, load(&context, "vm").unwrap());
    crate::backend_switch::switch_keeping(&mut task(SWITCH_TASK), other(&machine)).unwrap();
    let native = load(&context, "vm").unwrap();
    assert_eq!((native.vmm_backend, other(&native)), (VmmBackend::Native, VmmBackend::Qemu));

    let kept = offer(&context, &native).unwrap().kept.unwrap();
    assert_eq!((kept.backend, kept.disk.as_str()), (VmmBackend::Qemu, machine.disk.as_str()));
    assert_eq!(kept.files.iter().map(|(file, _)| file.as_str()).collect::<Vec<_>>(), [machine.disk.as_str()]);
    put_back(&mut task(PUT_BACK_TASK), &kept.disk).unwrap();
    let back = load(&context, "vm").unwrap();
    assert_eq!((back.vmm_backend, back.disk.as_str()), (VmmBackend::Qemu, machine.disk.as_str()));

    let kept = offer(&context, &back).unwrap().kept.unwrap();
    assert_eq!((kept.backend, kept.disk.as_str()), (VmmBackend::Native, native.disk.as_str()));
    forget_old(&mut task(FORGET_TASK), &kept.asked).unwrap();
    assert_eq!(offer(&context, &back).unwrap().kept, None);
    assert!(std::path::Path::new(&native.disk).exists(), "nothing is deleted");
}

/// Going back can be the only way to a machine that starts, so the environment never stands in its way.
#[test]
fn a_switch_and_the_way_back_go_through_whatever_the_environment_says() {
    crate::testing::whatever_the_backend_override(|forced| {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        with_native_backend(&scratch, &context);
        let machine = made(&scratch, &context, Kind::Windows);
        let host = RecordingHost::default();
        let task = |action: &str| Task::new(&context, &host, action, load(&context, "vm").unwrap());
        let warned = |words: &str| words.contains("Unset it first");
        let words = plan(&context, &machine, true).unwrap();
        assert_eq!(warned(&words), forced.is_some_and(|forced| forced != VmmBackend::Native), "{words}");
        crate::backend_switch::switch_keeping(&mut task(SWITCH_TASK), VmmBackend::Native).unwrap();
        assert_eq!(load(&context, "vm").unwrap().vmm_backend, VmmBackend::Native);
        put_back(&mut task(PUT_BACK_TASK), &machine.disk).unwrap();
        assert_eq!(load(&context, "vm").unwrap().vmm_backend, VmmBackend::Qemu);
    });
}
