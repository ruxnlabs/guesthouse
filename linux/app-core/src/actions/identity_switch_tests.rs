use super::*;
use crate::actions::boot;
use crate::actions::desktop::{BOOT_LINE, SERIAL_FILE};
use crate::actions::identity_restart::RESTART_SCRIPT;
use crate::actions::tests::{machine, plain_task_context};
use crate::agent::GuestAgent;
use crate::agent::stand_in::ScriptedAgent;
use crate::context::Context;
use crate::failure::Failure;
use crate::gpu_identity::{AMD_RENDER, MICROSOFT_RENDER, NVIDIA_RENDER, read_state, write_state};
use crate::machine::Machine;
use crate::testing::Scratch;
use crate::vm_args::VmPlan;
use crate::vm_host::VmHost;
use crate::vm_host::stand_in::RecordingHost;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const DESKTOP_UP: &str = "3\n";
const GPU_UP: &str = "gpu working 1\n";
const NO_GPU: &str = "gpu working 0\n";
const STAGED: &str = "package in: oem7.inf\r\nidentity staged\r\n";
const REFUSED: &str = "stay: Windows' driver store has no copy of vrd.sys.\r\n";
const RESTARTED: &str = "restarting\r\n";
/// What the stand-in host says when asked to stop with the time a shutdown by choice gets.
const STOP_BY_CHOICE: &str = "stop 100";

fn on_nvidia() -> Machine {
    Machine::new("x", "x", "", "")
}

fn on_amd() -> Machine {
    Machine { amd_gpu: "0000:7c:00.0".into(), ..on_nvidia() }
}

fn staged() -> IdentityState {
    IdentityState { shown: Shown::Maker, restart_due: true, ..IdentityState::default() }
}

#[test]
fn a_start_that_staged_the_package_on_microsofts_number_starts_a_new_vm() {
    assert!(new_vm_needed(MICROSOFT_RENDER, &staged(), &on_nvidia()));
}

#[test]
fn a_vm_already_on_nvidias_number_is_not_started_again() {
    assert!(!new_vm_needed(NVIDIA_RENDER, &staged(), &on_nvidia()));
    let settled = IdentityState { shown: Shown::Maker, ..IdentityState::default() };
    assert!(!new_vm_needed(NVIDIA_RENDER, &settled, &on_nvidia()));
}

#[test]
fn an_amd_machine_moves_to_amds_number_and_stays_there() {
    let staged = IdentityState { package_vendor: AMD_RENDER.vendor, ..staged() };
    assert!(new_vm_needed(MICROSOFT_RENDER, &staged, &on_amd()));
    assert!(new_vm_needed(NVIDIA_RENDER, &staged, &on_amd()), "NVIDIA's number is not AMD's");
    assert!(!new_vm_needed(AMD_RENDER, &staged, &on_amd()));
}

#[test]
fn a_guest_that_kept_microsofts_number_is_not_started_again() {
    let refused =
        IdentityState { reason: "why".into(), failed_script: "abc".into(), ..IdentityState::default() };
    assert!(!new_vm_needed(MICROSOFT_RENDER, &refused, &on_nvidia()));
    assert!(!new_vm_needed(MICROSOFT_RENDER, &IdentityState::default(), &on_nvidia()));
}

#[test]
fn a_fall_back_to_microsofts_number_is_not_a_reason_for_a_new_vm() {
    let fell_back = IdentityState { reason: "back".into(), ..IdentityState::default() };
    assert!(!new_vm_needed(NVIDIA_RENDER, &fell_back, &on_nvidia()), "that start has failed and ends");
}

/// A guest that answers as scripted, and whose firmware boots again when Windows is asked to restart.
struct Guest {
    scripted: ScriptedAgent,
    serial: PathBuf,
}

impl GuestAgent for Guest {
    fn ask(&self, end: &crate::guest_end::GuestEnd, token: &str, script: &str, seconds: u64) -> String {
        if script == RESTART_SCRIPT {
            let mut serial = OpenOptions::new().append(true).create(true).open(&self.serial).unwrap();
            serial.write_all(BOOT_LINE).unwrap();
        }
        self.scripted.ask(end, token, script, seconds)
    }
}

struct Rig {
    context: Context,
    guest: Arc<Guest>,
    machine: Machine,
}

impl Rig {
    /// A guest on a QEMU that can set the identity, with the identity script in the program folder.
    fn new(scratch: &Scratch, answers: &[&str]) -> Self {
        let mut context = plain_task_context(scratch);
        scratch.write("program/guest/gpu-identity.ps1", "make the package");
        context.paths.qemu =
            scratch.program("qemu", "#!/bin/sh\necho 'channel=<str>'; echo 'vendor-id=<uint16>'\n");
        let folder = context.run_folder(None);
        fs::create_dir_all(&folder).unwrap();
        let serial = folder.join(SERIAL_FILE);
        fs::write(&serial, BOOT_LINE).unwrap();
        let guest = Arc::new(Guest { scripted: ScriptedAgent::answering(answers), serial });
        context.agent = guest.clone();
        let machine = machine(&context);
        crate::agent::make_token(&context, &machine).unwrap();
        Self { context, guest, machine }
    }

