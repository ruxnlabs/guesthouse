//! Installing and starting an Ubuntu guest. If the host can't honestly offer its driver, the guest
//! boots without the GPU and is told why.

use super::amd_start::{Waited, stop_for_venus, wait_for_guest};
use super::{KEY_POLL, Task, plan_for, start_if_there_is_room};
use crate::disk_image::disk_size_gib;
use crate::disk_image::format::DiskFormat;
use crate::failure::{Failure, Result};
use crate::gpu_maker::GpuMaker;
use crate::iso::kernel_package;
use crate::jailing::choose;
use crate::library::make_disk;
use crate::linux::amd::{AmdCard, AmdMode, amd_mode};
use crate::linux::amd_image::amd_setup_image;
use crate::linux::card::ForwardedCard;
use crate::linux::driver_host::LoaderHost;
use crate::linux::driver_image::{Outcome, prepare};
use crate::linux::gpu_choice::{LinuxGpu, RunsOn, linux_gpu};
use crate::linux::gpu_off::{
    GUEST_NO_CARD, GUEST_NO_DEVICE, GUEST_NO_GL, GUEST_NO_IMAGE, GUEST_NO_NATIVE_GPU, GUEST_TURNED_OFF,
    GpuOff,
};
use crate::linux::layout::ALLOW_LIST;
use crate::linux::seed::make_seed;
use crate::linux::{exec_agent, guest_sources, sensor_daemon};
use crate::network::{Protocol, port_taken};
use crate::start_checks::start_problems;
use crate::vm_args::{AmdBoot, Boot, INSTALL_LOG, UbuntuBoot, UbuntuInstall, VmPlan, ssh_port};
use crate::vmm_backend::{find_native_vmm_binaries, runs_native};
#[cfg(test)]
use guesthouse_serial_words_core::linux_host::INSTALL_FINISHED;
use guesthouse_serial_words_core::linux_host::installed;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// How long the installer is given, the steps said and every sentence, as the Linux host has them in
/// every host's `guesthouse_install_steps_core`.
use guesthouse_install_steps_core::linux_host::ubuntu_guest::{self as steps, INSTALL_HOURS};
use guesthouse_install_steps_core::linux_host::{NOT_IN_FOLDER, disc_missing};
const REASON_FILE: &str = "gpu-off-reason";
const VIRGL_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const VIRGL_PROBE_STDERR_CAP: usize = 4096;
const NO_CARD_DETAIL: &str = "The NVIDIA driver doesn't list the card setup chose, so it has no device file to open. \
                              Run Setup Again from the menu if the card has changed.";

fn isoinfo_files(iso: &str) -> Result<String> {
    let listing = Command::new("isoinfo").args(["-R", "-f", "-i", iso]).output()?;
    Ok(String::from_utf8_lossy(&listing.stdout).into_owned())
}

fn extract(iso: &str, name: &str, to: &Path) -> Result<()> {
    let data = Command::new("isoinfo").args(["-R", "-i", iso, "-x", name]).output()?.stdout;
    if data.is_empty() {
        return Err(Failure(steps::not_a_server_disc(iso, name)));
    }
    fs::write(to, data)?;
    Ok(())
}

