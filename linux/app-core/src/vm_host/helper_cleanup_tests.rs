// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Verified PID + start_time + process-group cleanup for companion helpers.

use super::VmHost;
use super::local::LocalHost;
use crate::clock::Clock;
use crate::daemon::detached;
use crate::machine::{Kind, Machine};
use crate::native_vmm::{BUS_NET_PID_FILE, VIRGL_PID_FILE};
use crate::testing::{Scratch, scratch_context};
use guesthouse_jail::launch::start_time;
use std::fs;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const WAIT_LIMIT: Duration = Duration::from_secs(3);

#[derive(Default)]
struct FastClock(AtomicU64);

impl Clock for FastClock {
    fn now(&self) -> Duration {
        Duration::from_millis(self.0.load(Ordering::Relaxed))
    }

    fn sleep(&self, time: Duration) {
        self.0.fetch_add(time.as_millis() as u64, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(5));
    }
}

fn wait_pid_file(path: &Path) -> u32 {
    let end = Instant::now() + WAIT_LIMIT;
    while Instant::now() < end {
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return pid;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("pid file {} was never written", path.display());
}

fn pid_alive(pid: u32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else { return false };
    !crate::process_stat::has_ended(Some(&stat))
}

fn wait_pid_gone(pid: u32) -> bool {
    let end = Instant::now() + WAIT_LIMIT;
    while Instant::now() < end {
        if !pid_alive(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

fn kill_pid(pid: u32) {
    let _ = Command::new("kill").args(["-KILL", &pid.to_string()]).status();
}

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// A helper that leads its own process group (like `virgl-worker` spawning `virgl_render_server`):
/// even if the parent exits on SIGTERM while the child ignores SIGTERM, cleanup must kill the
/// child too via the verified process group.
#[test]
fn end_helpers_kills_children_of_a_process_group_leader_even_when_parent_exits_first() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.processes = "/proc".into();
    context.clock = Arc::new(FastClock::default());
    context.make_run_folder(None).unwrap();

    let child_pid_file = scratch.path("grandchild.pid");
    let script = format!(
        "sh -c 'trap \"\" TERM; echo $$ > {}; exec sleep 60' &\n\
         trap 'exit 0' TERM\n\
         sleep 60\n",
        child_pid_file.display()
    );
    let mut parent = detached(Command::new("sh").args(["-c", &script])).spawn().unwrap();
    let grandchild_pid = wait_pid_file(&child_pid_file);
    // Let the grandchild finish installing its SIGTERM trap.
    thread::sleep(Duration::from_millis(40));

    let stat = fs::read_to_string(format!("/proc/{}/stat", parent.id())).unwrap();
    let started = start_time(&stat).unwrap();
    let note = context.notes_folder(None).join(VIRGL_PID_FILE);
    fs::create_dir_all(note.parent().unwrap()).unwrap();
    fs::write(&note, format!("{} {started}\n", parent.id())).unwrap();

    let linux = Machine { kind: Kind::Linux, ..Machine::new("u", "U", "/d", "/v") };
    LocalHost::new(&context).stop(&linux, 1).unwrap();

    let grandchild_gone = wait_pid_gone(grandchild_pid);
    kill_pid(grandchild_pid);
    kill_and_reap(&mut parent);

    assert!(grandchild_gone, "child in helper's process group survived helper termination");
}

/// A noted process that does NOT lead its own process group must only be signalled individually,
/// never killing siblings in the outer process group.
#[test]
fn end_helpers_never_signals_process_group_when_helper_is_not_group_leader() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.processes = "/proc".into();
    context.clock = Arc::new(FastClock::default());
    context.make_run_folder(None).unwrap();

    let helper_pid_file = scratch.path("non-leader.pid");
    let sibling_pid_file = scratch.path("sibling.pid");
    let script = format!(
        "sleep 60 & echo $! > {}\n\
         sleep 60 & echo $! > {}\n\
         wait\n",
        helper_pid_file.display(),
        sibling_pid_file.display()
    );
    let mut outer = detached(Command::new("sh").args(["-c", &script])).spawn().unwrap();
    let helper_pid = wait_pid_file(&helper_pid_file);
    let sibling_pid = wait_pid_file(&sibling_pid_file);

    let stat = fs::read_to_string(format!("/proc/{helper_pid}/stat")).unwrap();
    let started = start_time(&stat).unwrap();
    let note = context.notes_folder(None).join(BUS_NET_PID_FILE);
    fs::create_dir_all(note.parent().unwrap()).unwrap();
    fs::write(&note, format!("{helper_pid} {started}\n")).unwrap();

    LocalHost::new(&context).release().unwrap();

    let helper_gone = wait_pid_gone(helper_pid);
    thread::sleep(Duration::from_millis(50));
    let sibling_still_alive = pid_alive(sibling_pid);

    kill_pid(helper_pid);
    kill_pid(sibling_pid);
    kill_and_reap(&mut outer);

    assert!(helper_gone, "noted non-leader helper should be terminated");
    assert!(sibling_still_alive, "sibling in outer process group must not be signalled");
}

/// A recycled PID whose kernel start time no longer matches the note must never be signalled.
#[test]
fn end_helpers_ignores_note_with_mismatched_start_time() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.processes = "/proc".into();
    context.clock = Arc::new(FastClock::default());
    context.make_run_folder(None).unwrap();

    let mut unrelated = detached(Command::new("sleep").arg("60")).spawn().unwrap();
    let stat = fs::read_to_string(format!("/proc/{}/stat", unrelated.id())).unwrap();
    let started = start_time(&stat).unwrap();
    let note = context.notes_folder(None).join(BUS_NET_PID_FILE);
    fs::create_dir_all(note.parent().unwrap()).unwrap();
    fs::write(&note, format!("{} {}\n", unrelated.id(), started + 1)).unwrap();

    LocalHost::new(&context).release().unwrap();
    thread::sleep(Duration::from_millis(50));
    let still_alive = unrelated.try_wait().unwrap().is_none();
    kill_and_reap(&mut unrelated);

    assert!(still_alive, "unrelated process with different start time must not be signalled");
}

/// Even if a detached child already exited (zombie) before cleanup, its lingering grandchild in
/// the same process group is still terminated when cleaning up the child.
#[test]
fn end_child_group_kills_surviving_grandchild_after_leader_exits() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.clock = Arc::new(FastClock::default());

    let child_pid_file = scratch.path("z-grandchild.pid");
    let script = format!(
        "sh -c 'trap \"\" TERM; echo $$ > {}; exec sleep 60' &\n\
         while [ ! -s {} ]; do sleep 0.01; done\n\
         exit 0\n",
        child_pid_file.display(),
        child_pid_file.display(),
    );
    let mut parent = detached(Command::new("sh").args(["-c", &script])).spawn().unwrap();
    let grandchild_pid = wait_pid_file(&child_pid_file);
    // Let the parent become an unreaped zombie and the grandchild install its TERM trap.
    thread::sleep(Duration::from_millis(60));

    super::process_stop::end_child_group(
        &context,
        &mut parent,
        Duration::from_millis(50),
        Duration::from_secs(2),
        Duration::from_millis(10),
    );

    let grandchild_gone = wait_pid_gone(grandchild_pid);
    kill_pid(grandchild_pid);
    let _ = parent.wait();
    assert!(grandchild_gone, "grandchild must not survive a detached leader's exit");
}

