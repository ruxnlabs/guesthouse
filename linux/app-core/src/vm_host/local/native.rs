// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Starting and ending the native VMM and what runs beside it.

use super::*;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;

fn helper_last_words(log_file: &Path) -> Option<String> {
    capped_log::settled(log_file);
    let bytes = fs::read(log_file).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let line = text.lines().rev().map(str::trim).find(|line| !line.is_empty())?;
    let cut = line.char_indices().rev().nth(LAST_WORDS_BYTES - 1).map_or(0, |(at, _)| at);
    let clean: String = line[cut..].chars().filter(|ch| !ch.is_control()).collect();
    (!clean.is_empty()).then_some(clean)
}

impl LocalHost<'_> {
    /// Terminates any managed `guesthouse-bus-helper` (including legacy `guesthouse-kosm-helper`), GPU
    /// worker, or native `swtpm` processes still running for this slot using verified
    /// `(pid, start_time)` pidfds, signalling a process group only when the helper is proven to lead
    /// it, and escalating from `SIGTERM` to `SIGKILL`.
    pub(super) fn end_bus_helpers(&self) {
        let helpers = bus_helper_processes(self.context, None);
        if helpers.is_empty() {
            return;
        }
        let stopped = stop_verified_processes(
            self.context,
            &helpers,
            Duration::from_secs(AFTER_SIGTERM_SECONDS),
            Duration::from_secs(AFTER_SIGKILL_SECONDS),
            POLL,
        );
        if stopped && bus_helper_processes(self.context, None).is_empty() {
            self.clear_native_notes();
        }
    }

    pub(super) fn clear_native_notes(&self) {
        let notes = self.context.notes_folder(None);
        for name in STALE_NATIVE_NOTES {
            let _ = fs::remove_file(notes.join(name));
        }
    }

    fn note_native_pid(&self, file_name: &str, pid: u32) -> Result<Option<u64>> {
        let started = read_child_start_time(self.context, pid);
        if let Some(started) = started {
            let notes = self.context.notes_folder(None);
            crate::context::make_private_folder(&notes)?;
            write_private_file(&notes.join(file_name), format!("{pid} {started}\n").as_bytes())?;
        }
        Ok(started)
    }

    /// Spawns a single companion helper or GPU worker process with a cleared environment,
    /// allow-listed per-worker env vars, optional private `0o700` cache dir, capped symlink-safe
    /// log, and waits until the helper is ready to take the VMM.
    fn spawn_native_helper(&self, spec: &NativeHelperSpec, jail_off: bool) -> Result<(Child, Option<u64>)> {
        let _ = fs::remove_file(&spec.socket);
        if let Some(ref cache_dir) = spec.cache_dir {
            ensure_private_dir(cache_dir)?;
        }
        let log = capped_log::start(self.context, &spec.log_file, capped_log::OUTPUT_MOST_BYTES)?;
        let mut command = Command::new(&spec.program);
        command.env_clear();
        command.args(&spec.args);
        if spec.kind == NativeHelperKind::Audio {
            for var in AUDIO_HELPER_ENV_ALLOWLIST {
                if let Some(value) = std::env::var_os(var).filter(|v| !v.is_empty()) {
                    command.env(var, value);
                }
            }
        }
        command.envs(spec.env.iter().map(|(key, value)| (key, value)));
        if jail_off {
            command.env("GUESTHOUSE_JAIL", "off");
        }
        // Helpers and `virgl-worker` bind sockets before entering their jail and initializing.
        // Give them a private readiness channel on stdin separate from logs and the VMM socket.
        let ready = if spec.kind == NativeHelperKind::Nvfwd {
            command.stdin(Stdio::null());
            None
        } else {
            let (read, write) = UnixStream::pair()?;
            read.set_read_timeout(Some(spec.ready_within()))?;
            command.env("GUESTHOUSE_READY_ON_STDIN", "1").stdin(Stdio::from(OwnedFd::from(write)));
            Some(read)
        };
        let mut cut_file: Option<(std::os::fd::OwnedFd, std::os::fd::RawFd)> = None;
        if spec.kind == NativeHelperKind::Net
            && let Some(fd) = spec
                .args
                .windows(2)
                .find(|pair| pair[0] == "--cut-fd")
                .and_then(|pair| pair[1].parse::<std::os::fd::RawFd>().ok())
        {
            use std::os::unix::fs::OpenOptionsExt;

            let notes = self.context.notes_folder(None);
            crate::context::make_private_folder(&notes)?;
            let path = notes.join(guesthouse_jail::launch::CUT_FILE);
            let _ = fs::remove_file(&path);
            let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC;
            let file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(flags.bits() as i32)
                .open(&path)?;
            let kept = rustix::io::fcntl_dupfd_cloexec(&file, guesthouse_daemon::handover::KEPT_ABOVE)
                .map_err(std::io::Error::from)?;
            cut_file = Some((kept, fd));
        }
        if let Some((ref file, fd)) = cut_file {
            leave_open_at(&mut command, &[(file, fd)]);
        }
        let mut child = detached(&mut command)
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log))
            .spawn()
            .map_err(|error| not_run(&spec.program.display().to_string(), &error))?;
        drop(command);
        // Record before waiting for the socket so Force Off can still find and end the helper
        // while it is initializing (e.g. `guesthouse-share` opening a folder or `virgl-worker`).
        let started = match self.note_native_pid(spec.kind.pid_file_name(), child.id()) {
            Ok(started) => started,
            Err(err) => {
                self.end_qemu(&mut child);
                return Err(err);
            }
        };
        let clock = &self.context.clock;
        let end = clock.now() + spec.ready_within();
        if let Some(mut ready) = ready {
            let mut byte = [0];
            let got = ready.read_exact(&mut byte);
            if !matches!(&got, Ok(()) if byte == *b"\n") {
                if matches!(&got, Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof) {
                    // Let a failing helper finish exiting without reaping its zombie before
                    // `end_qemu` cleans up any child process group it may have spawned.
                    let settle_end = std::time::Instant::now() + Duration::from_millis(500);
                    while std::time::Instant::now() < settle_end {
                        let stat = fs::read_to_string(format!("/proc/{}/stat", child.id())).ok();
                        if crate::process_stat::has_ended(stat.as_deref()) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
                self.end_qemu(&mut child);
                let timed_out = matches!(
                    &got,
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        )
                );
                let message = match helper_last_words(&spec.log_file) {
                    Some(reason) if timed_out => format!(
                        "The VM did not start: {} did not report readiness in time: {reason}",
                        spec.kind.display_name()
                    ),
                    Some(reason) => {
                        format!("The VM did not start: {} exited early: {reason}", spec.kind.display_name())
                    }
                    None => format!(
                        "The VM did not start: {} exited early or did not report readiness in time.",
                        spec.kind.display_name()
                    ),
                };
                return Err(Failure(message));
            }
        }
        loop {
            if let Some(status) = child.try_wait()? {
                let message = match helper_last_words(&spec.log_file) {
                    Some(reason) => format!(
                        "The VM did not start: {} exited early ({status}): {reason}",
                        spec.kind.display_name()
                    ),
                    None => {
                        format!("The VM did not start: {} exited early ({status}).", spec.kind.display_name())
                    }
                };
                return Err(Failure(message));
            }
            if spec.socket.exists() {
                break;
            }
            if clock.now() >= end {
                self.end_qemu(&mut child);
                return Err(Failure(format!(
                    "The VM did not start: {} did not create {}.",
                    spec.kind.display_name(),
                    spec.socket.display()
                )));
            }
            clock.sleep(POLL);
        }
        Ok((child, started))
    }

    /// Spawns the native run's virtual TPM (`swtpm`), confined via `swtpm-jail` or
    /// `guesthouse-jail --tpm` when sandboxing is required, returning a tracked `Child` so early
    /// helper or VMM failures cleanly terminate it.
    fn spawn_native_tpm(&self, spec: &NativeTpmSpec, jail_off: bool) -> Result<Child> {
        if let Some(sock_dir) = spec.socket.parent() {
            ensure_private_dir(sock_dir)?;
        }
        if let Some(log_dir) = spec.swtpm_log.parent()
            && Some(log_dir) != spec.socket.parent()
        {
            ensure_private_dir(log_dir)?;
        }
        let _ = fs::remove_file(&spec.socket);
        let _ = fs::remove_file(&spec.swtpm_log);
        crate::snapshots::finish_tpm_swap(&spec.state_dir);
        fs::create_dir_all(&spec.state_dir)?;
        let log = capped_log::start(self.context, &spec.log_file, capped_log::OUTPUT_MOST_BYTES)?;
        let mut command = Command::new(&spec.program);
        command.env_clear();
        command.args(&spec.args);
        if jail_off {
            command.env("GUESTHOUSE_JAIL", "off");
        }
        let mut child = detached(&mut command)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log))
            .spawn()
            .map_err(|error| not_run(&spec.program.display().to_string(), &error))?;
        // Record before waiting for the socket so Force Off can still terminate swtpm mid-start.
        if let Err(err) = self.note_native_pid(BUS_SWTPM_PID_FILE, child.id()) {
            self.end_qemu(&mut child);
            return Err(err);
        }
        let clock = &self.context.clock;
        let end = clock.now() + TPM_READY_WAIT;
        while !spec.socket.exists() {
            if child.try_wait()?.is_some() {
                let rules = missing_rules(self.context);
                if rules.is_empty() {
                    return Err(Failure::new("The virtual TPM did not start."));
                }
                let fix = swtpm_profile::fix(self.context, &rules);
                return Err(Failure::new(format!(
                    "The virtual TPM did not start, as AppArmor keeps swtpm from writing its files. {fix}"
                )));
            }
            if clock.now() >= end {
                self.end_qemu(&mut child);
                return Err(Failure::new("The virtual TPM did not create its control socket."));
            }
            clock.sleep(POLL);
        }
        Ok(child)
    }

    /// Starts a VM on the native `guesthouse-vmm` backend, launching companion helpers, optional
    /// jailed `swtpm`, and (for Windows GPU-PV) `guesthouse-daemon` with sealed `Part::Ram` &
    /// `Part::Window` memfd handover across `exec`.
    pub(super) fn start_native(
        &self,
        plan: &VmPlan,
        machine: &Machine,
        binaries: &NativeVmmBinaries,
    ) -> Result<()> {
        if plan.is_gpu() && self.context.second_instance() {
            return Err(Failure::new(SECOND_INSTANCE_REFUSAL));
        }
        // Validate raw disks, raw OVMF firmware, helper availability, and TPM jail up front
        // before stopping anything or touching the run folder.
        let (bwrap_namespaces, direct_namespaces) = match plan.jail.as_ref() {
            Some(jail) => (jail.namespaces, guesthouse_jail::unprivileged_namespaces()),
            None => {
                let offer = (self.context.jail_offer)(plan);
                (offer.namespaces, offer.direct_namespaces)
            }
        };
        let namespace_host = NamespaceHost::detect(bwrap_namespaces, direct_namespaces);
        let initial_plan =
            NativeVmmLaunchPlan::build_with_namespaces(plan, machine, binaries, &namespace_host)?;
        // Before anything is started, so a drive or PCI device that can't be had leaves nothing running.
        let drives = OpenDrives::open(self.context, &plan.drives)?;
        let pci = OpenPciDevices::open(self.context, &plan.pci_devices)?;
        let mut kept = self.throwaway.lock().unwrap_or_else(PoisonError::into_inner);
        let run = ThrowawayRun::kept_or_new(&mut kept, self.context, machine, VmmBackend::Native)?;

        if plan.is_gpu() {
            self.stop(machine, LEFT_OVER_STOP_SECONDS)?;
            if qemu_pid(self.context, None).is_some()
                || !self.daemons().is_empty()
                || memory_taken(self.context, None)
            {
                return Err(Failure::new("The VM did not start: something is still running."));
            }
            self.clear_run_folder(machine)?;
            self.remove_old_shared_files();
        } else {
            let _ = fs::remove_file(self.run_file(BOOTS_FILE));
            self.keep_last_run();
            self.note_machine(machine)?;
            self.end_helpers();
            let _ = fs::remove_file(self.run_file(PASST_PID_FILE));
            // Its last machine's guest said how its own GPU went there, which would be taken for this one's.
            let _ = fs::remove_file(self.run_file(GUEST_SERIAL));
        }

        let run_owner = run_files::capture_run_owner(self.context);

        remove_native_files(plan);
        remove_stale_path(&self.run_file(TPM_SUBDIR));
        self.clear_native_notes();
        run_files::clear_manifest(self.context);

        let native_plan = match run {
            Some(run) => NativeVmmLaunchPlan::build_with_namespaces(
                &run.applied_to(plan)?,
                machine,
                binaries,
                &namespace_host,
            )?,
            None => initial_plan,
        };
        let run_baseline = run_files::snapshot_baseline(plan, &native_plan);
        jailing::write_note(&plan.run_folder, &native_plan.jail_note)?;

        let (memory, mut daemon) = if plan.is_gpu() {
            let ram_bytes = u64::from(machine.ram_gib) * GIB;
            // Native `guesthouse-vmm` has no balloon hot-add; never reserve a live-RAM ceiling beyond `ram_bytes`.
            let memory = (self.context.reserve_memory)(self.context, plan.slot, ram_bytes)?;
            let mut start = DaemonStart::new(self.context, plan.slot, &plan.ram, plan.vram.as_deref())
                .with_vm_name(&machine.name);
            if native_plan.jail_off {
                start = start.without_jail();
            }
            if crate::plugins::wants_mirror(self.context, machine) {
                start = start.with_mirror();
            }
            if let Some(maker) = machine.windows_maker() {
                start = start.on_card(maker, &machine.amd_gpu)?;
                if maker == GpuMaker::Amd {
                    start = start.with_render_identity(plan.render_identity);
                }
                if maker == GpuMaker::Intel {
                    start = start.with_intel_desktop(intel_desktop::for_start(self.context, machine));
                }
            }
            let mut daemon = start.spawn(&plan.run_folder, &memory)?;
            if let Err(err) = self.wait_for_daemon(&mut daemon) {
                self.end_qemu(&mut daemon);
                return Err(err);
            }
            (Some(memory), Some(daemon))
        } else {
            (None, None)
        };

        let cleanup_failed = |helpers: &mut Vec<Child>,
                              daemon: Option<Child>,
                              vmm_note: Option<(u32, u64)>,
                              manifest_id: Option<(u64, u64)>| {
            self.end_children(helpers);
            if let Some(mut daemon) = daemon {
                self.end_qemu(&mut daemon);
            }
            if run_files::clean_failed_start(
                self.context,
                plan,
                &native_plan,
                &run_baseline,
                run_owner,
                vmm_note,
                manifest_id,
            ) {
                self.clear_native_notes();
            }
        };

        let mut helpers =
            Vec::with_capacity(native_plan.helpers.len() + usize::from(native_plan.tpm.is_some()));
        if let Some(ref tpm_spec) = native_plan.tpm {
            match self.spawn_native_tpm(tpm_spec, native_plan.jail_off) {
                Ok(child) => helpers.push(child),
                Err(err) => {
                    cleanup_failed(&mut helpers, daemon, None, None);
                    return Err(err);
                }
            }
        }

        let mut net_helper_pid: Option<u32> = None;
        let mut net_helper_start_time: Option<u64> = None;
        for spec in &native_plan.helpers {
            match self.spawn_native_helper(spec, native_plan.jail_off) {
                Ok((child, started)) => {
                    if spec.kind == NativeHelperKind::Net {
                        net_helper_pid = Some(child.id());
                        net_helper_start_time = started;
                    }
                    helpers.push(child);
                }
                Err(err) => {
                    cleanup_failed(&mut helpers, daemon, None, None);
                    return Err(err);
                }
            }
        }

        if !native_plan.forwards.is_empty() || net_helper_pid.is_some() {
            let forwards_note = NativeForwardsNote {
                net_helper_pid,
                net_helper_start_time,
                forwards: native_plan.forwards.clone(),
            };
            let encoded = serde_json::to_vec(&forwards_note)
                .map_err(|err| Failure(format!("Could not encode {NATIVE_FORWARDS_FILE}: {err}")))?;
            if let Err(err) = write_private_file(&self.run_file(NATIVE_FORWARDS_FILE), &encoded) {
                cleanup_failed(&mut helpers, daemon, None, None);
                return Err(err.into());
            }
        }

        let output =
            match capped_log::start(self.context, &self.run_file(OUTPUT_FILE), capped_log::OUTPUT_MOST_BYTES)
            {
                Ok(output) => output,
                Err(err) => {
                    cleanup_failed(&mut helpers, daemon, None, None);
                    return Err(err);
                }
            };
        let stdout_log = match output.try_clone() {
            Ok(file) => file,
            Err(err) => {
                cleanup_failed(&mut helpers, daemon, None, None);
                return Err(err.into());
            }
        };
        let spawn = || -> Result<(Child, Option<UnixStream>)> {
            let (mut command, starter) = if crate::qcow2::uses_helper(machine) {
                if !plan.pci_devices.is_empty() {
                    return Err(Failure::new(
                        "PCI passthrough is not supported with native qcow2 disks yet.",
                    ));
                }
                let (command, starter) =
                    crate::qcow2::launch(self.context, machine, &native_plan, memory.as_ref(), &drives, run)?;
                (command, Some(starter))
            } else {
                let mut command = Command::new(&native_plan.program);
                command
                    .env_clear()
                    .args(&native_plan.args)
                    .stdin(Stdio::null())
                    .envs(native_plan.env.iter().map(|(key, value)| (key, value)));
                if let Some(ref memory) = memory {
                    memory.hand_to(&mut command);
                }
                drives.hand_to(&mut command);
                pci.hand_to(&mut command);
                if let Some(run) = run {
                    run.hand_to(&mut command);
                }
                (command, None)
            };
            let child = detached(&mut command)
                .stdout(Stdio::from(stdout_log))
                .stderr(Stdio::from(output))
                .spawn()
                .map_err(|why| not_run(&command.get_program().to_string_lossy(), &why))?;
            Ok((child, starter))
        };
        let (mut vmm, mut starter) = match spawn() {
            Ok(started) => started,
            Err(error) => {
                cleanup_failed(&mut helpers, daemon, None, None);
                return Err(error);
            }
        };
        let vmm_started = self.note_native_pid(VMM_NOTE_FILE, vmm.id()).ok().flatten();
        let vmm_note = vmm_started.map(|started| (vmm.id(), started));
        let manifest_id = run_files::record_manifest(
            self.context,
            plan,
            &native_plan,
            &run_baseline,
            Some(vmm.id()),
            vmm_started,
        );

        let answered = if let Some(ref mut daemon) = daemon {
            self.wait_for_agent(machine, &mut vmm, daemon)
        } else {
            let wait = if native_plan.tpm.is_some() { NATIVE_TPM_MONITOR_WAIT } else { MONITOR_WAIT };
            self.wait_for_monitor_within(&mut vmm, wait, "guesthouse-vmm")
        };
        let answered = answered.and_then(|()| {
            if let Some(control) = starter.as_mut() {
                control.write_all(&[1])?;
            }
            Ok(())
        });
        if answered.is_ok() {
            let _ = run_files::record_manifest(
                self.context,
                plan,
                &native_plan,
                &run_baseline,
                Some(vmm.id()),
                vmm_started,
            );
        } else {
            if starter.is_some() {
                // Closing before the start is acknowledged asks the supervisor to stop the
                // VMM first, even if this task itself is killed during start.
                drop(starter);
                let _ = vmm.wait();
            } else {
                self.end_qemu(&mut vmm);
            }
            cleanup_failed(&mut helpers, daemon, vmm_note, manifest_id);
        }
        answered
    }
}