    /// A VM that comes up and stays, as one whose start gets as far as its desktop does.
    fn keeps_running(self) -> Self {
        crate::actions::tests::with_vm_running(&self.context);
        self
    }

    fn boot(&self, host: &RecordingHost) -> (Result<()>, String) {
        let mut task = Task::new(&self.context, host, "start", self.machine.clone());
        let result = boot(&mut task);
        (result, task.error)
    }

    fn asked(&self) -> Vec<String> {
        self.guest.scripted.requests.lock().unwrap().iter().map(|(_, _, script)| script.clone()).collect()
    }

    fn state(&self) -> IdentityState {
        read_state(&self.context, &self.machine)
    }
}

fn identities(host: &RecordingHost) -> Vec<PciIdentity> {
    host.plans.lock().unwrap().iter().map(|plan| plan.render_identity).collect()
}

#[test]
fn the_start_that_stages_the_package_ends_on_nvidias_number_after_one_new_vm() {
    let scratch = Scratch::new();
    let rig =
        Rig::new(&scratch, &[DESKTOP_UP, GPU_UP, STAGED, DESKTOP_UP, GPU_UP, RESTARTED, DESKTOP_UP, GPU_UP])
            .keeps_running();
    let host = RecordingHost::default();
    let (result, error) = rig.boot(&host);
    assert_eq!(result, Ok(()));
    assert_eq!(error, "");
    assert_eq!(host.said()[..3], ["start gpu", STOP_BY_CHOICE, "start gpu"]);
    assert_eq!(identities(&host), [MICROSOFT_RENDER, NVIDIA_RENDER]);
    let asked = rig.asked();
    assert!(asked[2].ends_with("make the package"), "the package is made in the first VM");
    assert_eq!(asked[5], RESTART_SCRIPT, "and Windows restarts once in the second");
    assert_eq!(rig.state(), IdentityState { shown: Shown::Maker, ..IdentityState::default() });

    let host = RecordingHost::default();
    let before = rig.asked().len();
    *rig.guest.scripted.answers.lock().unwrap() = [DESKTOP_UP, GPU_UP].map(String::from).into();
    assert_eq!(rig.boot(&host).0, Ok(()));
    assert_eq!(host.said()[..1], ["start gpu"], "the next start is one VM");
    assert_eq!(identities(&host), [NVIDIA_RENDER]);
    assert!(!rig.asked()[before..].contains(&RESTART_SCRIPT.to_owned()));
}

#[test]
fn a_start_already_due_its_windows_restart_needs_no_new_vm() {
    let scratch = Scratch::new();
    let rig = Rig::new(&scratch, &[DESKTOP_UP, GPU_UP, RESTARTED, DESKTOP_UP, GPU_UP]).keeps_running();
    write_state(&rig.context, &rig.machine, &staged()).unwrap();
    let host = RecordingHost::default();
    assert_eq!(rig.boot(&host), (Ok(()), String::new()));
    assert_eq!(identities(&host), [NVIDIA_RENDER]);
    assert!(!host.said().contains(&STOP_BY_CHOICE.to_owned()));
    assert_eq!(rig.asked()[2], RESTART_SCRIPT);
}

#[test]
fn a_guest_that_will_not_take_the_package_stays_in_one_vm_and_says_why() {
    let scratch = Scratch::new();
    let rig = Rig::new(&scratch, &[DESKTOP_UP, GPU_UP, REFUSED]);
    let host = RecordingHost::default();
    assert_eq!(rig.boot(&host).0, Ok(()));
    assert_eq!(identities(&host), [MICROSOFT_RENDER]);
    assert!(!host.said().contains(&STOP_BY_CHOICE.to_owned()));
    let state = rig.state();
    assert_eq!(state.shown, Shown::Microsoft);
    assert!(state.reason.contains("vrd.sys"));
}

#[test]
fn a_new_vm_with_no_gpu_goes_back_to_microsofts_number_and_turns_off() {
    let scratch = Scratch::new();
    let mut answers = vec![DESKTOP_UP, GPU_UP, STAGED, DESKTOP_UP];
    answers.extend([NO_GPU; 10]);
    let rig = Rig::new(&scratch, &answers);
    let host = RecordingHost::default();
    let (result, _) = rig.boot(&host);
    assert!(result.unwrap_err().0.contains("Microsoft's vendor ID again"));
    assert_eq!(host.said(), ["start gpu", STOP_BY_CHOICE, "start gpu", "stop 30"]);
    let state = rig.state();
    assert_eq!(state.shown, Shown::Microsoft);
    assert!(!state.restart_due);
}