/// Takes a new machine from its ISO to its first boot. Each run starts again from nothing.
pub fn install(task: &mut Task) -> Result<()> {
    let context = task.context;
    if !task.machine.owns_files(context) {
        return Err(Failure::new(NOT_IN_FOLDER));
    }
    crate::native_limits::check_install(context, &task.machine)?;
    super::slot_cleanup::clear_leftover_helpers(context);
    let mut found = start_problems(context, &task.machine)?;
    found.retain(|problem| !problem.contains("is missing"));
    if !Path::new(&task.machine.iso).exists() {
        found.push(disc_missing(&task.machine.iso));
    }
    if let Some(problem) = found.into_iter().next() {
        return Err(Failure(problem));
    }
    // The live system needs room of its own even if the installed guest will be small.
    let tight = if runs_native(&task.machine) {
        let previous = task.ram_this_run.replace(UbuntuInstall::RAM_GIB);
        let room = super::room::check_without_gpu(task);
        task.ram_this_run = previous;
        room?
    } else {
        super::room::check_without_gpu(task)?
    };
    if let Some(note) = &tight {
        task.error = [task.error.as_str(), note.as_str()].join(" ").trim().to_owned();
    }
    let ran = (|| -> Result<()> {
        task.step(steps::PREPARING);
        super::recipe::reset(task);
        // A new install is a new guest, with host keys of its own.
        task.machine.forget_guest_host_key(context);
        super::copy_identity::forget(context, &task.machine);
        let iso = task.machine.iso.clone();
        let listing = isoinfo_files(&iso)?;
        let package = listing.lines().find_map(kernel_package).map(str::to_owned);
        let package = package.ok_or_else(|| Failure(steps::no_generic_kernel(&iso)))?;
        let seed = make_seed(context, &task.machine, &package)?;
        let boot = task.machine.folder(context).join("boot");
        fs::create_dir_all(&boot)?;
        let (kernel, initrd) = (boot.join("vmlinuz"), boot.join("initrd"));
        extract(&iso, "/casper/vmlinuz", &kernel)?;
        extract(&iso, "/casper/initrd", &initrd)?;
        let size = disk_size_gib(&task.machine.disk, DiskFormat::of_main(&task.machine))?.ceil() as u32;
        make_disk(context, &task.machine, size)?;
        task.step("Installing Ubuntu");
        let install = UbuntuInstall { iso, seed, kernel, initrd };
        let plan = plan_for(context, &task.machine, Boot::UbuntuInstall(install));
        task.host.start(&plan, &task.machine)?;
        wait_for_poweroff(task)?;
        let serial = fs::read(task.run_file(INSTALL_LOG)).unwrap_or_default();
        if !installed(&serial) {
            return Err(Failure(format!(
                "The install failed. See the end of {}",
                task.run_file(INSTALL_LOG).display()
            )));
        }
        let _ = fs::remove_dir_all(boot);
        fs::write(task.machine.network_by_name_marker(context), "")?;
        note_installed(task)?;
        crate::throwaway::installed(task.context, &task.machine)?;
        Ok(())
    })();
    if let Err(Failure(why)) = ran {
        let combined = match &tight {
            Some(note) if !why.contains(note.as_str()) => format!("{why} {note}"),
            _ => why,
        };
        return Err(Failure(combined));
    }
    // `start_if_there_is_room` checks free RAM afresh for the installed boot; avoid duplicating the
    // install-time note if it is still the only message in `task.error`.
    if tight.as_deref() == Some(task.error.as_str()) {
        task.error.clear();
    }
    start_if_there_is_room(task, "Ubuntu")?;
    // Last, and after all of it has succeeded: what a recipe's steps do can't undo the install.
    super::recipe::after_install(task);
    Ok(())
}

/// Its other settings can have been changed while Ubuntu was installed.
fn note_installed(task: &mut Task) -> Result<()> {
    task.machine.change(task.context, |machine| {
        machine.installing = false;
        machine.iso.clear();
        Ok(())
    })
}

pub(super) fn wait_for_poweroff(task: &Task) -> Result<()> {
    let end = task.now() + Duration::from_secs(INSTALL_HOURS * 3600);
    while task.pid().is_some() {
        if task.now() >= end {
            return Err(Failure(steps::not_finished()));
        }
        task.sleep(KEY_POLL);
    }
    // One that is not whole on the disk is no install, whatever its log says.
    if runs_native(&task.machine) {
        crate::stopped::ubuntu_powered_off(task.context, &task.machine)
    } else {
        crate::stopped::saved(task.context, &task.machine)
    }
}

/// A boot with no GPU, whose reason reaches the guest.
pub(super) fn refused(task: &Task, off: &GpuOff) -> Result<UbuntuBoot> {
    let reason_file = task.run_file(REASON_FILE);
    task.context.make_run_folder(None)?;
    fs::write(&reason_file, off.guest_text())?;
    Ok(UbuntuBoot::NoGpu { reason_file })
}