#[test]
fn virgl_worker_startup_failure_reports_worker_reason_without_starting_vmm() {
    use crate::gpu_maker::GpuMaker;
    use crate::linux::amd::{AmdCard, AmdMode};
    use crate::slots;
    use crate::vm_args::{AmdBoot, Boot, UbuntuBoot, VmPlan};
    use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};
    use std::path::PathBuf;

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.clock = Arc::new(FastClock::default());
    context.make_run_folder(None).unwrap();

    let vmm_ran = scratch.path("vmm-ran");
    let net_pid = scratch.path("net-pid");
    let net_script = format!(
        "#!/bin/sh\necho $$ > {}\nwhile [ \"$1\" != --socket ]; do shift; done\ntouch \"$2\"\necho >&0\nexec sleep 60\n",
        net_pid.display()
    );
    let helper_bin = scratch.program("bin/guesthouse-bus-helper", &net_script);

    // Simulates `virgl-worker` binding `--sock` before entering jail/init, then failing during
    // sandbox or renderer init without reporting readiness on stdin.
    let virgl_script = "#!/bin/sh\n\
        sock=''\nprev=''\n\
        for arg in \"$@\"; do\n\
          if [ \"$prev\" = '--sock' ]; then sock=\"$arg\"; fi\n\
          prev=\"$arg\"\n\
        done\n\
        [ -n \"$sock\" ] && touch \"$sock\"\n\
        echo 'guesthouse-virgl-worker: simulated Vulkan init failed' >&2\n\
        sleep 0.05\n\
        exit 2\n";
    let virgl_bin = scratch.program("bin/guesthouse-virgl-worker", virgl_script);
    let vmm_script =
        format!("#!/bin/sh\ntouch {}\necho 'vmm connection failed' >&2\nexit 1\n", vmm_ran.display());
    let vmm_bin = scratch.program("bin/guesthouse-vmm", &vmm_script);

    let machine = Machine {
        kind: Kind::Linux,
        vmm_backend: VmmBackend::Native,
        sound: false,
        network_mode: crate::network::Mode::None,
        ..Machine::new("u-virgl-fail", "Ubuntu Fail", "/vm/ubuntu.raw", "/vm/vars.fd")
    };
    let amd_boot = AmdBoot {
        maker: GpuMaker::Amd,
        card: AmdCard {
            pci: "0000:03:00.0".into(),
            render_node: PathBuf::from("/dev/dri/renderD128"),
            name: "AMD".into(),
            device: 0x744c,
        },
        mode: AmdMode::Native,
        setup_image: None,
    };
    let plan = VmPlan::new(&context, &machine, Boot::Ubuntu(UbuntuBoot::Amd(amd_boot)), slots::first(), 0);
    let bins = NativeVmmBinaries {
        vmm: vmm_bin,
        bus_helper: Some(helper_bin),
        nvfwd_worker: None,
        virgl_worker: Some(virgl_bin),
    };

    let err = LocalHost::new(&context).start_with_resolution(&plan, &machine, None, Some(bins)).unwrap_err();
    if let Ok(pid) = fs::read_to_string(&net_pid).ok().and_then(|s| s.trim().parse::<u32>().ok()).ok_or(()) {
        kill_pid(pid);
    }

    assert!(!vmm_ran.exists(), "VMM must not start when virgl-worker failed init");
    assert!(err.0.contains("simulated Vulkan init failed"), "expected worker's error reason, got: {err}");
}

