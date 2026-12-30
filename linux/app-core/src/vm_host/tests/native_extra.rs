// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;

#[test]
fn native_smm_is_on_for_linux_without_a_gpu_and_windows_with_a_tpm() {
    use crate::vm_args::UbuntuBoot;
    use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let (daemon_pid, _) = pretend_programs(&scratch, &mut context);
    context.paths.firmware.code_secure = scratch.write("firmware/OVMF_CODE.secboot.fd", vec![0u8; 64]);
    context.agent = Arc::new(ScriptedAgent::answering(&["up"]));

    // 1. Linux `UbuntuBoot::NoGpu` gets `--smm on`.
    let linux_vmm_args = scratch.path("linux-nogpu-vmm-args");
    let linux_vmm_script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\necho 'simulated stop' >&2\nexit 1\n",
        linux_vmm_args.display()
    );
    let linux_vmm_bin = scratch.program("bin/linux-nogpu-vmm", &linux_vmm_script);
    let linux_machine = Machine {
        kind: Kind::Linux,
        vmm_backend: VmmBackend::Native,
        sound: false,
        network_mode: crate::network::Mode::None,
        ..Machine::new("ubuntu-nogpu", "Ubuntu NoGPU", "/vm/ubuntu.raw", "/vm/vars.fd")
    };
    let linux_plan = VmPlan::new(
        &context,
        &linux_machine,
        Boot::Ubuntu(UbuntuBoot::NoGpu { reason_file: PathBuf::from("/r/reason") }),
        slots::first(),
        0,
    );
    let bus_helper = Some(pretend_net_helper(&scratch, &scratch.path("linux-nogpu-helper-pid")));
    let linux_bins =
        NativeVmmBinaries { vmm: linux_vmm_bin, bus_helper, nvfwd_worker: None, virgl_worker: None };
    let err = LocalHost::new(&context)
        .start_with_resolution(&linux_plan, &linux_machine, None, Some(linux_bins))
        .unwrap_err();
    assert!(err.0.contains("simulated stop"), "{err}");
    let recorded_linux_args = fs::read_to_string(&linux_vmm_args).unwrap();
    assert!(recorded_linux_args.contains("--smm\non\n"), "{recorded_linux_args}");

    // 2. Windows + TPM + GPU-PV stays strictly `--smm on`.
    let win_vmm_pid = scratch.path("win-tpm-vmm-pid");
    let win_vmm_args = scratch.path("win-tpm-vmm-args");
    let helper_pids = scratch.path("win-tpm-helper-pids");
    let helper_script = format!(
        "#!/bin/sh\necho $$ >> {}\nsock=''\nprev=''\nfor arg in \"$@\"; do\n  if [ \"$prev\" = '--socket' ] || [ \"$prev\" = '--sock' ]; then sock=\"$arg\"; fi\n  prev=\"$arg\"\ndone\n[ -n \"$sock\" ] && touch \"$sock\"\necho >&0\nexec sleep {PRETEND_LIFE_SECONDS}\n",
        helper_pids.display()
    );
    let helper_bin = scratch.program("bin/guesthouse-bus-helper", &helper_script);
    let win_vmm_script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\necho $$ > {}\nexec sleep {PRETEND_LIFE_SECONDS}\n",
        win_vmm_args.display(),
        win_vmm_pid.display()
    );
    let win_vmm_bin = scratch.program("bin/guesthouse-vmm", &win_vmm_script);
    let win_machine = Machine {
        kind: Kind::Windows,
        vmm_backend: VmmBackend::Native,
        start_without_jail: false,
        tpm: true,
        sound: false,
        ..Machine::new("win-tpm", "Win TPM", "/vm/win.raw", "/vm/vars.fd")
    };
    win_machine.save(&context).unwrap();
    make_token(&context, &win_machine).unwrap();
    let win_plan = VmPlan::new(&context, &win_machine, Boot::Gpu, slots::first(), 0);
    let win_bins = NativeVmmBinaries {
        vmm: win_vmm_bin,
        bus_helper: Some(helper_bin),
        nvfwd_worker: None,
        virgl_worker: None,
    };
    let started =
        LocalHost::new(&context).start_with_resolution(&win_plan, &win_machine, None, Some(win_bins));
    left_running(&win_vmm_pid);
    end_pretend_program(&win_vmm_pid);
    end_pretend_program(&daemon_pid);
    if let Ok(pids) = fs::read_to_string(&helper_pids) {
        for pid in pids.lines().filter_map(|line| line.trim().parse::<u32>().ok()) {
            let _ = Command::new("kill").args(["-KILL", &pid.to_string()]).status();
        }
    }
    assert_eq!(started, Ok(()));
    let recorded_win_args = fs::read_to_string(&win_vmm_args).unwrap();
    let expected_tpm_sock =
        win_plan.run_folder.join(crate::native_vmm::TPM_SUBDIR).join(crate::native_vmm::TPM_SOCKET);
    assert!(recorded_win_args.contains("--smm\non\n"), "{recorded_win_args}");
    assert!(recorded_win_args.contains("--hyperv\non\n"), "{recorded_win_args}");
    assert!(
        recorded_win_args.contains(&format!("--tpm-socket\n{}\n", expected_tpm_sock.display())),
        "{recorded_win_args}"
    );
}

