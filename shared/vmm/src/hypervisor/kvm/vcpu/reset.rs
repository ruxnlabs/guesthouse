// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Warm-reset half of [`KvmVmCoordinator`]: a latch any thread may set, and the barrier under
//! which one thread outside the vCPUs resets the machine.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::{Control, KvmPauseState, KvmVmCoordinator, STOP_REKICK_INTERVAL};
use crate::error::VmmError;
use crate::hypervisor::kvm::reset::ResetCause;

impl KvmVmCoordinator {
    /// Latch a warm reset and hold every vCPU, returning at once. The thread blocked in
    /// [`Self::wait_for_reset`] carries it out, so an exit handler may call this for its own
    /// vCPU. Requests arriving before that reset has finished join it.
    pub fn request_reset(&self, cause: ResetCause) {
        let _ = self.try_request_reset(cause);
    }

    /// The control socket acknowledges a reset only once it has been latched. The disk
    /// can run out of space between accepting the request and taking the pause lock.
    pub(crate) fn try_request_reset(&self, cause: ResetCause) -> Result<(), &'static str> {
        {
            let mut st = self.pause.lock().unwrap();
            if self.is_shutting_down() {
                return Err("the VM is shutting down");
            }
            if st.reset.is_some() {
                if cause == ResetCause::Host
                    && let Some(space) = &st.reset_waiting_for
                {
                    return Err(space.flush_warning().unwrap_or(crate::storage::write_errors::FULL));
                }
                return Ok(());
            }
            if let Some(space) = self.last_saves.get().and_then(|saves| saves.space.get())
                && !space.reset(true)
            {
                if cause == ResetCause::Host {
                    return Err(space.flush_warning().unwrap_or(crate::storage::write_errors::FULL));
                }
                // A vCPU cannot tell the guest to ask again, nor wait here for its own park.
                st.reset_waiting_for = Some(space.clone());
            }
            st.reset = Some(cause);
            self.pause_requested.store(true, Ordering::Release);
            self.parked_cvar.notify_all();
            self.resume_cvar.notify_all(); // Userspace HLT waiters must reach the barrier.
        }
        self.kick_all_vcpus();
        Ok(())
    }

    /// Block until a reset is requested. `None` means the VM is ending instead.
    pub fn wait_for_reset(&self) -> Option<ResetCause> {
        let mut st = self.pause.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.is_shutting_down() || st.exited.iter().all(|&exited| exited) {
                return None;
            }
            if let Some(space) = st.reset_waiting_for.clone() {
                drop(st);
                if !space.wait_to_reset() {
                    return None;
                }
                st = self.pause.lock().unwrap_or_else(|e| e.into_inner());
                st.reset_waiting_for = None;
                continue;
            }
            if let Some(cause) = &st.reset {
                return Some(cause.clone());
            }
            st = self.parked_cvar.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Carry out the reset latched by [`Self::request_reset`]: park all vCPUs, run
    /// `reset_platform` while nothing executes guest code, have each vCPU thread reload its
    /// power-on state, then lift the barrier. A VM stopped by the host stays stopped and starts
    /// over at the reset vector on `cont()`.
    ///
    /// On an error the vCPUs stay held. The caller must end the VM.
    pub fn perform_reset(
        &self,
        timeout: Duration,
        reset_platform: impl FnOnce() -> Result<(), VmmError>,
    ) -> Result<(), VmmError> {
        // A reset requested during a pause or resume waits here, never on a vCPU.
        // The reset latch keeps new host operations out until the handover below.
        let st = self.pause.lock().unwrap();
        drop(
            self.parked_cvar
                .wait_while(st, |st| st.control == Control::Active && !self.is_shutting_down())
                .unwrap(),
        );
        self.reset_phase(timeout, "park", |st, i| st.parked[i])?;
        reset_platform()?;
        {
            let mut st = self.pause.lock().unwrap();
            st.reload_error = None;
            let KvmPauseState { reload, exited, .. } = &mut *st;
            for (reload, &exited) in reload.iter_mut().zip(exited.iter()) {
                *reload = !exited;
            }
            self.resume_cvar.notify_all();
        }
        self.reset_phase(timeout, "reload", |st, i| !st.reload[i])?;

        let mut st = self.pause.lock().unwrap();
        if let Some(err) = st.reload_error.take() {
            return Err(err);
        }
        if self.is_shutting_down() {
            return Err(VmmError::Busy);
        }
        if let Control::AfterReset { stop } = st.control {
            // Transfer the barrier without letting the guest request another reset in between.
            st.paused |= stop;
            st.control = Control::Active;
            self.parked_cvar.notify_all();
        }
        if let Some(space) = self.last_saves.get().and_then(|saves| saves.space.get()) {
            space.reset(false);
        }
        st.reset = None;
        self.pause_requested.store(st.any_barrier(), Ordering::Release);
        self.resume_cvar.notify_all();
        Ok(())
    }

    /// Wait until `done` holds for every live vCPU, kicking them out of `KVM_RUN` meanwhile.
    fn reset_phase(
        &self,
        timeout: Duration,
        what: &str,
        done: impl Fn(&KvmPauseState, usize) -> bool,
    ) -> Result<(), VmmError> {
        let deadline = Instant::now() + timeout;
        loop {
            self.kick_all_vcpus();
            let st = self.pause.lock().unwrap();
            if self.is_shutting_down() {
                return Err(VmmError::Busy);
            }
            let stuck: Vec<usize> =
                (0..self.num_vcpus as usize).filter(|&i| !st.exited[i] && !done(&st, i)).collect();
            if stuck.is_empty() {
                return Ok(());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(VmmError::hypervisor(format!(
                    "timed out after {}ms waiting for KVM vCPUs {stuck:?} to {what} for a reset",
                    timeout.as_millis()
                )));
            }
            drop(self.parked_cvar.wait_timeout(st, left.min(STOP_REKICK_INTERVAL)).unwrap());
        }
    }

    /// Whether the parked `vcpu_idx` must reload its power-on state before parking again.
    pub(super) fn reload_due(&self, vcpu_idx: u32) -> bool {
        self.pause.lock().unwrap().reload[vcpu_idx as usize]
    }

    /// Report the outcome of reloading `vcpu_idx` to [`Self::perform_reset`].
    pub(super) fn finish_reload(&self, vcpu_idx: u32, result: Result<(), VmmError>) {
        let mut st = self.pause.lock().unwrap();
        st.reload[vcpu_idx as usize] = false;
        // Under a barrier that still stands the vCPU parks again by itself. If this one is lifted first, it
        // runs, and must not count as parked for the next.
        st.parked[vcpu_idx as usize] = false;
        if let Err(err) = result {
            st.reload_error.get_or_insert(err);
        }
        self.parked_cvar.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, AtomicUsize};
    use std::sync::{Arc, Barrier};
    use std::thread::{self, JoinHandle};

    use super::super::{LoopEnd, VcpuStep, run_vcpu_loop};
    use super::*;
    use crate::hypervisor::VmClock;
    use crate::psci::ExitReason;

    const WAIT: Duration = Duration::from_secs(5);

    #[derive(Default)]
    struct CountingClock {
        pauses: AtomicUsize,
        resumes: AtomicUsize,
    }

    impl VmClock for CountingClock {
        fn pause_clock(&self) -> Result<u64, VmmError> {
            self.pauses.fetch_add(1, Ordering::Relaxed);
            Ok(1)
        }
        fn resume_clock(&self, _: u64) -> Result<(), VmmError> {
            self.resumes.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn clock_offset(&self) -> u64 {
            0
        }
    }

    struct Guest {
        coord: Arc<KvmVmCoordinator>,
        clock: Arc<CountingClock>,
        /// vCPUs currently inside the stand-in for `KVM_RUN` and exit dispatch.
        running: Arc<AtomicU32>,
        reloads: Arc<Vec<AtomicUsize>>,
        threads: Vec<(u32, JoinHandle<()>)>,
    }

    impl Guest {
        /// Each vCPU spins through `step(idx, reloads so far)` until told to pause.
        fn start(
            n: u32,
            step: impl Fn(&KvmVmCoordinator, u32, usize) -> VcpuStep + Send + Sync + 'static,
        ) -> Self {
            let clock = Arc::new(CountingClock::default());
            let coord = Arc::new(KvmVmCoordinator::new(n, clock.clone()));
            let running = Arc::new(AtomicU32::new(0));
            let reloads: Arc<Vec<_>> = Arc::new((0..n).map(|_| AtomicUsize::new(0)).collect());
            let step = Arc::new(step);
            let threads = (0..n)
                .map(|idx| {
                    let (c, r, l, step) = (coord.clone(), running.clone(), reloads.clone(), step.clone());
                    let body = move || {
                        c.with_vcpu_thread(idx, |_| {
                            c.enter_running(idx);
                            while run_vcpu_loop(idx, &c, |pausing, _, _| {
                                if pausing {
                                    return VcpuStep::Interrupted;
                                }
                                r.fetch_add(1, Ordering::SeqCst);
                                let out = step(&c, idx, l[idx as usize].load(Ordering::SeqCst));
                                r.fetch_sub(1, Ordering::SeqCst);
                                out
                            }) == LoopEnd::Reload
                            {
                                l[idx as usize].fetch_add(1, Ordering::SeqCst);
                                c.finish_reload(idx, Ok(()));
                            }
                        });
                    };
                    (idx, thread::spawn(body))
                })
                .collect();
            super::super::install_vcpu_kick_signal_handler().unwrap();
            Self { coord, clock, running, reloads, threads }
        }

        fn reset(&self) -> Result<(), VmmError> {
            self.coord.perform_reset(WAIT, || {
                assert_eq!(self.running.load(Ordering::SeqCst), 0, "guest code ran during the reset");
                Ok(())
            })
        }

        fn reloads(&self) -> Vec<usize> {
            self.reloads.iter().map(|n| n.load(Ordering::SeqCst)).collect()
        }

        fn wait_for_control(&self) {
            let end = Instant::now() + WAIT;
            while !matches!(self.coord.pause.lock().unwrap().control, Control::AfterReset { .. }) {
                assert!(Instant::now() < end, "the host did not wait for the reset");
                thread::sleep(Duration::from_millis(1));
            }
        }

        fn finish(self, reason: ExitReason) {
            self.coord.request_shutdown(reason.clone());
            assert_eq!(self.coord.join_handles(self.threads), reason);
        }
    }

    fn spin() -> VcpuStep {
        thread::yield_now();
        VcpuStep::Handled
    }

    #[test]
    fn a_vcpu_can_reset_the_machine_from_its_own_exit_while_others_ask_too() {
        // All vCPUs ask at once in each boot. One reset must answer them all.
        let together = Arc::new(Barrier::new(3));
        let guest = Guest::start(3, move |coord, _, boot| {
            if boot < 4 {
                together.wait();
                coord.request_reset(ResetCause::GuestPort);
            }
            spin()
        });
        for boot in 1..=4 {
            assert_eq!(guest.coord.wait_for_reset(), Some(ResetCause::GuestPort));
            guest.reset().unwrap();
            assert_eq!(guest.reloads(), [boot; 3]);
        }
        assert!(!guest.coord.is_paused());
        assert!(guest.coord.status().running);
        guest.finish(ExitReason::PowerOff);
    }

    /// The barrier may be lifted before a reloaded vCPU looks at it again. A vCPU that then runs while it
    /// counts as parked would have the next reset, `stop()` or SMRAM change go ahead under the guest.
    #[test]
    fn a_vcpu_that_runs_after_a_reset_does_not_count_as_parked() {
        let guest = Guest::start(4, |coord, idx, _| {
            assert!(
                !coord.pause.lock().unwrap().parked[idx as usize],
                "vCPU {idx} runs and counts as parked"
            );
            spin()
        });
        for round in 0..1500 {
            guest.coord.request_reset(ResetCause::Host);
            guest.reset().unwrap();
            if round % 2 == 0 {
                guest.coord.stop_with_timeout(WAIT).unwrap();
                assert_eq!(guest.running.load(Ordering::SeqCst), 0, "guest code ran after stop()");
                guest.coord.cont().unwrap();
            }
        }
        guest.finish(ExitReason::PowerOff);
    }

    #[test]
    fn the_resetting_instruction_completes_before_the_vcpu_reloads() {
        let coord = Arc::new(KvmVmCoordinator::new(1, Arc::new(CountingClock::default())));
        let c = Arc::clone(&coord);
        let vcpu = thread::spawn(move || {
            c.enter_running(0);
            let mut trace = Vec::new();
            let end = run_vcpu_loop(0, &c, |pausing, _, _| {
                trace.push(pausing);
                match trace.len() {
                    1 => VcpuStep::Reset(ResetCause::GuestHypervisor),
                    2 => VcpuStep::Handled, // A split I/O still has a fragment to deliver.
                    _ => VcpuStep::Interrupted,
                }
            });
            c.finish_reload(0, Err(VmmError::NoDevice));
            c.mark_exited(0);
            (end, trace)
        });
        assert_eq!(coord.wait_for_reset(), Some(ResetCause::GuestHypervisor));
        assert_eq!(coord.perform_reset(WAIT, || Ok(())), Err(VmmError::NoDevice));
        assert_eq!(vcpu.join().unwrap(), (LoopEnd::Reload, vec![false, true, true]));
    }

    #[test]
    fn a_stopped_vm_resets_and_stays_stopped_until_cont() {
        let guest = Guest::start(2, |_, _, _| spin());
        guest.coord.stop().unwrap();
        guest.coord.request_reset(ResetCause::Host);
        guest.coord.request_reset(ResetCause::GuestPort); // Joins the pending one.
        assert_eq!(guest.coord.wait_for_reset(), Some(ResetCause::Host));
        let coord = Arc::clone(&guest.coord);
        coord
            .perform_reset(WAIT, || {
                assert!(coord.is_paused());
                assert_eq!(guest.running.load(Ordering::SeqCst), 0);
                Ok(())
            })
            .unwrap();
        assert_eq!(guest.reloads(), [1, 1]);
        assert!(guest.coord.status().paused);
        thread::sleep(Duration::from_millis(20));
        assert_eq!(guest.running.load(Ordering::SeqCst), 0);
        guest.coord.cont().unwrap();
        assert!(!guest.coord.is_paused());
        assert_eq!(guest.clock.pauses.load(Ordering::Relaxed), guest.clock.resumes.load(Ordering::Relaxed));
        guest.finish(ExitReason::Quit);
    }

    #[test]
    fn a_guest_reset_before_the_disk_parks_survives_continue_and_a_failed_park() {
        use crate::storage::last_saves::LastSaves;
        use crate::storage::write_errors::{
            FULL,
            space_tests::{FullDisk, write},
        };
        use std::sync::mpsc;
        enum Next {
            Continue,
            ParkFails,
            Quit,
        }

        for next in [Next::Continue, Next::ParkFails, Next::Quit] {
            let park = !matches!(next, Next::ParkFails);
            let guest = Guest::start(2, |_, _, _| spin());
            let full = FullDisk::new();
            let saves = LastSaves::within(vec![], WAIT, WAIT);
            assert!(saves.space.set(full.space.clone()).is_ok());
            guest.coord.limit_the_end(saves);
            let coord = guest.coord.clone();
            let (start, go) = mpsc::channel();
            let (asked, ready) = mpsc::channel();
            let _watch = full
                .space
                .watch(move || {
                    coord.request_reset(ResetCause::GuestPort);
                    asked.send(()).unwrap();
                    go.recv_timeout(WAIT).unwrap();
                    park && coord.stop_for_devices().is_ok()
                })
                .unwrap();
            let disk = full.disk.clone();
            let writing = thread::spawn(move || write(disk.as_ref(), 9));
            ready.recv_timeout(WAIT).unwrap();
            assert_eq!(guest.coord.try_request_reset(ResetCause::Host), Err(FULL));
            let coord = guest.coord.clone();
            let (reset, cause) = mpsc::channel();
            let waiter = thread::spawn(move || {
                let cause = coord.wait_for_reset();
                reset.send(cause.clone()).unwrap();
                if cause.is_some() {
                    coord.perform_reset(WAIT, || Ok(())).unwrap();
                }
            });
            assert!(guest.coord.is_paused(), "guest could execute past its reset");
            assert!(matches!(
                cause.recv_timeout(Duration::from_millis(20)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            start.send(()).unwrap();
            if matches!(next, Next::Quit) {
                full.wait();
                guest.coord.request_shutdown(ExitReason::Quit);
                assert_eq!(cause.recv_timeout(WAIT).unwrap(), None);
                waiter.join().unwrap();
                assert!(writing.join().unwrap().is_err());
                assert_eq!(guest.reloads(), [0, 0]);
                guest.finish(ExitReason::Quit);
                continue;
            }
            if park {
                full.still_full();
                full.inner.make_room();
                full.space
                    .continue_with(
                        false,
                        || {
                            writing.join().unwrap().unwrap();
                            assert!(guest.coord.is_paused());
                            Ok(())
                        },
                        || guest.coord.cont(),
                    )
                    .unwrap()
                    .unwrap();
            } else {
                assert_eq!(writing.join().unwrap().unwrap_err().raw_os_error(), Some(libc::ENOSPC));
            }
            assert_eq!(cause.recv_timeout(WAIT).unwrap(), Some(ResetCause::GuestPort));
            waiter.join().unwrap();
            assert_eq!(guest.reloads(), [1, 1]);
            assert!(!guest.coord.is_paused());
            guest.finish(ExitReason::Quit);
        }
    }

    #[test]
    fn a_reset_waits_for_the_devices_to_finish_pausing_or_resuming() {
        let guest = Guest::start(1, |_, _, _| spin());
        let coord = &guest.coord;
        for pausing in [true, false] {
            let turn =
                if pausing { coord.stop_for_devices().unwrap() } else { coord.cont_for_devices().unwrap().0 };
            coord.request_reset(ResetCause::GuestPort);
            thread::scope(|scope| {
                let (started, waiting) = std::sync::mpsc::channel();
                let reset = scope.spawn(move || {
                    coord.perform_reset(WAIT, || {
                        started.send(()).unwrap();
                        Ok(())
                    })
                });
                let early = waiting.recv_timeout(Duration::from_millis(20));
                drop(turn);
                reset.join().unwrap().unwrap();
                assert!(early.is_err());
                waiting.recv_timeout(WAIT).unwrap();
            });
            assert_eq!(coord.status().paused, pausing);
        }
        guest.finish(ExitReason::Quit);
    }

    #[test]
    fn a_stop_already_waiting_for_a_reset_goes_before_the_next_guest_reset() {
        let guest = Guest::start(1, |coord, _, _| {
            coord.request_reset(ResetCause::GuestPort);
            VcpuStep::Handled
        });
        let coord = &guest.coord;
        for boot in 1..=8 {
            assert_eq!(coord.wait_for_reset(), Some(ResetCause::GuestPort));
            thread::scope(|scope| {
                coord
                    .perform_reset(WAIT, || {
                        scope.spawn(|| coord.stop_with_timeout(WAIT).unwrap());
                        guest.wait_for_control();
                        assert_eq!(guest.clock.pauses.load(Ordering::Relaxed), boot - 1);
                        Ok(())
                    })
                    .unwrap();
            });
            assert!(coord.status().paused);
            assert_eq!(guest.reloads(), [boot]);
            assert_eq!(guest.clock.pauses.load(Ordering::Relaxed), boot);
            coord.cont().unwrap();
        }
        guest.finish(ExitReason::Quit);
    }

    #[test]
    fn a_stop_that_times_out_waiting_for_a_reset_leaves_no_pause_behind() {
        let guest = Guest::start(1, |_, _, _| spin());
        guest.coord.request_reset(ResetCause::Host);
        let wait = Duration::from_millis(25);
        let start = Instant::now();
        assert_eq!(guest.coord.stop_with_timeout(wait), Err(VmmError::Busy));
        assert!(start.elapsed() >= wait);
        guest.reset().unwrap();
        assert!(guest.coord.status().running);
        assert_eq!(guest.clock.pauses.load(Ordering::Relaxed), 0);
        guest.finish(ExitReason::Quit);
    }

    #[test]
    fn a_guest_reset_can_be_requested_while_the_host_is_parking_the_vcpus() {
        let guest = Guest::start(1, |_, _, _| spin());
        let coord = &guest.coord;
        coord.stop_with_kick(WAIT, || coord.request_reset(ResetCause::GuestPort)).unwrap();
        assert_eq!(coord.wait_for_reset(), Some(ResetCause::GuestPort));
        thread::scope(|scope| {
            scope.spawn(|| coord.cont().unwrap());
            guest.wait_for_control();
            assert!(coord.status().paused);
            guest.reset().unwrap();
        });
        assert!(coord.status().running);
        assert_eq!(guest.clock.pauses.load(Ordering::Relaxed), 1);
        assert_eq!(guest.clock.resumes.load(Ordering::Relaxed), 1);
        guest.finish(ExitReason::Quit);
    }

    #[test]
    fn shutdown_wakes_a_stop_waiting_for_a_reset() {
        let guest = Guest::start(1, |_, _, _| spin());
        guest.coord.request_reset(ResetCause::Host);
        thread::scope(|scope| {
            let (done, waiting) = std::sync::mpsc::channel();
            let coord = &guest.coord;
            scope.spawn(move || done.send(coord.stop_for_devices().map(drop)).unwrap());
            guest.wait_for_control();
            coord.request_shutdown(ExitReason::Quit);
            assert_eq!(waiting.recv_timeout(Duration::from_secs(1)).unwrap(), Err(VmmError::Busy));
        });
        guest.finish(ExitReason::Quit);
    }

    #[test]
    fn a_halted_vcpu_and_a_memory_remap_do_not_block_a_reset() {
        let guest = Guest::start(3, |coord, idx, boot| match (idx, boot) {
            (0, _) => VcpuStep::Halted,
            (1, 0) => {
                // The reset arrives while this exit handler holds its peers.
                crate::arch::x86_64::with_vcpu_smm_context(1, false, || {
                    coord.pause_peers().unwrap();
                    coord.request_reset(ResetCause::Host);
                    thread::sleep(Duration::from_millis(5));
                    coord.resume_peers().unwrap();
                });
                assert!(coord.is_paused(), "resume_peers must not lift the reset barrier");
                VcpuStep::Handled
            }
            _ => spin(),
        });
        assert_eq!(guest.coord.wait_for_reset(), Some(ResetCause::Host));
        guest.reset().unwrap();
        assert_eq!(guest.reloads(), [1, 1, 1]);
        guest.finish(ExitReason::Quit);
    }

    #[test]
    fn shutdown_wins_over_a_reset_in_any_phase() {
        let guest = Guest::start(2, |_, _, _| spin());
        guest.coord.request_reset(ResetCause::Host);
        let result = guest.coord.perform_reset(WAIT, || {
            guest.coord.request_shutdown(ExitReason::PowerOff);
            Ok(())
        });
        assert_eq!(result, Err(VmmError::Busy));
        guest.coord.request_reset(ResetCause::GuestPort);
        assert_eq!(guest.coord.wait_for_reset(), None);
        guest.finish(ExitReason::PowerOff);
    }

    #[test]
    fn a_vcpu_that_never_parks_fails_the_reset_and_stays_held() {
        let coord = Arc::new(KvmVmCoordinator::new(1, Arc::new(CountingClock::default())));
        coord.enter_running(0);
        coord.request_reset(ResetCause::Host);
        let err = coord.perform_reset(Duration::from_millis(20), || unreachable!()).unwrap_err();
        assert!(err.to_string().contains("[0] to park for a reset"), "{err}");
        assert!(coord.is_paused());
    }
}