/// The GPU if the host can offer it, for Ubuntu and for a Linux the user installed alike.
pub(super) fn gpu_boot(task: &mut Task) -> Result<UbuntuBoot> {
    let context = task.context;
    let native = find_native_vmm_binaries(&context.paths);
    let runs_on = match runs_native(&task.machine) {
        true => RunsOn::Native(native.as_ref()),
        false => RunsOn::Qemu(&context.paths.qemu),
    };
    let offered = match linux_gpu(context, &task.machine, runs_on) {
        LinuxGpu::Off { why, .. } if why.for_guest == GUEST_TURNED_OFF => return refused(task, &why),
        LinuxGpu::Off { why, .. } => Err(why),
        LinuxGpu::Render { maker, card, worker } => {
            amd_boot(task, maker, card, worker.as_deref()).map(UbuntuBoot::Amd)
        }
        LinuxGpu::Nvidia(card) => nvidia_boot(task, card),
    };
    offered.or_else(|mut off| {
        if runs_native(&task.machine) && task.machine.kind == crate::machine::Kind::Linux {
            if matches!(off.for_guest, GUEST_NO_DEVICE | GUEST_NO_GL) {
                off.for_guest = GUEST_NO_NATIVE_GPU;
            }
            off.detail = crate::native_limits::strip_qemu_hint(&off.detail);
        }
        task.error = format!("Starting without the GPU: {}", off.detail);
        refused(task, &off)
    })
}

fn nvidia_boot(task: &mut Task, card: Option<ForwardedCard>) -> std::result::Result<UbuntuBoot, GpuOff> {
    let context = task.context;
    let sources = guest_sources(context);
    task.step("Getting the driver image ready");
    let store = &context.paths.store;
    let tree = env_folder("NVIDIA_SOURCE").unwrap_or_else(|| store.join("src/open-gpu-kernel-modules"));
    let host = LoaderHost::of_this_pc(context.driver_version_file.clone());
    let agent = exec_agent::program(context);
    match or_refused(prepare(&host, &sources, &tree, &store.join("linux-driver"), agent.as_deref())) {
        Outcome::Refused(off) => Err(off),
        Outcome::Ready { image, warning } => {
            let card = card.ok_or_else(|| GpuOff::new(GUEST_NO_CARD, NO_CARD_DETAIL))?;
            task.error = warning.unwrap_or_default();
            // It's fine if the sensors aren't there: the device goes on without them, and logs why.
            let (allow_list, sensor_daemon) = (sources.join(ALLOW_LIST), sensor_daemon(context));
            Ok(UbuntuBoot::WithGpu { image, allow_list, sensor_daemon, card })
        }
    }
}

/// The AMD card chosen for the machine, or the Intel card on xe, on native context unless the guest
/// said that failed. A Linux the user installed gets the scripts it sets itself up from.
fn amd_boot(
    task: &Task,
    maker: GpuMaker,
    card: AmdCard,
    native_worker: Option<&Path>,
) -> std::result::Result<AmdBoot, GpuOff> {
    let context = task.context;
    let mode = amd_mode(context, &task.machine);
    if let Some(worker_bin) = native_worker
        && let Some(off) = native_virgl_probe(context, worker_bin, maker, &card, mode)
    {
        return Err(off);
    }
    let setup_image = match task.machine.own_linux_gpu() {
        true => Some(setup_image(context).map_err(|failure| {
            GpuOff::new(GUEST_NO_IMAGE, format!("The setup image could not be made: {}", failure.0))
        })?),
        false => None,
    };
    Ok(AmdBoot { maker, card, mode, setup_image })
}

enum ProbeOutcome {
    Exited(ExitStatus, String),
    TimedOut,
}

fn run_virgl_probe(
    worker_bin: &Path,
    args: &[String],
    env: &[(String, String)],
    timeout: Duration,
) -> io::Result<ProbeOutcome> {
    let mut command = Command::new(worker_bin);
    command
        .env_clear()
        .args(args)
        .envs(env.iter().map(|(key, value)| (key, value)))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let _ = rustix::fs::fcntl_setfl(&stderr, rustix::fs::OFlags::NONBLOCK);
    let deadline = Instant::now() + timeout;
    let mut captured = Vec::new();
    let mut buf = [0u8; 512];
    let mut eof = false;
    loop {
        // Check exit before draining so bytes flushed before exit are captured without waiting
        // on any grandchild that may still hold stderr open.
        let status = child.try_wait()?;
        if !eof {
            loop {
                match stderr.read(&mut buf) {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(n) => {
                        let room = VIRGL_PROBE_STDERR_CAP.saturating_sub(captured.len());
                        captured.extend_from_slice(&buf[..n.min(room)]);
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        eof = true;
                        break;
                    }
                }
            }
        }
        if let Some(exit) = status {
            return Ok(ProbeOutcome::Exited(exit, String::from_utf8_lossy(&captured).into_owned()));
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(ProbeOutcome::TimedOut);
        };
        let slice = remaining.min(Duration::from_millis(50));
        if !eof {
            if let Ok(ts) = rustix::event::Timespec::try_from(slice) {
                let _ = rustix::event::poll(
                    &mut [rustix::event::PollFd::new(&stderr, rustix::event::PollFlags::IN)],
                    Some(&ts),
                );
            }
        } else {
            std::thread::sleep(slice);
        }
    }
}