#[test]
fn a_native_start_without_namespaces_notes_that_on_its_row() {
    use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.clock = Arc::new(QuickClock::default());
    context.make_run_folder(None).unwrap();

    let helper_pid = scratch.path("ns-net-helper-pid");
    let vmm_bin = scratch.program("bin/guesthouse-vmm", "#!/bin/sh\necho 'stopped' >&2\nexit 1\n");
    let bins = NativeVmmBinaries {
        vmm: vmm_bin,
        bus_helper: Some(pretend_net_helper(&scratch, &helper_pid)),
        nvfwd_worker: None,
        virgl_worker: None,
    };

    let machine = Machine {
        kind: Kind::Plain,
        vmm_backend: VmmBackend::Native,
        sound: false,
        start_without_jail: false,
        ..Machine::new("plain-ns", "Plain NS", "/vm/plain.raw", "/vm/vars.fd")
    };
    let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
    // `scratch_context` offers no namespaces, matching a host where bubblewrap cannot make them.
    let _ = LocalHost::new(&context).start_with_resolution(&plan, &machine, None, Some(bins));
    end_pretend_program(&helper_pid);

    let note = crate::jailing::read_note(&plan.run_folder);
    assert_eq!(note.as_deref(), Some("Jailed, without namespaces: bubblewrap can't make them on this PC."));
}

#[test]
fn start_without_a_jail_keeps_helpers_jailed_when_kernel_supports_it() {
    use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};

    let support = guesthouse_jail::Support::probe();
    if support.landlock_abi < 4 || !support.seccomp {
        return;
    }

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.clock = Arc::new(QuickClock::default());
    context.make_run_folder(None).unwrap();

    let helper_pid = scratch.path("jail-keep-helper-pid");
    let helper_env = scratch.path("jail-keep-helper-env");
    let helper_script = format!(
        "#!/bin/sh\necho \"JAIL=${{GUESTHOUSE_JAIL:-}}\" >> {env}\nprintf '%s ' \"$@\" >> {env}\necho >> {env}\necho $$ >> {pid}\nsock=''\nprev=''\nfor arg in \"$@\"; do\n  if [ \"$prev\" = '--socket' ] || [ \"$prev\" = '--sock' ]; then sock=\"$arg\"; fi\n  prev=\"$arg\"\ndone\n[ -n \"$sock\" ] && touch \"$sock\"\necho >&0\nexec sleep {PRETEND_LIFE_SECONDS}\n",
        env = helper_env.display(),
        pid = helper_pid.display(),
    );
    let helper_bin = scratch.program("bin/guesthouse-bus-helper", &helper_script);
    let vmm_bin = scratch.program("bin/guesthouse-vmm", "#!/bin/sh\necho 'stopped' >&2\nexit 1\n");
    let bins = NativeVmmBinaries {
        vmm: vmm_bin,
        bus_helper: Some(helper_bin),
        nvfwd_worker: None,
        virgl_worker: None,
    };

    let machine = Machine {
        kind: Kind::Plain,
        vmm_backend: VmmBackend::Native,
        sound: true,
        start_without_jail: true,
        ..Machine::new("plain-swj", "Plain SWJ", "/vm/plain.raw", "/vm/vars.fd")
    };
    let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
    let _ = LocalHost::new(&context).start_with_resolution(&plan, &machine, None, Some(bins));
    if let Ok(pids) = fs::read_to_string(&helper_pid) {
        for pid in pids.lines().filter_map(|line| line.trim().parse::<u32>().ok()) {
            let _ = Command::new("kill").args(["-KILL", &pid.to_string()]).status();
        }
    }

    let recorded = fs::read_to_string(&helper_env).unwrap();
    assert!(recorded.contains("net-helper"), "{recorded}");
    assert!(recorded.contains("sound-helper"), "{recorded}");
    assert!(!recorded.contains("JAIL=off"), "helpers must stay jailed on ABI >= 4 + seccomp: {recorded}");
    assert!(recorded.contains("--require-sandbox 0"), "{recorded}");
}

