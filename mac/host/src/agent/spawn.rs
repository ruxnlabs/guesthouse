// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! VMM process spawning, startup readiness polling, and child exit watching.

use super::{Agent, PID_FILE, POLL, StartAsk, alpine, bus_helpers, ending, kali, lock, vdec, webdav};
use crate::launch::{self, Launch};
use crate::process::{self, Pid};
use crate::snapshots::Denied;
use crate::state::{Event, Status};
use crate::store;
use crate::usb::kept;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::thread;
use std::time::Instant;

struct VmmSpawn<'a> {
    binary: &'a Path,
    tpm_enabled: bool,
}

/// Read each override once. An explicit service list, even an empty one, disables
/// automatic additions for sound and shared folders.
fn bus_for_launch(
    kind: &str,
    virtio_fs: bool,
    sound: bool,
    signed: bool,
    env: impl Fn(&str) -> Option<OsString>,
) -> (bool, launch::BusServices) {
    let read = |name, legacy| {
        if signed { None } else { env(name).or_else(|| env(legacy)) }
    };
    let enabled = read(launch::BUS_ENV, launch::LEGACY_KOSM_BUS_ENV);
    if !crate::vmm::native::guesthouse_bus_for(kind, enabled.as_deref().and_then(OsStr::to_str)) {
        return (
            false,
            launch::BusServices { input: false, stream: false, fs: false, net: false, audio: false },
        );
    }
    let requested = read(launch::BUS_SERVICES_ENV, launch::LEGACY_KOSM_BUS_SERVICES_ENV);
    let mut services = launch::bus_services(requested.as_deref().and_then(OsStr::to_str));
    if requested.is_none() {
        services.fs = virtio_fs;
        services.audio = sound;
    }
    services.fs &= kind == launch::LINUX;
    (true, services)
}

impl Agent {
    /// Checks what starting needs, and starts it. The graphics process is started first, and a
    /// thread waits for its socket and then starts native `guesthouse-vmm`, so the request does
    /// not wait for it.
    pub(super) fn spawn(
        &self,
        run: u64,
        machine: &store::Machine,
        launch: &mut Launch,
        qemu: Option<&str>,
        pvg_host: Option<&str>,
        ask: StartAsk,
    ) -> Result<(), Denied> {
        let id = machine.id.as_str();
        if let Some(problem) = launch.problem() {
            return Err(problem.into());
        }
        let qemu_opt = self.start_qemu(qemu);
        // Prefer an existing native graphics helper as the sibling hint so unsigned CLI launches
        // discover CLI-adjacent `guesthouse-vmm`/`guesthouse-fsd` without QEMU, and ignore stale
        // non-existent legacy paths so `/Applications/Guesthouse.app` fallback is not suppressed.
        let sibling_hint = pvg_host
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| self.shared.config.pvg_host.clone())
            .or_else(|| qemu_opt.clone())
            .filter(|path| path.exists());
        let native_bin = self.shared.config.native_vmm.clone().or_else(|| {
            crate::vmm::find_native_vmm_binary_for(sibling_hint.as_deref(), self.shared.config.signed)
        });
        let routing = crate::vmm::VmmRoutingContext::for_machine(
            machine,
            crate::vmm::NativeBackend::is_available(native_bin.as_deref()),
        );
        crate::vmm::resolve_vmm_decision(launch.vmm, &routing)?;

