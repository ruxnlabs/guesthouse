//! Which starts have `guesthouse-agent-broker` beside them, and that it goes with the VM.

use super::*;
use crate::monitor::MAIN_SOCKET;
use crate::network::Mode;
use crate::vm_args::UbuntuBoot;
use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};
use crate::vmm_control::VMM_CONTROL_SOCKET;
use guesthouse_basics::capped_line::read_capped_line;
use std::io::{BufReader, Write};
use std::os::unix::net::UnixListener;

const MOST_LINE: usize = 1 << 16;
/// Answers any question of either backend's monitor as a VM that runs.
const RUNNING: &[u8] = b"{\"return\":{\"status\":\"running\"},\"ok\":true,\"running\":true,\"paused\":false,\
                         \"online_vcpus\":2,\"total_vcpus\":2}\n";

/// A PC of a test's own, with a pretend VM of either backend and a pretend broker.
struct Pc {
    scratch: Scratch,
    context: crate::context::Context,
    vm: PathBuf,
    broker: PathBuf,
}

impl Pc {
    fn new() -> Self {
        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        let (_, vm) = pretend_programs(&scratch, &mut context);
        let broker = scratch.path("broker-pid");
        // Its name stays in its own words, by which a stop knows it.
        let script = format!(
            "#!/bin/sh\necho \"$*\" > {}\necho $$ > {}\nwhile :; do sleep 0.05; done\n",
            scratch.path("broker-words").display(),
            broker.display()
        );
        scratch.program(&format!("program/{}", crate::agent_broker::PROGRAM), &script);
        context.make_run_folder(None).unwrap();
        Self { scratch, context, vm, broker }
    }

    /// Answers at the backend's monitor once the pretend VM runs.
    fn answer_monitor(&self, backend: VmmBackend) {
        let native = backend == VmmBackend::Native;
        let socket =
            self.context.run_folder(None).join(if native { VMM_CONTROL_SOCKET } else { MAIN_SOCKET });
        let vm = self.vm.clone();
        thread::spawn(move || {
            while read_pid(&vm).is_none() {
                thread::sleep(Duration::from_millis(2));
            }
            if native {
                // The bus' own, which is there before the monitor answers.
                fs::write(socket.with_file_name("agent.sock"), "").unwrap();
            }
            let listener = UnixListener::bind(socket).unwrap();
            for stream in listener.incoming().map_while(|stream| stream.ok()) {
                let mut writer = stream.try_clone().unwrap();
                if !native {
                    let _ = writer.write_all(b"{\"QMP\": {\"version\": {}, \"capabilities\": []}}\n");
                }
                let mut reader = BufReader::new(stream);
                while let Ok(Some(_)) = read_capped_line(&mut reader, MOST_LINE) {
                    let _ = writer.write_all(RUNNING);
                }
            }
        });
    }

    fn plan(&self, machine: &Machine, boot: Boot) -> VmPlan {
        VmPlan::new(&self.context, machine, boot, slots::first(), 0)
    }

    fn start(&self, machine: &Machine, plan: &VmPlan) -> Result<()> {
        let native = NativeVmmBinaries {
            vmm: self.context.paths.qemu.clone(),
            bus_helper: Some(pretend_net_helper(&self.scratch, &self.scratch.path("net-pid"))),
            nvfwd_worker: None,
            virgl_worker: None,
        };
        let started = LocalHost::new(&self.context).start_with_resolution(plan, machine, None, Some(native));
        end_pretend_program(&self.scratch.path("net-pid"));
        started
    }
}

fn machine(kind: Kind, backend: VmmBackend) -> Machine {
    Machine {
        kind,
        vmm_backend: backend,
        start_without_jail: true,
        sound: false,
        network_mode: Mode::None,
        ..Machine::new("vm", "VM", "/vm/disk.raw", "/vm/vars.fd")
    }
}

