use super::*;
use crate::disk_image::format::DiskFormat;
use crate::machine::load;
use crate::vmm_backend::VmmBackend;

fn refused(context: &Context, words: &str) -> String {
    match said(context, words).1 {
        Err(Problem::Failed(failure)) => failure.0,
        other => panic!("{words:?} gave {other:?}"),
    }
}

#[test]
fn native_plain_virtio_net_explains_the_actual_native_card() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut machine = make(&context, "work", "Office PC", Kind::Plain);
    machine.vmm_backend = VmmBackend::Native;
    machine.save(&context).unwrap();

    // Without a native binary dir, native defaults to virtio when bus-helper runs.
    let shown = said(&context, "show work").0;
    assert!(shown.contains("virtio-net off (QEMU setting; native uses virtio)\n"), "{shown}");
    let (out, res) = said(&context, "set work virtio-net off");
    assert_eq!(res, Ok(()));
    assert!(
        out.contains("virtio-net is now off.")
            && out.contains("only selects the network card on QEMU")
            && out.contains("native backend a plain machine uses virtio")
            && out.contains("no Intel e1000e")
            && out.contains("switch to QEMU"),
        "{out}"
    );

    // When guesthouse-vmm exists without guesthouse-bus-helper, show reflects the Guesthouse-Net fallback.
    crate::testing::with_native_backend(&scratch, &context);
    let no_helper = said(&context, "show work").0;
    assert!(
        no_helper.contains("virtio-net off (QEMU setting; native uses Guesthouse-Net (no bus helper))\n"),
        "{no_helper}"
    );
}

#[test]
fn backing_files_refusal_on_raw_disk_names_raw_disks_not_native_backend() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let raw = scratch.write("work/disk.raw", vec![0; 4096]).display().to_string();
    let mut machine = make(&context, "work", "Work", Kind::Plain);
    machine.vmm_backend = VmmBackend::Qemu;
    machine.disk = raw;
    machine.disk_format = Some(DiskFormat::Raw);
    machine.save(&context).unwrap();

    let why = refused(&context, "set work backing-files none");
    assert!(why.contains("raw disks") && !why.contains("native backend"), "{why}");
}

#[test]
fn native_plain_and_own_linux_can_view_and_toggle_sound_without_microphone() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);

    for (id, linux_gpu) in [("plain", false), ("own", true)] {
        let mut machine = make(&context, id, "Native Linux", Kind::Plain);
        machine.vmm_backend = VmmBackend::Native;
        machine.linux_gpu = linux_gpu;
        machine.save(&context).unwrap();

        let shown = said(&context, &format!("show {id}")).0;
        assert!(shown.contains("sound     on\n"), "{id}: {shown}");
        assert!(!shown.contains("microphone"), "{id}: {shown}");

        assert_eq!(
            said(&context, &format!("set {id} sound off")),
            ("sound is now off.\n".to_owned(), Ok(()))
        );
        assert!(!load(&context, id).unwrap().sound);
        assert!(said(&context, &format!("show {id}")).0.contains("sound     off\n"));

        assert_eq!(said(&context, &format!("set {id} sound on")), ("sound is now on.\n".to_owned(), Ok(())));
        assert!(load(&context, id).unwrap().sound);

        assert!(refused(&context, &format!("set {id} microphone on")).contains("only for a Windows machine"));
    }

    // QEMU Plain and Ubuntu still refuse sound with an accurate list of supported kinds.
    make(&context, "qplain", "QEMU Plain", Kind::Plain);
    let qplain_why = refused(&context, "set qplain sound off");
    assert!(
        qplain_why.contains("Windows, macOS, Android, or plain machines on the native backend"),
        "{qplain_why}"
    );
    assert!(!said(&context, "show qplain").0.contains("\nsound "));
    make(&context, "ubu", "Ubuntu", Kind::Linux);
    assert!(
        refused(&context, "set ubu sound off")
            .contains("Windows, macOS, Android, or plain machines on the native backend")
    );
    assert!(!said(&context, "show ubu").0.contains("\nsound "));
}