#[cfg(feature = "live-ram-preview")]
#[test]
fn native_start_never_reserves_a_live_ram_ceiling_memfd() {
    use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};
    use std::sync::atomic::{AtomicU64, Ordering};

    static RESERVED_BYTES: AtomicU64 = AtomicU64::new(0);
    fn record_reserve(
        _: &Context,
        _: guesthouse_daemon::slot::Slot,
        bytes: u64,
    ) -> crate::Result<crate::guest_memory::GuestMemory> {
        RESERVED_BYTES.store(bytes, Ordering::SeqCst);
        Err(crate::Failure::new("stop after reserve check"))
    }

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.reserve_memory = record_reserve;
    let machine = Machine { vmm_backend: VmmBackend::Native, ram_gib: 8, ..gpu_machine() };
    let mut plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
    plan.live_ram = crate::live_ram::Layout::new(8, 24);
    assert!(plan.live_ram.is_some());
    let bins = NativeVmmBinaries {
        vmm: scratch.program("bin/guesthouse-vmm", "#!/bin/sh\nexit 0\n"),
        bus_helper: Some(scratch.program("bin/guesthouse-bus-helper", "#!/bin/sh\nexit 0\n")),
        nvfwd_worker: None,
        virgl_worker: None,
    };
    let err = LocalHost::new(&context).start_with_resolution(&plan, &machine, None, Some(bins)).unwrap_err();
    assert_eq!(err.0, "stop after reserve check");
    assert_eq!(RESERVED_BYTES.load(Ordering::SeqCst), 8 * crate::host::GIB);
}

#[test]
fn raw_code_made_for_a_start_is_there_for_the_vm_and_gone_after() {
    use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    pretend_programs(&scratch, &mut context);
    let (as_raw, code) = (scratch.write("as-raw", vec![5; 1 << 20]), scratch.path("firmware/CODE_4M.qcow2"));
    let mut convert = std::process::Command::new("qemu-img");
    convert.args(["convert", "-f", "raw", "-O", "qcow2"]).args([&as_raw, &code]);
    assert!(convert.status().unwrap().success());
    context.paths.firmware.code = code;
    let copy = scratch.path("copy");
    let vmm = format!(
        "#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = --code ] && cp \"$2\" {}; shift; done\n\
         echo 'simulated stop' >&2\nexit 1\n",
        copy.display()
    );
    let bins = NativeVmmBinaries {
        vmm: scratch.program("bin/guesthouse-vmm", &vmm),
        bus_helper: Some(pretend_net_helper(&scratch, &scratch.path("helper-pid"))),
        nvfwd_worker: None,
        virgl_worker: None,
    };
    let machine = Machine {
        kind: Kind::Plain,
        vmm_backend: VmmBackend::Native,
        sound: false,
        network_mode: crate::network::Mode::None,
        ..Machine::new("plain", "Plain", "/vm/plain.raw", "/vm/vars.fd")
    };
    let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
    let left = || {
        let notes = fs::read_dir(context.notes_folder(None)).into_iter().flatten().flatten();
        let names = notes.map(|entry| entry.file_name().to_string_lossy().into_owned());
        names.filter(|name| name.contains("uefi-code")).collect::<Vec<_>>()
    };
    // The helper is only missed after the firmware was looked at.
    let without_helper = NativeVmmBinaries { bus_helper: None, ..bins.clone() };
    LocalHost::new(&context).start_with_resolution(&plan, &machine, None, Some(without_helper)).unwrap_err();
    assert_eq!(left(), [""; 0]);
    let start = LocalHost::new(&context).start_with_resolution(&plan, &machine, None, Some(bins));
    assert!(start.unwrap_err().0.contains("simulated stop"));
    assert_eq!(fs::read(copy).unwrap(), fs::read(as_raw).unwrap());
    assert_eq!(left(), [""; 0]);
}