fn native_virgl_probe(
    context: &crate::context::Context,
    worker_bin: &Path,
    maker: GpuMaker,
    card: &AmdCard,
    mode: AmdMode,
) -> Option<GpuOff> {
    let args = vec![
        "--probe".to_owned(),
        // As the worker itself is started. Without it, it takes an app that is a container's first process for
        // one that has gone.
        "--detached".to_owned(),
        "--render-node".to_owned(),
        card.render_node.display().to_string(),
        "--mode".to_owned(),
        mode.word().to_owned(),
    ];
    let env = crate::native_vmm::virgl_worker_env(&context.paths.qemu, worker_bin, maker, mode, None);
    match run_virgl_probe(worker_bin, &args, &env, VIRGL_PROBE_TIMEOUT) {
        Ok(ProbeOutcome::Exited(status, _)) if status.success() => None,
        Ok(ProbeOutcome::Exited(status, stderr)) => {
            let reason = stderr
                .lines()
                .rev()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(|line| line.strip_prefix("guesthouse-virgl-worker:").map_or(line, str::trim));
            let detail = match reason {
                Some(reason) => format!(
                    "guesthouse-virgl-worker cannot offer {} GPU on {}: {reason}",
                    mode.word(),
                    card.render_node.display()
                ),
                None => format!(
                    "guesthouse-virgl-worker cannot offer {} GPU on {} ({status}).",
                    mode.word(),
                    card.render_node.display()
                ),
            };
            Some(GpuOff::new(GUEST_NO_GL, detail))
        }
        Ok(ProbeOutcome::TimedOut) => Some(GpuOff::new(
            GUEST_NO_GL,
            format!(
                "guesthouse-virgl-worker did not finish its {} GPU check on {} in time.",
                mode.word(),
                card.render_node.display()
            ),
        )),
        Err(error) => Some(GpuOff::new(
            GUEST_NO_GL,
            format!("guesthouse-virgl-worker could not run its GPU check: {error}"),
        )),
    }
}

fn setup_image(context: &crate::context::Context) -> Result<PathBuf> {
    let folder = context.paths.store.join("linux-driver");
    fs::create_dir_all(&folder)?;
    amd_setup_image(&guest_sources(context), exec_agent::program(context).as_deref(), &folder)
}

/// Anything that goes wrong making the image is a reason to lose the GPU, and never the VM.
fn or_refused(prepared: Result<Outcome>) -> Outcome {
    prepared.unwrap_or_else(|failure| {
        let detail = format!("The driver image could not be made: {}", failure.0);
        Outcome::Refused(GpuOff::new(GUEST_NO_IMAGE, detail))
    })
}

fn env_folder(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from)
}

/// Boots it, with the GPU if that can be offered. The guest does the rest on its own.
pub fn start(task: &mut Task) -> Result<()> {
    if let Some(problem) = start_problems(task.context, &task.machine)?.into_iter().next() {
        return Err(Failure(problem));
    }
    // QEMU's own message wouldn't say what to do about it.
    let port = ssh_port(task.context.slot);
    if port_taken(Protocol::Tcp, port) {
        return Err(Failure(format!(
            "Port {port} on this PC is in use by another program, and Ubuntu's SSH needs it. Set SSH_PORT to another one."
        )));
    }
    if crate::auto_snapshot::can_take(&task.machine) {
        // A retry with Venus is part of the same start. Keep a single snapshot from before either boot.
        crate::auto_snapshot::around_start(task, boot)?;
    } else {
        boot(task)?;
    }
    super::copy_identity::renew_if_owed(task);
    Ok(())
}