#[test]
fn a_new_vm_that_will_not_start_leaves_nothing_running() {
    let scratch = Scratch::new();
    let rig = Rig::new(&scratch, &[DESKTOP_UP, GPU_UP, STAGED]);
    let host = RecordingHost::default();
    let mut task = Task::new(&rig.context, &host, "start", rig.machine.clone());
    let stand_in = StartsOnce { host: &host, started: Default::default() };
    task.host = &stand_in;
    let result = boot(&mut task);
    assert_eq!(result, Err(Failure::new("no room")));
    assert_eq!(host.said(), ["start gpu", STOP_BY_CHOICE, "start gpu", "release", "stop 30"]);
    assert_eq!(rig.state().shown, Shown::Maker, "the package is in, so the next start tries again");
}

/// A host whose second start fails.
struct StartsOnce<'a> {
    host: &'a RecordingHost,
    started: AtomicBool,
}

impl VmHost for StartsOnce<'_> {
    fn start(&self, plan: &VmPlan, machine: &Machine) -> Result<()> {
        self.host.start(plan, machine)?;
        if self.started.swap(true, Ordering::Relaxed) {
            return Err(Failure::new("no room"));
        }
        Ok(())
    }

    fn stop(&self, machine: &Machine, seconds: u64) -> Result<Stopped> {
        self.host.stop(machine, seconds)
    }

    fn release(&self) -> Result<()> {
        self.host.release()
    }
}

/// A start whose new VM comes up on the maker's number with no GPU: the package goes in, the VM
/// starts again, and every check there says none is working.
fn failing_switch() -> Vec<&'static str> {
    let mut answers = vec![DESKTOP_UP, GPU_UP, STAGED, DESKTOP_UP];
    answers.extend([NO_GPU; 10]);
    answers
}

fn answer(rig: &Rig, answers: &[&str]) {
    *rig.guest.scripted.answers.lock().unwrap() = answers.iter().map(|text| (*text).to_owned()).collect();
}

const SWITCH_THAT_WORKS: [&str; 8] =
    [DESKTOP_UP, GPU_UP, STAGED, DESKTOP_UP, GPU_UP, RESTARTED, DESKTOP_UP, GPU_UP];

#[test]
fn a_gpu_missing_once_after_windows_restart_is_tried_again_at_the_next_start_and_kept() {
    // As it went on a first start after an install: the package was in from the install, the check
    // passed on NVIDIA's number, Windows restarted, and then no GPU was working.
    let scratch = Scratch::new();
    let mut answers = vec![DESKTOP_UP, GPU_UP, RESTARTED, DESKTOP_UP];
    answers.extend([NO_GPU; 10]);
    let rig = Rig::new(&scratch, &answers);
    write_state(&rig.context, &rig.machine, &staged()).unwrap();
    let host = RecordingHost::default();
    let said = rig.boot(&host).0.unwrap_err().0;
    assert!(said.ends_with("That start then tries NVIDIA's once more."), "{said}");
    assert_eq!(identities(&host), [NVIDIA_RENDER]);
    let state = rig.state();
    assert_eq!((state.shown, state.failed_checks, state.failed_script.as_str()), (Shown::Microsoft, 1, ""));

    let rig = rig.keeps_running();
    answer(&rig, &SWITCH_THAT_WORKS);
    let host = RecordingHost::default();
    assert_eq!(rig.boot(&host), (Ok(()), String::new()));
    assert_eq!(host.said()[..3], ["start gpu", STOP_BY_CHOICE, "start gpu"]);
    assert_eq!(identities(&host), [MICROSOFT_RENDER, NVIDIA_RENDER]);
    assert_eq!(rig.state(), IdentityState { shown: Shown::Maker, ..IdentityState::default() });
}

#[test]
fn a_guest_with_no_gpu_on_nvidias_number_fails_two_starts_and_then_starts_on_microsofts_for_good() {
    let scratch = Scratch::new();
    let rig = Rig::new(&scratch, &failing_switch());
    for _ in 0..2 {
        answer(&rig, &failing_switch());
        let host = RecordingHost::default();
        assert!(rig.boot(&host).0.is_err());
        assert_eq!(identities(&host), [MICROSOFT_RENDER, NVIDIA_RENDER]);
    }
    let stuck = rig.state();
    assert!(stuck.out_of_tries() && stuck.fell_back() && !stuck.failed_script.is_empty());

    let rig = rig.keeps_running();
    for _ in 0..3 {
        let before = rig.asked().len();
        // Were the package staged again, this guest would take it and the start would move.
        answer(&rig, &SWITCH_THAT_WORKS[..2]);
        let host = RecordingHost::default();
        assert_eq!(rig.boot(&host).0, Ok(()));
        assert_eq!(identities(&host), [MICROSOFT_RENDER], "one VM, on the number that works");
        assert!(!host.said().contains(&STOP_BY_CHOICE.to_owned()));
        assert!(!rig.asked()[before..].iter().any(|script| script.ends_with("make the package")));
        assert_eq!(rig.state(), stuck);
    }
}