#[test]
fn macos_and_android_can_view_and_toggle_sound_in_cli_like_the_app() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);

    let mut mac = make(&context, "mac", "Mac", Kind::Plain);
    mac.opencore = "/d/opencore.qcow2".into();
    mac.save(&context).unwrap();

    let mut droid = make(&context, "droid", "Droid", Kind::Plain);
    droid.android_data = "/d/data.qcow2".into();
    droid.save(&context).unwrap();

    for id in ["mac", "droid"] {
        let shown = said(&context, &format!("show {id}")).0;
        assert!(shown.contains("sound     on\n"), "{id}: {shown}");
        assert!(!shown.contains("microphone"), "{id}: {shown}");

        assert_eq!(
            said(&context, &format!("set {id} sound off")),
            ("sound is now off.\n".to_owned(), Ok(()))
        );
        assert!(!load(&context, id).unwrap().sound);
        assert!(said(&context, &format!("show {id}")).0.contains("sound     off\n"));

        assert_eq!(said(&context, &format!("set {id} sound on")), ("sound is now on.\n".to_owned(), Ok(())));
        assert!(load(&context, id).unwrap().sound);

        assert!(refused(&context, &format!("set {id} microphone on")).contains("only for a Windows machine"));
    }
}

#[test]
fn native_passt_on_is_refused_without_blaming_missing_passt_while_off_stays_allowed() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut machine = make(&context, "nat", "Native", Kind::Plain);
    machine.vmm_backend = VmmBackend::Native;
    machine.passt = true;
    machine.save(&context).unwrap();

    let shown = said(&context, "show nat").0;
    assert!(shown.contains("passt     on (QEMU setting; native uses its network helper)\n"), "{shown}");

    let why = refused(&context, "set nat passt on");
    assert!(
        why.contains("own network helper")
            && why.contains("Switch to QEMU")
            && !why.contains("not installed"),
        "{why}"
    );
    assert!(load(&context, "nat").unwrap().passt, "refusal must not change saved setting");

    assert_eq!(said(&context, "set nat passt off"), ("passt is now off.\n".to_owned(), Ok(())));
    assert!(!load(&context, "nat").unwrap().passt);
}

#[test]
fn native_ram_cap_is_enforced_in_cli_even_for_existing_machines_above_255_gib() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.ram_limit = None;
    context.meminfo =
        scratch.write("meminfo-512g", "MemTotal:       536870912 kB\nMemAvailable:   500000000 kB\n");

    let mut machine = make(&context, "big", "Big", Kind::Plain);
    machine.vmm_backend = VmmBackend::Native;
    machine.ram_gib = 300;
    machine.save(&context).unwrap();

    // Setting above 255 GiB is rejected with the native limit explanation even when saved > 255 GiB.
    let over = refused(&context, "set big ram 280");
    assert!(over.contains("at most 255 GiB") && over.contains("QEMU"), "{over}");
    assert_eq!(load(&context, "big").unwrap().ram_gib, 300, "saved value stays untouched on refusal");

    // Lowering to 255 GiB succeeds.
    assert_eq!(said(&context, "set big ram 255").1, Ok(()));
    assert_eq!(load(&context, "big").unwrap().ram_gib, 255);

    // Raising back to 256 GiB is refused.
    let above = refused(&context, "set big ram 256");
    assert!(above.contains("at most 255 GiB") && above.contains("QEMU"), "{above}");

    // On a smaller PC (< 255 GiB host limit), the PC's own range is reported truthfully.
    context.meminfo =
        scratch.write("meminfo-16g", "MemTotal:       16777216 kB\nMemAvailable:   12000000 kB\n");
    let small_host = refused(&context, "set big ram 300");
    assert!(small_host.contains("on this PC"), "{small_host}");
}