#[test]
fn native_tpm_monitor_wait_surfaces_vmm_swtpm_timeout_reason() {
    use crate::slots;
    use crate::vm_args::{Boot, VmPlan};
    use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};
    use std::path::PathBuf;

    struct TpmDelayClock {
        at_ms: AtomicU64,
        release_at: Duration,
        gate: PathBuf,
    }

    impl Clock for TpmDelayClock {
        fn now(&self) -> Duration {
            Duration::from_millis(self.at_ms.load(Ordering::Relaxed))
        }

        fn sleep(&self, time: Duration) {
            let next =
                self.at_ms.fetch_add(time.as_millis() as u64, Ordering::Relaxed) + time.as_millis() as u64;
            if Duration::from_millis(next) >= self.release_at && !self.gate.exists() {
                let _ = fs::write(&self.gate, b"go");
                thread::sleep(Duration::from_millis(80));
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }
    }

    let scratch = Scratch::new();
    let gate = scratch.path("swtpm-timeout-gate");
    let mut context = scratch_context(&scratch);
    context.clock = Arc::new(TpmDelayClock {
        at_ms: AtomicU64::new(0),
        release_at: Duration::from_secs(30),
        gate: gate.clone(),
    });
    context.paths.firmware.code_secure = scratch.write("firmware/OVMF_CODE.secboot.fd", vec![0u8; 64]);
    context.make_run_folder(None).unwrap();

    let swtpm_pid = scratch.path("swtpm-pid");
    let net_pid = scratch.path("net-pid");
    let helper_script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = swtpm-jail ]; then\n\
           sock=''\nprev=''\n\
           for arg in \"$@\"; do\n\
             if [ \"$prev\" = '--sock' ]; then sock=\"$arg\"; fi\n\
             prev=\"$arg\"\n\
           done\n\
           [ -n \"$sock\" ] && touch \"$sock\"\n\
           echo $$ > {}\n\
           exec sleep 60\n\
         fi\n\
         sock=''\nprev=''\n\
         for arg in \"$@\"; do\n\
           if [ \"$prev\" = '--socket' ]; then sock=\"$arg\"; fi\n\
           prev=\"$arg\"\n\
         done\n\
         [ -n \"$sock\" ] && touch \"$sock\"\n\
         echo $$ > {}\n\
         echo >&0\n\
         exec sleep 60\n",
        swtpm_pid.display(),
        net_pid.display(),
    );
    let helper_bin = scratch.program("bin/guesthouse-bus-helper", &helper_script);
    let vmm_script = format!(
        "#!/bin/sh\n\
         while [ ! -f {} ]; do sleep 0.005; done\n\
         echo 'connect --tpm-socket /run/tpm/tpm.sock: Resource temporarily unavailable' >&2\n\
         exit 1\n",
        gate.display(),
    );
    let vmm_bin = scratch.program("bin/guesthouse-vmm", &vmm_script);

    let machine = Machine {
        kind: Kind::Plain,
        vmm_backend: VmmBackend::Native,
        tpm: true,
        sound: false,
        network_mode: crate::network::Mode::None,
        ..Machine::new("tpm-wait", "TPM Wait", "/vm/disk.raw", "/vm/vars.fd")
    };
    let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
    let bins = NativeVmmBinaries {
        vmm: vmm_bin,
        bus_helper: Some(helper_bin),
        nvfwd_worker: None,
        virgl_worker: None,
    };

    let err = LocalHost::new(&context).start_with_resolution(&plan, &machine, None, Some(bins)).unwrap_err();
    for pid_file in [&swtpm_pid, &net_pid] {
        if let Ok(pid) =
            fs::read_to_string(pid_file).ok().and_then(|s| s.trim().parse::<u32>().ok()).ok_or(())
        {
            kill_pid(pid);
        }
    }

    assert!(
        err.0.contains("connect --tpm-socket /run/tpm/tpm.sock"),
        "expected VMM's swtpm timeout reason after 30 s, got: {err}"
    );
}