        let vmm_bin =
            native_bin.ok_or("guesthouse-vmm was requested, but the native VMM backend is not available.")?;
        let tpm_enabled = launch.tpm_socket.is_some() || launch.tpm_state.is_some();
        let tpm_builtin = tpm_enabled && crate::vmm::native::tpm_builtin_from_env();
        if tpm_enabled && !tpm_builtin {
            super::tpm::preflight(Some(&vmm_bin), self.shared.config.signed)?;
        }
        let resolved_fsd = self.resolve_shared_folder_native(
            machine,
            &vmm_bin,
            sibling_hint.as_deref(),
            ask.share_program,
            launch,
        )?;
        if let Some(problem) = launch.problem() {
            return Err(problem.into());
        }
        let sound = launch.sound_on;
        let tso = launch.tso;
        let host_swap_mb = launch.host_swap_mb;
        let budget = launch::resolve_memory_budget(launch, launch.kind == launch::LINUX, host_swap_mb);
        if let Some(line) = budget.log_line(id) {
            eprintln!("{line}");
        }
        let hostmem_mb = budget.hostmem_bar2_mb;
        let virtio_fs = matches!(
            &launch.shared_folder,
            Some(launch::SharedFolder { way: launch::ShareWay::VirtioFs { .. }, .. })
        );
        let (guesthouse_bus, bus_services) = bus_for_launch(
            &launch.kind,
            virtio_fs,
            sound,
            self.shared.config.signed,
            crate::environment::development,
        );
        if virtio_fs && !bus_services.fs {
            return Err(
                "VirtIO-FS on guesthouse-vmm requires Guesthouse-Bus with the fs service enabled (unset GUESTHOUSE_BUS=0)."
                    .into(),
            );
        }
        let bus_fs_bin = resolved_fsd.or_else(|| {
            (guesthouse_bus && bus_services.fs)
                .then(|| crate::vmm::find_fsd_binary(&vmm_bin, sibling_hint.as_deref()))
                .flatten()
        });
        let large_mtu = guesthouse_bus && bus_services.net;
        let mut launch = Launch {
            sound,
            tso,
            large_mtu,
            hostmem_mb,
            host_swap_mb,
            guesthouse_bus,
            bus_services,
            bus_fs_bin,
            control_socket: launch.run_dir.join(crate::vmm::NATIVE_CONTROL_SOCKET),
            ..launch.clone()
        };
        if tpm_builtin {
            launch.tpm_state = None;
            launch.tpm_socket = None;
        }
        if launch.secure_boot {
            let mut dirs = Vec::new();
            for bin in std::iter::once(vmm_bin.as_path()).chain(qemu_opt.as_deref()) {
                if let Some(dir) = bin.parent() {
                    if let Some(contents) = dir.parent() {
                        dirs.push(contents.join("Resources/firmware"));
                    }
                    dirs.push(dir.to_path_buf());
                }
            }
            if let Some(fw) = &self.shared.config.install.firmware_dir {
                dirs.push(fw.clone());
            }
            launch.firmware_code = crate::security::find_secure_boot_firmware(
                Path::new(&machine.folder),
                &dirs,
                self.shared.config.signed,
            )
            .ok_or_else(|| {
                "Secure Boot is enabled, but edk2-aarch64-secure-code.fd was not found.".to_owned()
            })?;
        }
        let host = self.find_graphics_host(pvg_host)?;
        let mut search_bins: Vec<&Path> = vec![vmm_bin.as_path()];
        if let Some(q) = qemu_opt.as_deref() {
            search_bins.push(q);
        }
        self.settle_kosm_for(&mut launch, true, &search_bins, &host)?;
        bus_helpers::preflight(&vmm_bin, &launch, self.shared.config.signed)?;