fn boot(task: &mut Task) -> Result<()> {
    let plan = start_vm(task)?;
    // On an AMD card the guest may have Mesa to build, and if native context fails it goes to Venus.
    if let Waited::OnVenusNext(reason) = wait_for_guest(task, &plan) {
        stop_for_venus(task, &reason)?;
        let plan = start_vm(task)?;
        wait_for_guest(task, &plan);
    }
    Ok(())
}

fn start_vm(task: &mut Task) -> Result<VmPlan> {
    let boot = gpu_boot(task)?;
    let plan = jailed(task, plan_for(task.context, &task.machine, Boot::Ubuntu(boot)))?;
    task.step("Starting the VM");
    task.host.start(&plan, &task.machine)?;
    Ok(plan)
}

/// A guest with a GPU gets its jail chosen here, as every machine's QEMU is jailed: a PC that can't
/// jail it refuses the start, unless the machine may start without a jail. One with none gets its
/// jail chosen as it starts.
pub(super) fn jailed(task: &mut Task, plan: VmPlan) -> Result<VmPlan> {
    if !plan.has_forwarded_gpu() && !plan.has_amd_gpu() {
        return Ok(plan);
    }
    let probe = if runs_native(&task.machine) {
        VmPlan { qemu: PathBuf::new(), sound: None, ..plan.clone() }
    } else {
        plan.clone()
    };
    let choice = choose(task.context, &task.machine, &plan, &(task.context.jail_offer)(&probe))?;
    let jail = match choice.qemu {
        // A raw disk is built on nothing, whatever its guest has it begin with.
        Some(jail) if DiskFormat::of_main(&task.machine) == DiskFormat::Raw => Some(jail),
        Some(jail) => Some(plan.with_backing_files(jail)?),
        None => None,
    };
    Ok(VmPlan { jail, jail_note: choice.note, ..plan })
}

#[cfg(test)]
#[path = "ubuntu_install_pins.rs"]
mod install_pins;