#[test]
fn native_plain_monitor_wait_keeps_default_limit_and_names_vmm() {
    use crate::slots;
    use crate::vm_args::{Boot, VmPlan};
    use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let clock = Arc::new(FastClock::default());
    context.clock = clock.clone();
    context.make_run_folder(None).unwrap();

    let vmm_bin = scratch.program("bin/guesthouse-vmm", "#!/bin/sh\nexec sleep 60\n");
    let machine = Machine {
        kind: Kind::Plain,
        vmm_backend: VmmBackend::Native,
        tpm: false,
        sound: false,
        network_mode: crate::network::Mode::None,
        ..Machine::new("plain-wait", "Plain Wait", "/vm/disk.raw", "/vm/vars.fd")
    };
    let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
    let bins = NativeVmmBinaries { vmm: vmm_bin, bus_helper: None, nvfwd_worker: None, virgl_worker: None };

    let err = LocalHost::new(&context).start_with_resolution(&plan, &machine, None, Some(bins)).unwrap_err();
    assert!(err.0.contains("guesthouse-vmm started, but its monitor never answered."), "{err}");
    assert!(
        clock.now() < Duration::from_secs(30),
        "non-TPM native start should keep default 20 s monitor wait (saw {:?})",
        clock.now()
    );
}

fn spawn_retrying_busy(cmd: &mut Command) -> Child {
    for _ in 0..20 {
        match cmd.spawn() {
            Ok(child) => return child,
            Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("failed to spawn test process: {err}"),
        }
    }
    cmd.spawn().unwrap()
}