        let machines = &self.shared.config.machines;
        let starting =
            crate::snapshots::lock_stopped(machines, machine, &|waited| self.waits(id, &ask, waited))?;
        let run_dir = launch.run_dir.clone();
        store::make_run_folder_private(&run_dir)
            .map_err(|error| format!("cannot make {}: {error}", run_dir.display()))?;
        webdav::stop_leftover(&run_dir);
        // The last run's agent may not have come to it yet.
        bus_helpers::stop_leftovers(&run_dir);
        // By their pid files, which go next.
        self.stop_vdec(&machine.id, &run_dir);
        self.stop_tpm(&run_dir);
        super::clear_up::remove_bus_files(&run_dir);
        for stale in [
            &run_dir.join(crate::vmm::NATIVE_CONTROL_SOCKET),
            &run_dir.join(crate::vmm::NATIVE_PID_FILE),
            &run_dir.join(crate::vmm::BACKEND_MARKER_FILE),
            &launch.clipboard_socket,
            &launch.guest_agent_socket,
            &run_dir.join("serial.sock"),
            &run_dir.join("camera.sock"),
            &run_dir.join(PID_FILE),
            &run_dir.join(crate::security::TPM_PID_FILE),
            &run_dir.join(crate::security::TPM_SOCKET),
            &run_dir.join("apps.sock"),
            &run_dir.join(vdec::VDEC_SOCKET_FILE),
            &run_dir.join(vdec::VDEC_PID_FILE),
            &run_dir.join(vdec::VDEC_LOG_FILE),
            &run_dir.join(bus_helpers::FSD_SUP_SOCK),
            &run_dir.join(bus_helpers::AUDIO_SUP_SOCK),
            &run_dir.join(bus_helpers::NET_SUP_SOCK),
            &run_dir.join(bus_helpers::NET_CTL_SOCK),
            &run_dir.join(bus_helpers::USB_SUP_SOCK),
            &run_dir.join(bus_helpers::MIC_SOCK),
            &run_dir.join(bus_helpers::AGENT_GUEST_SOCK),
            &run_dir.join(bus_helpers::AGENT_V2_SOCKET_NAME),
        ] {
            let _ = fs::remove_file(stale);
        }
        if !ask.again {
            // A guest that restarts adds to what it said: an install and a driver update read there
            // what it said just before.
            let _ = fs::remove_file(run_dir.join("serial.log"));
            let lens_enabled = self.settle_lens_for_start(id, machine.lens_events);
            self.prepare_fresh_lens_log(id, &run_dir, lens_enabled)?;
            crate::rest::sync_note(&run_dir, id, ask.for_apps);
            kept::clear(&run_dir);
        }
        crate::throwaway::prepare_run(machine, &mut launch, ask.again)?;
        let agent = self.clone();
        let id = id.to_string();
        // A copy that deletes itself has run if this was to go on with that run. An older version may
        // have left the mark in one that is no throwaway any more.
        let may_go = ask.again && machine.throwaway;
        let machine_name = machine.name.clone();
        thread::spawn(move || {
            // The PID is published by spawn_vmm. Do not lose the lock when
            // the request returns to the client before this worker starts.
            let starting = starting;
            // A force off finds nothing to end before there is a VMM.
            let wanted = || match agent.is_starting(&id, run) {
                true => Ok(()),
                false => Err("The start was called off.".to_owned()),
            };
            let started = wanted().and_then(|()| agent.start_host(&id, run, &launch, &host)).and_then(|()| {
                agent
                    .start_tpm(&launch, Some(&vmm_bin))
                    .and_then(|()| {
                        wanted().inspect_err(|_| agent.stop_tpm(&launch.run_dir))?;
                        agent
                            .spawn_vmm(
                                (&id, &machine_name),
                                run,
                                &mut launch,
                                VmmSpawn { binary: &vmm_bin, tpm_enabled },
                            )
                            .inspect(|_| agent.start_vdec(&id, &launch))
                            .inspect_err(|_| {
                                agent.stop_tpm(&launch.run_dir);
                            })
                    })
                    .inspect_err(|_| agent.stop_host(&id))
            });
            match started {
                Ok(watch) => {
                    // Clearing up after a VMM that ended at once needs the lock.
                    drop(starting);
                    watch();
                }
                Err(reason) => {
                    crate::throwaway::cleanup_after_stop(
                        &agent.shared.config.machines,
                        &id,
                        &launch.run_dir,
                        may_go,
                    );
                    agent.apply(&id, Some(run), Event::StartRefused { reason });
                }
            }
        });
        Ok(())
    }

    /// Starts the `guesthouse-vmm` process. Returns what starts the threads that watch it.
    fn spawn_vmm(
        &self,
        (id, machine_name): (&str, &str),
        run: u64,
        launch: &mut Launch,
        vmm: VmmSpawn<'_>,
    ) -> Result<impl FnOnce() + use<>, String> {
        let downloads = (!self.shared.config.install.fake)
            .then(|| self.shared.config.machines.parent().map(|p| p.join("Downloads")))
            .flatten();
        let overlay = alpine::prepare_with_downloads(launch, downloads.as_deref())
            .or_else(|| kali::prepare_with_downloads(launch, downloads.as_deref()));
        let run_dir = &launch.run_dir;
        let _ = fs::write(
            run_dir.join(crate::vmm::BACKEND_MARKER_FILE),
            format!("{}\n", crate::vmm::NATIVE_VMM_BINARY),
        );
        let log_file = run_dir.join(crate::vmm::NATIVE_LOG_FILE);
        let log = crate::agent_log::output(&log_file, false)
            .map_err(|error| format!("cannot write {}: {error}", log_file.display()))?;
        let webdav = webdav::start(launch)?;
        let mut bus_helpers =
            bus_helpers::BusHelperGuard::start(vmm.binary, launch, run_dir, self.shared.config.signed)?;
        if launch.network.mode == crate::network::NetworkMode::Nat {
            let vmm_pid_file = run_dir.join(PID_FILE);
            bus_helpers.register_local_dns(
                vmm.binary,
                run_dir,
                machine_name,
                &vmm_pid_file,
                self.shared.config.signed,
            );
        }
        let mut command = crate::environment::Child::Vmm.command(vmm.binary);
        command.args(
            crate::vmm::native::NativeLaunch::new(
                launch,
                run_dir,
                launch.bus_fs_bin.as_deref(),
                launch.bus_services,
            )
            .build_args_with_helpers(bus_helpers.sockets(), vmm.tpm_enabled),
        );
        command
            .current_dir(run_dir)
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|error| error.to_string())?)
            .stderr(log)
            // Its own process group, so a signal meant for the agent does not reach it.
            .process_group(0);
        let mut child =
            command.spawn().map_err(|error| format!("cannot run {}: {error}", vmm.binary.display()))?;
        let pid = process::identify(child.id() as i32).unwrap_or(Pid {
            pid: child.id() as i32,
            // It was gone before it could be looked at; the watcher is about to say so.
            started: "0.000000".into(),
        });
        if let Err(error) = process::write_file(&run_dir.join(PID_FILE), &pid) {
            // Another client must never find writable disks with an untracked VMM.
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("Cannot record the machine process: {error}"));
        }
        if let Some(slot) = lock(&self.shared.slots).get_mut(id) {
            slot.pid = Some(pid);
        }
        let agent = self.clone();
        let (id, run_dir) = (id.to_string(), run_dir.clone());
        Ok(move || {
            let (ready, ready_id) = (agent.clone(), id.clone());
            let socket = run_dir.join(crate::vmm::NATIVE_CONTROL_SOCKET);
            thread::spawn(move || {
                agent.watch_child(&id, run, child, &run_dir, webdav, bus_helpers);
                drop(overlay);
            });
            thread::spawn(move || ready.wait_until_ready(&ready_id, run, &socket));
        })
    }

    /// Waits for `guesthouse-vmm`, our own child, and tells how it ended.
    fn watch_child(
        &self,
        id: &str,
        run: u64,
        mut child: std::process::Child,
        run_dir: &Path,
        webdav: Option<webdav::Server>,
        bus_helpers: bus_helpers::BusHelperGuard,
    ) {
        let status = child.wait();
        let ending = ending::of_child(run_dir, status);
        self.run_ended(id, run, run_dir, ending, || {
            drop(bus_helpers);
            drop(webdav);
        });
    }

    /// Calls the machine running once `guesthouse-vmm` answers on its control socket.
    fn wait_until_ready(&self, id: &str, run: u64, socket: &Path) {
        let deadline = Instant::now() + self.shared.config.start_timeout;
        let mut directory = crate::watch::Watch::parent(socket);
        while Instant::now() < deadline {
            if !self.is_starting(id, run) {
                return;
            }
            if crate::vmm::control_for_socket(socket).ping().is_ok() {
                if self.apply(id, Some(run), Event::Ready) == Status::Running {
                    self.restore_usb(id, run, socket);
                }
                self.share_when_ready(id, run);
                return;
            }
            // Creation can precede listen(). Only an answered `status` counts,
            // and the usual retry stays in place if nothing else is written.
            let left = POLL.min(deadline.saturating_duration_since(Instant::now()));
            if let Some((_, watch)) = &directory {
                if watch.wait(left).is_err() {
                    directory = None;
                }
            } else {
                thread::sleep(left);
            }
        }
        if matches!(self.apply(id, Some(run), Event::StartTimedOut), Status::Failed { .. }) {
            let pid = lock(&self.shared.slots).get(id).and_then(|slot| slot.pid.clone());
            if let Some(pid) = pid {
                process::terminate(&pid);
            }
        }
    }

    /// Restores USB devices kept across a guest restart and applies any saved USB auto-connect
    /// rules on one worker thread so the two never race or attach the same device twice.
    fn restore_usb(&self, id: &str, run: u64, socket: &Path) {
        let Some(run_dir) = socket.parent().map(Path::to_path_buf) else { return };
        let machines = self.shared.config.machines.clone();
        let has_kept = !kept::read(&run_dir).is_empty();
        let has_rules = crate::usb_rules::has_auto_connect_rules(&machines, id);
        if !has_kept && !has_rules {
            return;
        }
        let (agent, id) = (self.clone(), id.to_string());
        let control = crate::vmm::NativeControl::new(socket.to_path_buf());
        let _ = thread::Builder::new().name(format!("usb-restore-{id}")).spawn(move || {
            let goes_on = || {
                let slots = lock(&agent.shared.slots);
                slots.get(&id).is_some_and(|slot| slot.run == run && slot.status().is_alive())
            };
            let handled = if has_kept {
                kept::give_back(&control, &run_dir, kept::PATIENCE, goes_on)
            } else {
                HashSet::new()
            };
            if has_rules && goes_on() {
                let _ = crate::usb_rules::apply_auto_connect_with(&machines, &id, &handled, goes_on);
            }
        });
    }

    fn is_starting(&self, id: &str, run: u64) -> bool {
        lock(&self.shared.slots)
            .get(id)
            .is_some_and(|slot| slot.run == run && slot.status() == Status::Starting)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{Config, InstallConfig};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    fn write_exec(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn bus_overrides_prefer_current_names_and_signed_builds_ignore_both() {
        let options = |signed, vars: &[(&str, &str)]| {
            bus_for_launch(launch::LINUX, true, true, signed, |name| {
                vars.iter().find(|(key, _)| *key == name).map(|(_, value)| (*value).into())
            })
        };
        let both = [
            ("GUESTHOUSE_BUS", "1"),
            ("GUESTHOUSE_KOSM_BUS", "0"),
            ("GUESTHOUSE_BUS_SERVICES", "input+net"),
            ("GUESTHOUSE_KOSM_BUS_SERVICES", "stream"),
        ];
        let input_net =
            launch::BusServices { input: true, stream: false, fs: false, net: true, audio: false };
        assert_eq!(options(false, &both), (true, input_net));
        assert!(!options(false, &[("GUESTHOUSE_BUS", "0"), ("GUESTHOUSE_KOSM_BUS", "1")]).0);
        assert!(!options(false, &[("GUESTHOUSE_KOSM_BUS", "0")]).0);
        let legacy = [("GUESTHOUSE_KOSM_BUS_SERVICES", "input+net")];
        assert_eq!(options(false, &legacy), (true, input_net));
        // A present, empty override wins over the legacy list and still suppresses automatic services.
        assert_eq!(
            options(false, &[("GUESTHOUSE_BUS_SERVICES", ""), legacy[0]]),
            (true, launch::BusServices::default()),
        );
        let automatic = launch::BusServices { fs: true, audio: true, ..Default::default() };
        assert_eq!(options(false, &[]), (true, automatic));
        assert_eq!(options(true, &both), (true, automatic));
        assert_eq!(options(true, &[both[1], both[3]]), (true, automatic));
        assert_eq!(options(true, &[("GUESTHOUSE_BUS", "0")]), (true, automatic));
    }

    #[test]
    fn spawn_removes_stale_camera_and_bus_files_before_starting_vmm() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let vm = machines.join("cam");
        let helpers = dir.path().join("Helpers");
        fs::create_dir_all(&vm).unwrap();
        fs::create_dir_all(&helpers).unwrap();

        fs::write(vm.join("disk.img"), vec![0x11u8; 4096]).unwrap();
        fs::write(vm.join("code.fd"), b"code").unwrap();
        fs::write(vm.join("vars.fd"), b"vars").unwrap();
        fs::write(vm.join("kosmfb.rom"), b"rom").unwrap();
        fs::write(
            vm.join(store::MACHINE_FILE),
            serde_json::json!({
                "name": "Cam",
                "kind": "linux",
                "cores": 2,
                "memory_mb": 1024,
                "disk": "disk.img",
                "firmware_code": "code.fd",
                "firmware_vars": "vars.fd",
                "network": {"mode": "none"},
                "sound": false,
                "vmm": "guesthouse-vmm"
            })
            .to_string(),
        )
        .unwrap();

        fs::write(helpers.join(launch::KOSM_DYLIB), b"dylib").unwrap();
        // Graphics host exits immediately so spawn fails after pre-start cleanup without needing a full VMM.
        write_exec(&helpers.join("guesthouse-pvg-host"), "#!/bin/sh\nexit 1\n");
        write_exec(&helpers.join("guesthouse-vmm"), "#!/bin/sh\nexit 0\n");

        let run_dir = store::run_folder(&machines, "cam");
        fs::create_dir_all(&run_dir).unwrap();
        let stale = ["camera.sock", "guesthouse-input.shm", "kosm-stream.wake", "qmp.sock", "input.ring"];
        for file in stale {
            fs::write(run_dir.join(file), b"stale").unwrap();
        }

        let agent = Agent::new(Config {
            machines: machines.clone(),
            qemu: None,
            native_vmm: Some(helpers.join("guesthouse-vmm")),
            rmhost: None,
            pvg_host: Some(helpers.join("guesthouse-pvg-host")),
            share: None,
            vdec: None,
            install: InstallConfig::default(),
            signed: false,
            shutdown_timeout: Duration::from_secs(2),
            second_press_after: Duration::from_secs(1),
            start_timeout: Duration::from_secs(2),
        });

        let machine = store::find(&machines, "cam").unwrap();
        let mut launch = machine.launch.clone().unwrap();
        let run = agent.begin("cam", Event::Start).unwrap();
        agent.spawn(run, &machine, &mut launch, None, None, StartAsk::default()).unwrap();

        for file in stale {
            assert!(!run_dir.join(file).exists(), "spawn must remove stale {file} before launch");
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&agent.shared.slots)["cam"].status().is_alive() {
            assert!(Instant::now() < deadline, "failed spawn worker never settled");
            thread::sleep(Duration::from_millis(20));
        }
    }
}
