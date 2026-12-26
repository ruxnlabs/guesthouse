//! Starting a plain machine that holds a Linux the user installed, with the forwarded GPU turned on in
//! its settings. The host's side is the Ubuntu route's: the same checks, image and jail, and anything
//! in doubt only costs the GPU. Inside, setup-own.sh from the image does the rest.

use super::ubuntu::{gpu_boot, jailed};
use super::{Task, plan_for, start_plan};
use crate::failure::{Failure, Result};
use crate::start_checks::start_problems;
use crate::vm_args::Boot;

pub fn start(task: &mut Task) -> Result<()> {
    if let Some(problem) = start_problems(task.context, &task.machine)?.into_iter().next() {
        return Err(Failure(problem));
    }
    let gpu = gpu_boot(task)?;
    let boot = Boot::OwnLinux { iso: task.machine.iso.clone(), gpu };
    let plan = jailed(task, plan_for(task.context, &task.machine, boot))?;
    start_plan(task, &plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::{Kind, Machine};
    use crate::network::Mode;
    use crate::testing::{Scratch, scratch_context};
    use crate::vm_args::UbuntuBoot;
    use crate::vm_host::stand_in::RecordingHost;
    use std::fs;

    fn fedora(context: &crate::context::Context) -> Machine {
        let folder = context.paths.machines.join("fedora");
        fs::create_dir_all(&folder).unwrap();
        let (disk, vars) = (folder.join("disk.qcow2"), folder.join("vars.fd"));
        fs::write(&disk, "").unwrap();
        fs::write(&vars, "").unwrap();
        let machine = Machine {
            kind: Kind::Plain,
            linux_gpu: true,
            cores: 2,
            ram_gib: 2,
            ..Machine::new("fedora", "Fedora", &disk.to_string_lossy(), &vars.to_string_lossy())
        };
        machine.save(context).unwrap();
        machine
    }

    fn roomy(scratch: &Scratch) -> crate::context::Context {
        let mut context = scratch_context(scratch);
        context.cpus = crate::host::stand_in::fake_cpus(scratch, "cpus", &[32768; 8]);
        context.meminfo =
            scratch.write("meminfo", "MemTotal:       100000000 kB\nMemAvailable:   100000000 kB\n");
        context
    }

    #[test]
    fn it_starts_its_own_line_and_a_qemu_with_no_device_only_costs_the_gpu() {
        let scratch = Scratch::new();
        let context = roomy(&scratch);
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "start", fedora(&context));
        start(&mut task).unwrap();
        let plans = host.plans.lock().unwrap();
        let Boot::OwnLinux { gpu: UbuntuBoot::NoGpu { reason_file }, .. } = &plans[0].boot else {
            panic!("it should have started with no GPU: {:?}", plans[0].boot)
        };
        assert!(fs::read_to_string(reason_file).unwrap().contains("no nvfwd device"));
        assert!(task.error.starts_with("Starting without the GPU: "), "{}", task.error);
    }

    #[test]
    fn it_takes_the_snapshot_it_is_set_to_take_before_every_start() {
        let scratch = Scratch::new();
        let context = roomy(&scratch);
        let host = RecordingHost::default();
        let machine = Machine { start_snapshots: 1, ..fedora(&context) };
        let words = ["create", "-q", "-f", "qcow2", &machine.disk, "1G"];
        assert!(std::process::Command::new("qemu-img").args(words).status().unwrap().success());
        let mut task = Task::new(&context, &host, "start", machine.clone());
        start(&mut task).unwrap();
        assert_eq!(crate::snapshots::list_snapshots(&context, &machine).len(), 1);
        assert_eq!(host.said(), ["start plain"]);
        assert!(task.error.starts_with("Starting without the GPU: "), "{}", task.error);
    }

    fn a_kernel_with_landlock(_: &crate::vm_args::VmPlan) -> crate::jailing::Offer {
        crate::jailing::Offer {
            support: guesthouse_jail::Support { landlock_abi: 10, seccomp: true },
            ..crate::jailing::Offer::nothing()
        }
    }

    #[test]
    fn passt_a_bridge_and_a_shared_folder_keep_the_gpu_in_its_jail() {
        let scratch = Scratch::new();
        let mut context = roomy(&scratch);
        context.jail_offer = a_kernel_with_landlock;
        for change in [
            (|m: &mut Machine| m.network_mode = Mode::Bridged) as fn(&mut Machine),
            |m| m.passt = true,
            |m| m.share = "/srv/shared".into(),
        ] {
            let mut machine = fedora(&context);
            change(&mut machine);
            let host = RecordingHost::default();
            let mut task = Task::new(&context, &host, "start", machine);
            let gpu = UbuntuBoot::WithGpu {
                image: "/store/driver.iso".into(),
                allow_list: "/p/allow.txt".into(),
                sensor_daemon: "/p/nvfwd-sensord".into(),
                card: crate::linux::card::ForwardedCard {
                    pci: "0000:02:00.0".into(),
                    minor: 0,
                    render_node: None,
                    memory_mib: None,
                },
            };
            let boot = Boot::OwnLinux { iso: String::new(), gpu };
            let wanted = plan_for(&context, &task.machine, boot);
            let plan = jailed(&mut task, wanted).unwrap();
            assert!(plan.has_forwarded_gpu() && plan.jail.is_some(), "{:?}", task.machine);
            assert_eq!(task.error, "");
        }
    }

    #[test]
    fn native_own_linux_with_amd_gpu_skips_qemu_probes_and_uses_virgl_worker() {
        use crate::linux::amd::stand_in::fake_render_node;
        use crate::linux::layout::GUEST_SETUP;
        use crate::vmm_backend::{VIRGL_WORKER_BINARY, VmmBackend};

        fn native_jail_offer(plan: &crate::vm_args::VmPlan) -> crate::jailing::Offer {
            assert!(plan.qemu.as_os_str().is_empty(), "native jailed() must not probe QEMU");
            assert!(plan.sound.is_none());
            crate::jailing::Offer {
                support: guesthouse_jail::Support { landlock_abi: 10, seccomp: true },
                namespaces: true,
                ..crate::jailing::Offer::nothing()
            }
        }

        let scratch = Scratch::new();
        let mut context = roomy(&scratch);
        context.paths.qemu = scratch.path("no-qemu");
        context.drm_class = scratch.path("drm");
        context.jail_offer = native_jail_offer;
        fake_render_node(&scratch, 128, "0000:7c:00.0", "0x1002", 0x13c0);
        let setup_dir = context.paths.linux_sources().join(GUEST_SETUP);
        fs::create_dir_all(&setup_dir).unwrap();
        fs::write(setup_dir.join("setup-own.sh"), "echo ok\n").unwrap();

        crate::testing::with_native_backend(&scratch, &context);
        let virgl = context.paths.binaries.join(VIRGL_WORKER_BINARY);
        let fake_virgl = scratch.program("native/guesthouse-virgl-worker", "#!/bin/sh\nexit 0\n");
        fs::rename(fake_virgl, &virgl).unwrap();

        let folder = context.paths.machines.join("native-fedora");
        fs::create_dir_all(&folder).unwrap();
        let (disk, vars) = (folder.join("disk.raw"), folder.join("vars.fd"));
        fs::write(&disk, vec![0u8; 512]).unwrap();
        fs::write(&vars, vec![0u8; 64]).unwrap();
        let machine = Machine {
            kind: Kind::Plain,
            vmm_backend: VmmBackend::Native,
            linux_gpu: true,
            amd_gpu: "0000:7c:00.0".into(),
            cores: 2,
            ram_gib: 2,
            ..Machine::new("native-fedora", "Native Fedora", &disk.to_string_lossy(), &vars.to_string_lossy())
        };
        machine.save(&context).unwrap();

        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "start", machine.clone());
        start(&mut task).unwrap();
        let plans = host.plans.lock().unwrap();
        assert!(
            matches!(&plans[0].boot, Boot::OwnLinux { gpu: UbuntuBoot::Amd(_), .. }),
            "expected native AMD GPU boot without QEMU, got: {:?} (error: {})",
            plans[0].boot,
            task.error
        );
        assert!(plans[0].jail.as_ref().is_some_and(|j| j.namespaces));
        drop(plans);

        // Without virgl-worker, native OwnLinux degrades cleanly to NoGpu citing the worker, not QEMU.
        fs::remove_file(&virgl).unwrap();
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "start", machine);
        start(&mut task).unwrap();
        let plans = host.plans.lock().unwrap();
        assert!(matches!(&plans[0].boot, Boot::OwnLinux { gpu: UbuntuBoot::NoGpu { .. }, .. }));
        assert!(task.error.contains("guesthouse-virgl-worker"), "{}", task.error);
    }

    /// What is asked before a machine is made for the native backend or moves to it, against its start there.
    #[test]
    fn the_question_before_a_move_and_the_start_agree_on_the_gpu_and_its_firmware() {
        use crate::context::Context;
        use crate::linux::amd::stand_in::fake_render_node;
        use crate::linux::layout::GUEST_SETUP;
        use crate::linux::xe::stand_in::fake_driver;
        use crate::native_limits::check_native;
        use crate::native_vmm::validate_and_resolve_firmware;
        use crate::vmm_backend::{VIRGL_WORKER_BINARY, VmmBackend};

        const AMD: &str = "0000:7c:00.0";
        const XE: &str = "0000:03:00.0";
        const I915: &str = "0000:00:02.0";
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Move {
            Allowed,
            Refused(&'static str),
        }
        use Move::{Allowed, Refused};
        type Change = fn(&mut Context, &mut Machine);
        // What is different, whether the machine starts with its GPU, and whether it may move there.
        let cases: [(&str, Change, bool, Move); 14] = [
            ("an AMD card", |_, _| {}, true, Allowed),
            ("Intel's card on xe", |_, m| m.amd_gpu = XE.into(), true, Allowed),
            ("Intel's card on i915", |_, m| m.amd_gpu = I915.into(), false, Allowed),
            ("a card that has gone", |_, m| m.amd_gpu = "0000:09:00.0".into(), false, Allowed),
            ("no NVIDIA card", |_, m| m.amd_gpu.clear(), false, Allowed),
            ("the preview turned off", |_, m| m.gpu_preview = false, false, Allowed),
            ("the GPU turned off", |_, m| m.linux_gpu = false, false, Allowed),
            ("a TPM", |_, m| m.tpm = true, false, Refused("Secure Boot")),
            (
                "a TPM and a card that has gone",
                |_, m| (m.tpm, m.amd_gpu) = (true, "0000:09:00.0".into()),
                false,
                Allowed,
            ),
            (
                "one build only",
                |c, _| c.paths.firmware.code_without_smm = None,
                false,
                Refused("without SMM"),
            ),
            (
                "one build only and a card that has gone",
                |c, m| {
                    c.paths.firmware.code_without_smm = None;
                    m.amd_gpu = "0000:09:00.0".into();
                },
                false,
                Allowed,
            ),
            (
                "firmware for a GPU that isn't there",
                |c, _| fs::remove_file(c.paths.firmware.code_without_smm.as_ref().unwrap()).unwrap(),
                false,
                Refused("is missing"),
            ),
            (
                "no worker",
                |c, _| fs::remove_file(c.paths.binaries.join(VIRGL_WORKER_BINARY)).unwrap(),
                false,
                Refused("guesthouse-virgl-worker was not found"),
            ),
            (
                "no worker and a card that has gone",
                |c, m| {
                    fs::remove_file(c.paths.binaries.join(VIRGL_WORKER_BINARY)).unwrap();
                    m.amd_gpu = "0000:09:00.0".into();
                },
                false,
                Allowed,
            ),
        ];
        for (what, change, with_gpu, moves) in cases {
            let scratch = Scratch::new();
            let mut context = roomy(&scratch);
            context.paths.qemu = scratch.path("no-qemu");
            (context.drm_class, context.pci_devices) = (scratch.path("drm"), scratch.path("pci"));
            fake_render_node(&scratch, 128, AMD, "0x1002", 0x13c0);
            fake_render_node(&scratch, 129, XE, "0x8086", 0xe20b);
            fake_render_node(&scratch, 130, I915, "0x8086", 0x4680);
            fake_driver(&scratch, XE, "xe");
            fake_driver(&scratch, I915, "i915");
            let setup = context.paths.linux_sources().join(GUEST_SETUP);
            fs::create_dir_all(&setup).unwrap();
            fs::write(setup.join("setup-own.sh"), "echo ok\n").unwrap();
            crate::testing::with_native_backend(&scratch, &context);
            let worker = scratch.program("native/worker", "#!/bin/sh\nexit 0\n");
            fs::rename(worker, context.paths.binaries.join(VIRGL_WORKER_BINARY)).unwrap();
            let mut machine =
                Machine { vmm_backend: VmmBackend::Native, amd_gpu: AMD.into(), ..fedora(&context) };
            change(&mut context, &mut machine);

            let asked = match check_native(&context, &machine) {
                Ok(()) => Allowed,
                Err(why) => match moves {
                    Refused(part) if why.0.contains(part) => moves,
                    _ => panic!("{what}: {why}"),
                },
            };
            assert_eq!(asked, moves, "{what}");
            // Whatever the answer was, a machine that is there already starts, and from the right firmware.
            let host = RecordingHost::default();
            let mut task = Task::new(&context, &host, "start", machine.clone());
            let gpu = gpu_boot(&mut task).unwrap();
            assert_eq!(matches!(gpu, UbuntuBoot::Amd(_)), with_gpu, "{what}: {gpu:?} {}", task.error);
            let plan = plan_for(&context, &machine, Boot::OwnLinux { iso: String::new(), gpu });
            let firmware = validate_and_resolve_firmware(&plan).unwrap().unwrap();
            assert!(firmware.code.is_file(), "{what}: {}", firmware.code.display());
            assert_eq!(firmware.smm, if with_gpu { "off" } else { "on" }, "{what}");
        }
    }

    #[test]
    fn a_machine_whose_gpu_can_go_is_not_moved_without_the_firmware_it_then_takes() {
        let scratch = Scratch::new();
        let context = roomy(&scratch);
        crate::testing::with_native_backend(&scratch, &context);
        let machine = fedora(&context);
        crate::native_limits::check_native(&context, &machine).unwrap();
        fs::remove_file(&context.paths.firmware.code).unwrap();
        let refused = crate::native_limits::check_native(&context, &machine).unwrap_err();
        assert!(refused.0.contains("is missing"), "{refused}");
    }

    #[test]
    fn native_own_linux_nvidia_probe_checks_nvfwd_worker_instead_of_qemu() {
        use crate::vmm_backend::{NVFWD_WORKER_BINARY, VmmBackend};

        let scratch = Scratch::new();
        let mut context = roomy(&scratch);
        context.paths.qemu = scratch.path("no-qemu");
        crate::testing::with_native_backend(&scratch, &context);

        let folder = context.paths.machines.join("native-nv");
        fs::create_dir_all(&folder).unwrap();
        let (disk, vars) = (folder.join("disk.raw"), folder.join("vars.fd"));
        fs::write(&disk, vec![0u8; 512]).unwrap();
        fs::write(&vars, vec![0u8; 64]).unwrap();
        let machine = Machine {
            kind: Kind::Plain,
            vmm_backend: VmmBackend::Native,
            linux_gpu: true,
            cores: 2,
            ram_gib: 2,
            ..Machine::new("native-nv", "Native NV", &disk.to_string_lossy(), &vars.to_string_lossy())
        };
        machine.save(&context).unwrap();

        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "start", machine.clone());
        let boot = gpu_boot(&mut task).unwrap();
        assert!(matches!(boot, UbuntuBoot::NoGpu { .. }));
        assert!(task.error.contains("guesthouse-nvfwd-worker"), "{}", task.error);

        let nvfwd = context.paths.binaries.join(NVFWD_WORKER_BINARY);
        let fake_nvfwd = scratch.program("native/guesthouse-nvfwd-worker", "#!/bin/sh\nexit 0\n");
        fs::rename(fake_nvfwd, &nvfwd).unwrap();
        let mut task = Task::new(&context, &host, "start", machine);
        let boot = gpu_boot(&mut task).unwrap();
        assert!(matches!(boot, UbuntuBoot::NoGpu { .. }));
        assert!(task.error.contains("allow.txt"), "{}", task.error);
    }
}