#[test]
fn other_install_vm_in_slot_keeps_its_swtpm_and_passt_alive_on_release() {
    use crate::processes::{all_leftovers, leftovers, memory_taken, qemu_pid};
    use crate::slots;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.processes = "/proc".into();
    context.memory_holders = "/proc".into();
    context.make_run_folder(None).unwrap();
    let run = context.run_folder(None);

    let copy_bash = |to: &Path| {
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::copy("/bin/bash", to).unwrap();
    };
    let spawn_blocking = |program: &Path, words: &[String]| -> Child {
        let mut cmd = Command::new(program);
        cmd.args(["-c", "read x; exit 0"]).args(words).stdin(Stdio::piped()).process_group(0);
        spawn_retrying_busy(&mut cmd)
    };

    let other_qemu = scratch.path("other/qemu-system-x86_64");
    let swtpm_bin = scratch.path("bin/swtpm");
    let passt_bin = scratch.path("bin/passt");
    copy_bash(&other_qemu);
    copy_bash(&swtpm_bin);
    copy_bash(&passt_bin);

    let mut qemu = spawn_blocking(
        &other_qemu,
        &["-qmp".into(), format!("unix:{}/qmp.sock,server=on,wait=off", run.display())],
    );
    let mut swtpm = spawn_blocking(
        &swtpm_bin,
        &["socket".into(), "--ctrl".into(), format!("type=unixio,path={}/tpm.sock", run.display())],
    );
    let mut passt = spawn_blocking(&passt_bin, &[]);
    thread::sleep(Duration::from_millis(100));

    let passt_stat = fs::read_to_string(format!("/proc/{}/stat", passt.id())).unwrap();
    let passt_started = start_time(&passt_stat).unwrap();
    let notes = context.notes_folder(None);
    fs::create_dir_all(&notes).unwrap();
    fs::write(notes.join(crate::vm_args::PASST_PID_FILE), format!("{} {passt_started}\n", passt.id()))
        .unwrap();
    fs::write(
        crate::tasks::task_path(&context, None),
        r#"{"action":"start","machine":"theirs","pid":0,"step":"","error":""}"#,
    )
    .unwrap();

    let own_qemu = qemu_pid(&context, None);
    let mem_taken = memory_taken(&context, None);
    let slot_left = leftovers(&context, None);
    let all_left = all_leftovers(&context);
    let next_free = crate::tasks::free_slot(&context);

    let release_err = LocalHost::new(&context).release();
    thread::sleep(Duration::from_millis(150));

    let qemu_alive = qemu.try_wait().unwrap().is_none();
    let swtpm_alive = swtpm.try_wait().unwrap().is_none();
    let passt_alive = passt.try_wait().unwrap().is_none();

    for child in [&mut qemu, &mut swtpm, &mut passt] {
        kill_and_reap(child);
    }

    assert!(
        release_err.is_err(),
        "release must fail instead of returning Ok while another install's VM runs"
    );

    assert_eq!(own_qemu, None);
    assert!(!mem_taken);
    assert_eq!(slot_left, None, "another install's running VM must prevent helper leftovers");
    assert!(
        all_left.is_empty(),
        "all_leftovers must ignore slots used by another install's VM: {all_left:?}"
    );
    assert_eq!(
        next_free,
        Some(slots::number(1)),
        "free_slot must skip a slot occupied by another install's VM"
    );
    assert!(qemu_alive, "other install's QEMU must stay alive");
    assert!(swtpm_alive, "release must not terminate another install's swtpm");
    assert!(passt_alive, "release must not terminate another install's passt");
}