#[cfg(all(test, target_arch = "x86_64"))]
#[path = "ubuntu_native_tests.rs"]
mod native_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::{Kind, Machine};
    use crate::testing::{Scratch, scratch_context};
    use crate::vm_host::stand_in::RecordingHost;

    fn ubuntu(context: &crate::context::Context) -> Machine {
        let folder = context.paths.machines.join("ubuntu");
        fs::create_dir_all(&folder).unwrap();
        let disk = folder.join("disk.qcow2");
        fs::write(&disk, "").unwrap();
        let machine = Machine {
            kind: Kind::Linux,
            cores: 2,
            ram_gib: 2,
            ..Machine::new("ubuntu", "Ubuntu", &disk.to_string_lossy(), "")
        };
        machine.save(context).unwrap();
        machine
    }

    fn off_reason(task: &mut Task) -> String {
        let boot = gpu_boot(task).unwrap();
        let UbuntuBoot::NoGpu { reason_file } = boot else { panic!("it should have no GPU") };
        fs::read_to_string(reason_file).unwrap()
    }

    #[test]
    fn only_a_line_of_its_own_counts_as_finished() {
        assert!(installed(b"booting\nnvfwd-install-finished\npowering off\n"));
        assert!(!installed(b"echo nvfwd-install-finished > /dev/ttyS0\n"));
        assert!(!installed(b""));
    }

    #[test]
    fn the_finished_line_is_read_as_today_and_the_answer_file_writes_it() {
        assert_eq!(INSTALL_FINISHED, b"nvfwd-install-finished");
        assert!(installed(b"nvfwd-install-finished"));
        assert!(installed(b"nvfwd-install-finished\r\n"));
        assert!(installed(b"nvfwd-install-finished and more\n"));
        assert!(installed(b"\x1b[0m booting\nnvfwd-install-finished\n"));
        assert!(!installed(b" nvfwd-install-finished\n"));
        assert!(!installed(b"nvfwd-install-finishe\n"));
        assert!(!installed(b"guesthouse-install-finished\n"));
        assert!(!installed(b"booting\rnvfwd-install-finished\n"));
        let template = include_str!("../../../../guest/linux/setup/seed/user-data.template");
        let line = format!("echo {} > /dev/ttyS0", String::from_utf8_lossy(INSTALL_FINISHED));
        assert!(template.contains(&line));
    }

    #[test]
    fn a_setting_changed_while_ubuntu_is_installed_stays() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let vm = Machine { installing: true, iso: "/ubuntu.iso".into(), ..ubuntu(&context) };
        vm.save(&context).unwrap();
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "install", vm);
        let ran = crate::headless::run(
            &context,
            &["set", "ubuntu", "allow-mcp", "on"].map(str::to_owned),
            &mut Vec::new(),
        );
        ran.unwrap();
        note_installed(&mut task).unwrap();
        let file = crate::machine::load(&context, "ubuntu").unwrap();
        assert_eq!((file.installing, file.iso.as_str(), file.allow_mcp), (false, "", true));
        assert_eq!(task.machine, file);
    }

    #[test]
    fn a_machine_with_its_gpu_turned_off_tells_the_guest_why() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let vm = Machine { gpu_preview: false, ..ubuntu(&context) };
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "start", vm);
        assert!(off_reason(&mut task).starts_with(GUEST_TURNED_OFF));
    }

    #[test]
    fn a_qemu_with_no_device_boots_with_no_gpu() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "start", ubuntu(&context));
        assert!(off_reason(&mut task).contains("no nvfwd device"));
    }

    /// A folder where QEMU has the device and bwrap works, whatever this PC has.
    fn qemu_with_the_device(scratch: &Scratch, context: &mut crate::context::Context) {
        context.paths.qemu = scratch.program("qemu/qemu-system-x86_64", "#!/bin/sh\necho 'nvfwd options:'\n");
    }

    #[test]
    fn a_missing_sensor_daemon_is_not_what_turns_the_gpu_off() {
        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        qemu_with_the_device(&scratch, &mut context);
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "start", ubuntu(&context));
        assert!(!off_reason(&mut task).contains("no nvfwd device"));
    }

    #[test]
    fn host_paths_stay_with_the_host() {
        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        qemu_with_the_device(&scratch, &mut context);
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "start", ubuntu(&context));
        let said = off_reason(&mut task);
        assert!(!said.contains('/'), "{said}");
        assert!(task.error.contains("allow.txt"));
    }

    #[test]
    fn a_failure_making_the_image_only_turns_the_gpu_off() {
        let Outcome::Refused(off) =
            or_refused(Err(Failure::new("/home/me/store: gcc found no such header.")))
        else {
            panic!("it should have been refused")
        };
        assert!(off.detail.contains("gcc found no such header"));
        assert!(!off.guest_text().contains("gcc") && !off.guest_text().contains("/home"));
    }

    #[test]
    fn a_port_in_use_is_named_before_qemu_can_fail_on_it() {
        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        context.cpus = crate::host::stand_in::fake_cpus(&scratch, "cpus", &[32768; 8]);
        context.meminfo =
            scratch.write("meminfo", "MemTotal:       100000000 kB\nMemAvailable:   100000000 kB\n");
        let listener = std::net::TcpListener::bind(("127.0.0.1", ssh_port(context.slot)));
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "start", ubuntu(&context));
        let found = start(&mut task);
        // Whoever holds the port, this test or another program, the words are the same. Another
        // program can let go of it first, as a second run of these tests does, and then it can start.
        if listener.is_ok() || found.is_err() {
            assert!(found.unwrap_err().0.contains("Set SSH_PORT"));
        }
    }

    fn with_the_gpu(task: &Task) -> VmPlan {
        let boot = UbuntuBoot::WithGpu {
            image: "/store/driver.iso".into(),
            allow_list: "/p/allow.txt".into(),
            sensor_daemon: "/p/nvfwd-sensord".into(),
            card: ForwardedCard { pci: "0000:02:00.0".into(), minor: 0, render_node: None, memory_mib: None },
        };
        plan_for(task.context, &task.machine, Boot::Ubuntu(boot))
    }

    fn a_kernel_with_landlock(_: &VmPlan) -> crate::jailing::Offer {
        crate::jailing::Offer {
            support: guesthouse_jail::Support { landlock_abi: 10, seccomp: true },
            ..crate::jailing::Offer::nothing()
        }
    }

    #[test]
    fn the_gpu_goes_to_a_jailed_qemu() {
        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        context.jail_offer = a_kernel_with_landlock;
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "start", ubuntu(&context));
        let wanted = with_the_gpu(&task);
        let plan = jailed(&mut task, wanted).unwrap();
        assert!(plan.has_forwarded_gpu());
        let jail = plan.jail.as_ref().unwrap();
        assert!(!jail.namespaces && jail.launcher.ends_with("guesthouse-jail"));
        assert!(plan.jail_note.starts_with("Jailed, without namespaces"), "{}", plan.jail_note);
        assert_eq!(task.error, "");
    }

    #[test]
    fn a_pc_that_cant_jail_qemu_refuses_the_start_unless_allowed() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "start", ubuntu(&context));
        let wanted = with_the_gpu(&task);
        let refused = jailed(&mut task, wanted).unwrap_err();
        assert!(refused.0.contains("Landlock") && refused.0.contains("Start without a jail"), "{refused}");
        let allowed = Machine { start_without_jail: true, ..ubuntu(&context) };
        let mut task = Task::new(&context, &host, "start", allowed);
        let wanted = with_the_gpu(&task);
        let plan = jailed(&mut task, wanted).unwrap();
        assert!(plan.has_forwarded_gpu() && plan.jail.is_none());
        assert!(plan.jail_note.starts_with("Not jailed: "), "{}", plan.jail_note);
    }

    #[test]
    fn a_guest_with_no_gpu_needs_no_jail() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "start", ubuntu(&context));
        let boot = Boot::Ubuntu(UbuntuBoot::NoGpu { reason_file: "/r/reason".into() });
        let wanted = plan_for(&context, &task.machine, boot.clone());
        let plan = jailed(&mut task, wanted).unwrap();
        assert_eq!((plan.boot, plan.jail, plan.jail_note), (boot, None, String::new()));
    }

    #[test]
    fn an_iso_with_no_kernel_says_it_is_not_the_server_iso() {
        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        context.cpus = crate::host::stand_in::fake_cpus(&scratch, "cpus", &[32768; 8]);
        context.meminfo =
            scratch.write("meminfo", "MemTotal:       100000000 kB\nMemAvailable:   100000000 kB\n");
        let iso = crate::iso::stand_in::make_iso(&scratch, "other", &[("boot/grub.cfg", b"linux")]);
        let vm = Machine { installing: true, iso, ..ubuntu(&context) };
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "install", vm);
        assert!(install(&mut task).unwrap_err().0.contains("not an Ubuntu server ISO"));
    }

    #[test]
    fn an_ubuntu_install_keeps_the_tight_ram_note_when_memory_is_low() {
        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        context.ram_limit = None;
        context.cpus = crate::host::stand_in::fake_cpus(&scratch, "cpus", &[32768; 8]);
        // 2 GiB machine with 2 GiB free (< 2 + 1 GiB) -> PlainRoom::Tight.
        context.meminfo =
            scratch.write("meminfo", "MemTotal: 16777216 kB\nMemAvailable: 2097152 kB\nSwapFree: 0 kB\n");
        let iso = crate::iso::stand_in::make_iso(&scratch, "other", &[("boot/grub.cfg", b"linux")]);
        let vm = Machine { installing: true, iso, ..ubuntu(&context) };
        vm.save(&context).unwrap();
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "install", vm.clone());
        let err = install(&mut task).unwrap_err().0;
        assert!(
            task.error.contains("It has 2 GiB of RAM") && task.error.contains("free as it started"),
            "{}",
            task.error
        );
        assert!(err.contains("It has 2 GiB of RAM") && err.contains("free as it started"), "{err}");
        let recorded = crate::tasks::read_task(&context, None);
        assert_eq!(recorded.error, task.error);

        let via_runner = super::super::run_task(&context, &host, "install", &vm.id, &[]).unwrap_err().0;
        assert!(
            via_runner.contains("It has 2 GiB of RAM") && via_runner.contains("free as it started"),
            "{via_runner}"
        );
        let final_record = crate::tasks::read_task(&context, None);
        assert_eq!(final_record.error, via_runner);
    }

    #[test]
    fn a_native_amd_worker_that_fails_its_probe_starts_without_the_gpu_and_says_why() {
        use crate::linux::amd::stand_in::fake_render_node;
        use crate::vmm_backend::{VIRGL_WORKER_BINARY, VmmBackend};

        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        context.drm_class = scratch.path("drm");
        fake_render_node(&scratch, 128, "0000:7c:00.0", "0x1002", 0x13c0);
        crate::testing::with_native_backend(&scratch, &context);

        let bundled_lib = context.paths.binaries.join("lib");
        fs::create_dir_all(&bundled_lib).unwrap();
        fs::write(bundled_lib.join("libvirglrenderer.so.1"), b"").unwrap();

        let record = scratch.path("probe-args.txt");
        let virgl = context.paths.binaries.join(VIRGL_WORKER_BINARY);
        let script = format!(
            "#!/bin/sh\nprintf 'ARGS:%s\\nLD:%s\\nRS:%s\\n' \"$*\" \"$LD_LIBRARY_PATH\" \"$RENDER_SERVER_EXEC_PATH\" > '{}'\n\
             echo 'guesthouse-virgl-worker: Native requires libvirglrenderer.so.1: missing' >&2\nexit 2\n",
            record.display()
        );
        let fake_virgl = scratch.program("native/guesthouse-virgl-worker", &script);
        fs::rename(fake_virgl, &virgl).unwrap();

        let vm =
            Machine { vmm_backend: VmmBackend::Native, amd_gpu: "0000:7c:00.0".into(), ..ubuntu(&context) };
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "start", vm.clone());
        let boot = gpu_boot(&mut task).unwrap();
        let UbuntuBoot::NoGpu { reason_file } = boot else {
            panic!("expected NoGpu when worker probe fails, got: {boot:?}");
        };
        assert!(task.error.contains("libvirglrenderer.so.1"), "{}", task.error);
        let guest_reason = fs::read_to_string(&reason_file).unwrap();
        assert!(guest_reason.starts_with(GUEST_NO_NATIVE_GPU), "{guest_reason}");
        assert!(!guest_reason.contains('/'), "{guest_reason}");

        let recorded = fs::read_to_string(&record).unwrap();
        assert!(recorded.contains("--probe"), "{recorded}");
        assert!(recorded.contains("--mode native"), "{recorded}");
        assert!(recorded.contains("--render-node /dev/dri/renderD128"), "{recorded}");
        assert!(!recorded.contains("--sock") && !recorded.contains("--frame-sock"), "{recorded}");
        assert!(recorded.contains(&format!("LD:{}", bundled_lib.display())), "{recorded}");

        // In Venus mode the probe asks for venus with RENDER_SERVER_EXEC_PATH and succeeds on exit 0.
        crate::linux::amd::fall_back(&context, &vm, "native failed").unwrap();
        let ok_script = format!(
            "#!/bin/sh\nprintf 'ARGS:%s\\nRS:%s\\n' \"$*\" \"$RENDER_SERVER_EXEC_PATH\" > '{}'\nexit 0\n",
            record.display()
        );
        let ok_virgl = scratch.program("native/guesthouse-virgl-worker-ok", &ok_script);
        fs::rename(ok_virgl, &virgl).unwrap();
        let mut task = Task::new(&context, &host, "start", vm);
        let boot = gpu_boot(&mut task).unwrap();
        let UbuntuBoot::Amd(amd) = boot else { panic!("expected Venus AmdBoot, got: {boot:?}") };
        assert_eq!(amd.mode, crate::linux::amd::AmdMode::Venus);
        let recorded = fs::read_to_string(&record).unwrap();
        assert!(recorded.contains("--probe") && recorded.contains("--mode venus"), "{recorded}");
        assert!(recorded.contains("/virgl_render_server"), "{recorded}");
    }

    #[test]
    fn a_hanging_virgl_worker_probe_times_out_promptly() {
        let scratch = Scratch::new();
        let hanging = scratch.program("hanging-virgl", "#!/bin/sh\nexec sleep 30\n");
        let started = Instant::now();
        let outcome =
            run_virgl_probe(&hanging, &["--probe".to_owned()], &[], Duration::from_millis(150)).unwrap();
        assert!(matches!(outcome, ProbeOutcome::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(3), "elapsed: {:?}", started.elapsed());
    }
}