/// An Ubuntu machine and a Linux the user installed.
fn linux_guests(backend: VmmBackend) -> [(Machine, Boot); 2] {
    let gpu = || UbuntuBoot::NoGpu { reason_file: "/r/reason".into() };
    let own = Machine { linux_gpu: true, ..machine(Kind::Plain, backend) };
    [
        (machine(Kind::Linux, backend), Boot::Ubuntu(gpu())),
        (own, Boot::OwnLinux { iso: String::new(), gpu: gpu() }),
    ]
}

#[test]
fn a_linux_guest_has_a_broker_from_its_start_to_its_stop() {
    for (machine, boot) in linux_guests(VmmBackend::Qemu) {
        let what = format!("{:?}", machine.kind);
        let pc = Pc::new();
        pc.answer_monitor(machine.vmm_backend);
        let plan = pc.plan(&machine, boot);
        let started = pc.start(&machine, &plan);
        let running = left_running(&pc.broker);
        end_pretend_program(&pc.vm);
        assert_eq!(started, Ok(()), "{what}");
        let running = running.unwrap_or_else(|| panic!("no broker for {what}"));
        let run = |name: &str| plan.run_folder.join(name).display().to_string();
        let wanted =
            format!("--guest-socket {} --client-socket {}", run("agent-guest.sock"), run("agent.sock"));
        assert_eq!(fs::read_to_string(pc.scratch.path("broker-words")).unwrap().trim(), wanted);
        fs::write(plan.run_folder.join("agent.sock"), "").unwrap();

        // The context's own /proc shows no VM, as after the guest has shut down.
        LocalHost::new(&pc.context).stop(&machine, 1).unwrap();
        let end = Instant::now() + NOTICE_WITHIN;
        while is_running(running) && Instant::now() < end {
            thread::sleep(Duration::from_millis(10));
        }
        let left = is_running(running);
        end_pretend_program(&pc.broker);
        assert!(!left, "the stop left the broker of {what}");
        assert!(!plan.run_folder.join("agent.sock").exists(), "{what}");
    }
}

/// A plain machine on either backend, and any on the native one, whose bus has made an `agent.sock` of its own.
#[test]
fn a_machine_without_the_port_has_no_broker_and_no_socket_that_looks_like_its() {
    let plain = |backend| (machine(Kind::Plain, backend), Boot::Plain { iso: String::new() });
    let guests = [plain(VmmBackend::Native), plain(VmmBackend::Qemu)];
    for (machine, boot) in guests.into_iter().chain(linux_guests(VmmBackend::Native)) {
        let what = format!("{:?} on {:?}", machine.kind, machine.vmm_backend);
        let pc = Pc::new();
        pc.answer_monitor(machine.vmm_backend);
        let started = pc.start(&machine, &pc.plan(&machine, boot));
        end_pretend_program(&pc.vm);
        assert_eq!(started, Ok(()), "{what}");
        assert!(!pc.broker.exists(), "{what}");
        assert!(!pc.context.run_folder(None).join("agent.sock").exists(), "{what}");
    }
}

#[test]
fn nothing_is_taken_for_a_broker_that_this_build_does_not_have() {
    let pc = Pc::new();
    fs::remove_file(pc.context.paths.program.join(crate::agent_broker::PROGRAM)).unwrap();
    pc.answer_monitor(VmmBackend::Qemu);
    let [(machine, boot), _] = linux_guests(VmmBackend::Qemu);
    let started = pc.start(&machine, &pc.plan(&machine, boot));
    end_pretend_program(&pc.vm);
    assert_eq!(started, Ok(()));
    assert!(!pc.context.run_folder(None).join("agent.sock").exists());
}

#[test]
fn a_vm_that_never_answers_gets_no_broker() {
    for (machine, boot) in linux_guests(VmmBackend::Qemu) {
        let mut pc = Pc::new();
        pc.context.clock = Arc::new(QuickClock::default());
        let started = pc.start(&machine, &pc.plan(&machine, boot));
        end_pretend_program(&pc.vm);
        assert!(started.unwrap_err().0.contains("monitor never answered"));
        assert!(!pc.broker.exists());
    }
}