#[test]
fn stop_waits_for_dying_bwrap_wrapper_and_stops_gpu_daemon() {
    use crate::processes::{any_vm_in_slot, qemu_pid};
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.processes = "/proc".into();
    context.memory_holders = "/proc".into();
    context.make_run_folder(None).unwrap();
    let run = context.run_folder(None);

    let bwrap = scratch.path("usr/bin/bwrap");
    let qemu = context.paths.qemu.display().to_string();
    let mut wrapper = Command::new("/bin/bash")
        .arg0(&bwrap)
        .args([
            "-c",
            "sleep 0.15; exit 0",
            "--",
            "--unshare-user",
            "--",
            &qemu,
            "-qmp",
            &format!("unix:{}/qmp.sock,server=on,wait=off", run.display()),
        ])
        .stdin(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();

    let mut daemon = Command::new("find")
        .arg0(context.paths.binary("guesthouse-daemon"))
        .arg(&context.paths.runtime)
        .args(["-maxdepth", "0", "-exec", "sleep", "30", ";"])
        .env("GUESTHOUSE_SLOT", "0")
        .process_group(0)
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(50));

    let gpu = Machine::new("gpu-wrap", "GPU Wrap", "", "");
    assert_eq!(qemu_pid(&context, None), None, "bwrap wrapper alone must not match own qemu_pid");
    assert!(any_vm_in_slot(&context, None), "living bwrap wrapper must be seen by any_vm_in_slot");

    let stopped = LocalHost::new(&context).stop(&gpu, 1);
    thread::sleep(Duration::from_millis(100));
    let daemon_alive = daemon.try_wait().unwrap().is_none();

    let _ = Command::new("kill").args(["-KILL", &format!("-{}", daemon.id())]).status();
    let _ = daemon.wait();
    kill_and_reap(&mut wrapper);

    assert_eq!(stopped, Ok(super::Stopped::Cleanly));
    assert!(!daemon_alive, "stop must wait for the dying bwrap wrapper and then stop the GPU daemon");
}

#[test]
fn stop_and_release_fail_when_vm_wrapper_never_exits() {
    use crate::processes::stand_in::fake_process;

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let clock = Arc::new(FastClock::default());
    context.clock = clock;
    context.make_run_folder(None).unwrap();
    let run = context.run_folder(None);

    let qemu = context.paths.qemu.display().to_string();
    let qmp = format!("unix:{}/qmp.sock,server=on,wait=off", run.display());
    fake_process(&context, 901, &["/usr/bin/bwrap", "--unshare-user", "--", &qemu, "-qmp", &qmp], &[], "");

    let gpu = Machine::new("gpu-stuck", "GPU Stuck", "", "");
    let plain = Machine { kind: Kind::Plain, ..Machine::new("plain-stuck", "Plain Stuck", "", "") };
    let host = LocalHost::new(&context);

    let released = host.release();
    let stopped_gpu = host.stop(&gpu, 1);
    let stopped_plain = host.stop(&plain, 1);

    assert!(released.is_err(), "release must fail instead of returning Ok while a VM remains: {released:?}");
    assert!(stopped_gpu.is_err(), "GPU stop must fail while a VM wrapper stays alive: {stopped_gpu:?}");
    assert!(stopped_plain.is_err(), "plain stop must fail while a VM wrapper stays alive: {stopped_plain:?}");
}
