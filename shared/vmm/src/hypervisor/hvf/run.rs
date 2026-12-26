// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Live macOS ARM64 Hypervisor.framework vCPU thread pool, creation/reset, and execution loop.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use guesthouse_hvf_sys::{Vcpu, VcpuConfig, VcpuExit, Vm, sys};

use super::exit::{OSLSR_EL1_RESET, StepOutcome, handle_vcpu_exception};
use crate::mmio::MmioRouter;
use crate::psci::{ExitReason, MPIDR_AFFINITY_MASK, PsciCoordinator, mpidr_for_vcpu};
use crate::storage::last_saves::LastSaves;
use crate::traits::{AccelStats, VcpuExitCounts, VmStatus};
use crate::vcpu::{
    GuestPhysMap, RESET_CPSR_EL1H, RESET_CPSR_EL2H, RESET_SCTLR_EL1, StartGate, VcpuRunConfig, VmSyncState,
    apply_vcpu_thread_qos, current_thread_cpu_ns, host_counter_ticks, join_vcpu_handles,
    should_wait_and_reset_for_cpu_on,
};

/// Shadow state for per-vCPU trapped debug/OS-lock registers and zero-cost exit counters.
#[derive(Default)]
pub(super) struct VcpuLocalShadow {
    pub(super) oslsr_el1: u64,
    pub(super) tso_enabled: bool,
    pub(super) el2: bool,
    pub(super) mpidr: u64,
    pub(super) has_wfi_time: bool,
    pub(super) has_tlbi: bool,
    pub(super) has_sme: bool,
    pub(super) exits: VcpuExitCounts,
    /// How many `ISV=0` accesses the guest got an abort for.
    pub(super) isv0_failures: u64,
    pub(super) last_sampled_gen: u64,
}

/// RAII guard holding initialized vCPU threads parked before guest instruction 0 so the host
/// can finish control-socket setup and enter Seatbelt confinement before releasing vCPU 0.
pub struct VcpuStartGuard {
    gate: Arc<StartGate>,
    released: bool,
}

impl VcpuStartGuard {
    /// Release all initialized vCPUs so guest execution begins.
    pub fn release(mut self) {
        self.released = true;
        self.gate.release();
    }
}

impl Drop for VcpuStartGuard {
    fn drop(&mut self) {
        if !self.released {
            self.gate.abort("vCPU startup aborted before release".to_string());
        }
    }
}

/// What is to be saved at the end, once it is known.
type SavesSlot = Arc<OnceLock<Arc<LastSaves>>>;

/// What a shutdown does to the vCPUs, whoever asks for it: the guest, the host or a vCPU that failed. The time
/// limit for the last saves starts here and not when the vCPUs have ended, as one may be waiting for a disk
/// that never answers.
fn on_shutdown(sync: Arc<VmSyncState>, saves: SavesSlot) -> Arc<dyn Fn() + Send + Sync> {
    Arc::new(move || {
        if let Some(saves) = saves.get() {
            saves.end_is_asked();
        }
        sync.wake_for_shutdown();
        sync.kick_all_vcpus();
    })
}

/// Manages all OS vCPU threads for a running Hypervisor.framework VM.
pub struct VcpuManager {
    sync: Arc<VmSyncState>,
    psci: Arc<PsciCoordinator>,
    gate: Arc<StartGate>,
    handles: Mutex<Vec<(u32, JoinHandle<()>)>>,
    last_saves: SavesSlot,
}

impl VcpuManager {
    /// Spawn `cfg.num_vcpus` OS threads, create every `hv_vcpu_t` and set every `MPIDR_EL1`
    /// before allowing vCPU 0 to enter `hv_vcpu_run()` (finalizing GICv3 topology first).
    pub fn spawn(
        vm: Arc<Vm>,
        cfg: VcpuRunConfig,
        phys: Arc<GuestPhysMap>,
        mmio: Arc<MmioRouter>,
    ) -> Result<Self, String> {
        let initial_offset = host_counter_ticks();
        let sync = Arc::new(VmSyncState::new(cfg.num_vcpus, initial_offset));
        Self::spawn_with_sync(vm, cfg, phys, mmio, sync)
    }

    /// Spawn `cfg.num_vcpus` OS threads sharing a pre-constructed [`VmSyncState`] so PCIe
    /// devices (`PvgFwdPci`, `GuesthouseBusPci`) created beforehand read the live `vtimer_offset`.
    pub fn spawn_with_sync(
        vm: Arc<Vm>,
        cfg: VcpuRunConfig,
        phys: Arc<GuestPhysMap>,
        mmio: Arc<MmioRouter>,
        sync: Arc<VmSyncState>,
    ) -> Result<Self, String> {
        let (mgr, guard) = Self::spawn_with_sync_held(vm, cfg, phys, mmio, sync)?;
        guard.release();
        Ok(mgr)
    }

    /// Like [`Self::spawn_with_sync`], but keeps all initialized vCPU threads parked behind
    /// [`VcpuStartGuard`] until [`VcpuStartGuard::release`] is called.
    pub fn spawn_with_sync_held(
        vm: Arc<Vm>,
        cfg: VcpuRunConfig,
        phys: Arc<GuestPhysMap>,
        mmio: Arc<MmioRouter>,
        sync: Arc<VmSyncState>,
    ) -> Result<(Self, VcpuStartGuard), String> {
        if cfg.num_vcpus == 0 {
            return Err("cannot spawn 0 vCPUs".to_string());
        }
        if sync.num_vcpus != cfg.num_vcpus {
            return Err(format!(
                "VmSyncState vCPU count ({}) does not match VcpuRunConfig ({})",
                sync.num_vcpus, cfg.num_vcpus
            ));
        }

        let last_saves = SavesSlot::default();
        let on_shutdown = on_shutdown(Arc::clone(&sync), Arc::clone(&last_saves));
        let psci = Arc::new(PsciCoordinator::new(cfg.num_vcpus, on_shutdown));

        let gate = Arc::new(StartGate::new());

        let mut handles: Vec<(u32, JoinHandle<()>)> = Vec::with_capacity(cfg.num_vcpus as usize);
        for vcpu_idx in 0..cfg.num_vcpus {
            let vm_t = Arc::clone(&vm);
            let cfg_t = cfg.clone();
            let phys_t = Arc::clone(&phys);
            let mmio_t = Arc::clone(&mmio);
            let sync_t = Arc::clone(&sync);
            let psci_t = Arc::clone(&psci);
            let gate_t = Arc::clone(&gate);

            match thread::Builder::new().name(format!("vcpu-{vcpu_idx}")).spawn(move || {
                vcpu_thread_main(vcpu_idx, vm_t, cfg_t, phys_t, mmio_t, sync_t, psci_t, gate_t);
            }) {
                Ok(handle) => handles.push((vcpu_idx, handle)),
                Err(e) => {
                    let err = format!("failed to spawn vCPU {vcpu_idx} thread: {e}");
                    gate.abort(err.clone());
                    psci.request_shutdown(ExitReason::Fatal(err.clone()));
                    for (_, h) in handles {
                        let _ = h.join();
                    }
                    return Err(err);
                }
            }
        }

        // Wait until all vCPUs have finished ordered `hv_vcpu_create` and `MPIDR_EL1` / TSO init,
        // keeping threads parked until the caller finishes socket bind & Seatbelt entry.
        let init_err = gate.wait_all_ready(cfg.num_vcpus);

        if let Some(err) = init_err {
            psci.request_shutdown(ExitReason::Fatal(err.clone()));
            for (_, h) in handles {
                let _ = h.join();
            }
            return Err(err);
        }

        let guard = VcpuStartGuard { gate: Arc::clone(&gate), released: false };
        Ok((Self { sync, psci, gate, handles: Mutex::new(handles), last_saves }, guard))
    }

    /// Synchronously pause all vCPUs and freeze guest virtual time.
    pub fn stop(&self) -> Result<(), String> {
        self.sync.stop(&self.psci)
    }

    /// Resume all paused vCPUs and advance `vtimer_offset` by the paused interval.
    pub fn cont(&self) -> Result<(), String> {
        self.sync.cont()
    }

    /// Like [`Self::cont`], with `before_release` called once the offset is the new one and before any vCPU
    /// runs, for those who share it with the guest.
    pub fn cont_with(&self, before_release: impl FnOnce()) -> Result<(), String> {
        self.sync.cont_with(before_release)
    }

    /// From the end on, whoever asks for it, `saves` has its time limit.
    pub(crate) fn limit_the_end(&self, saves: Arc<LastSaves>) {
        let _ = self.last_saves.set(Arc::clone(&saves));
        if self.psci.is_shutting_down() {
            saves.end_is_asked();
        }
    }

    /// Trigger a VM-wide exit (used by `quit`, `reset`, or host signal handlers).
    pub fn request_shutdown(&self, reason: ExitReason) {
        self.psci.request_shutdown(reason);
    }

    /// Wait for all vCPU threads to exit and return the VM's [`ExitReason`].
    pub fn wait(&self) -> ExitReason {
        let handles = std::mem::take(&mut *self.handles.lock().unwrap_or_else(|e| e.into_inner()));
        join_vcpu_handles(handles, &self.psci)
    }

    /// Snapshot of VM status.
    pub fn status(&self) -> VmStatus {
        self.sync.vm_status(&self.psci)
    }

    /// Live on-demand snapshot of HVF acceleration telemetry (kicks active vCPUs briefly
    /// to sample fresh `exec_time`, `wfi_time`, thread CPU time, and exit counters).
    pub fn accel_stats(&self) -> AccelStats {
        self.sync.sample_accel_stats(&self.psci, Duration::from_millis(50))
    }

    /// Lock-free query whether TSO is active on online vCPUs (does not kick vCPUs).
    pub fn tso_enabled(&self) -> bool {
        self.sync.tso_enabled(&self.psci)
    }

    /// Current shared `vtimer_offset` (`CNTVCT_EL0 = mach_absolute_time() - offset`).
    pub fn vtimer_offset(&self) -> u64 {
        self.sync.vtimer_offset()
    }

    /// Shared PSCI coordinator.
    pub fn psci(&self) -> &Arc<PsciCoordinator> {
        &self.psci
    }
}

impl Drop for VcpuManager {
    fn drop(&mut self) {
        let handles = std::mem::take(&mut *self.handles.lock().unwrap_or_else(|e| e.into_inner()));
        if !handles.is_empty() {
            self.psci.request_shutdown(ExitReason::Quit);
            // Threads still parked before the first instruction don't look at `psci`. Without this, a
            // manager dropped before its `VcpuStartGuard` would wait for them forever.
            self.gate.abort("vCPU manager dropped".to_string());
            for (_, h) in handles {
                let _ = h.join();
            }
        }
    }
}

/// A vCPU's handle, where others find it to kick that vCPU. Declared after the vCPU itself, so that on every
/// way out of its thread nobody finds the handle any more when the vCPU is destroyed.
struct RegisteredVcpu<'a> {
    vcpu_idx: u32,
    sync: &'a VmSyncState,
}

impl<'a> RegisteredVcpu<'a> {
    fn new(sync: &'a VmSyncState, vcpu_idx: u32, hv_id: u64) -> Self {
        sync.register_vcpu_id(vcpu_idx, hv_id);
        Self { vcpu_idx, sync }
    }
}

impl Drop for RegisteredVcpu<'_> {
    fn drop(&mut self) {
        self.sync.unregister_vcpu_id(self.vcpu_idx);
    }
}

struct VcpuExitGuard<'a> {
    vcpu_idx: u32,
    sync: &'a VmSyncState,
    psci: &'a PsciCoordinator,
}

impl Drop for VcpuExitGuard<'_> {
    fn drop(&mut self) {
        self.sync.mark_exited(self.vcpu_idx);
        if thread::panicking() {
            self.psci.request_shutdown(ExitReason::Fatal(format!("vCPU {} thread panicked", self.vcpu_idx)));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn vcpu_thread_main(
    vcpu_idx: u32,
    vm: Arc<Vm>,
    cfg: VcpuRunConfig,
    phys: Arc<GuestPhysMap>,
    mmio: Arc<MmioRouter>,
    sync: Arc<VmSyncState>,
    psci: Arc<PsciCoordinator>,
    gate: Arc<StartGate>,
) {
    let _exit_guard = VcpuExitGuard { vcpu_idx, sync: &sync, psci: &psci };
    let _ = apply_vcpu_thread_qos();

    if !gate.wait_turn(vcpu_idx) {
        return;
    }

    let (mut vcpu, mut shadow) = match init_hvf_vcpu(vcpu_idx, &vm, &cfg, &sync) {
        Ok(pair) => pair,
        Err(err) => {
            gate.finish_err(err);
            return;
        }
    };
    let registered = RegisteredVcpu::new(&sync, vcpu_idx, vcpu.id());
    if let Some(tel) = sync.telemetry(vcpu_idx) {
        tel.tso_enabled.store(shadow.tso_enabled, Ordering::Relaxed);
    }
    // Secondary vCPUs start `Off` (parked) so an immediate `stop()` never deadlocks.
    if vcpu_idx != 0 {
        sync.set_parked(vcpu_idx, true);
    }
    if !gate.finish_ok_and_wait_go() {
        return;
    }

    // Main vCPU lifecycle loop: handles boot, CPU_OFF -> CPU_ON hotplug, pause/resume, and exits.
    let mut after_cpu_off = vcpu_idx != 0;
    'lifecycle: loop {
        if psci.is_shutting_down() {
            break;
        }

        // If this vCPU is `Off` or already transitioned `Off -> Starting` by an immediate
        // `PSCI CPU_ON` from another vCPU, flush telemetry, consume `CPU_ON`, and reset state.
        let was_off = std::mem::replace(&mut after_cpu_off, false);
        if should_wait_and_reset_for_cpu_on(&psci, vcpu_idx, was_off) {
            refresh_vcpu_telemetry(vcpu_idx, &vcpu, &mut shadow, &sync, sync.telemetry_sample_gen());
            sync.set_parked(vcpu_idx, true);
            let Some((entry, context_id)) = psci.wait_for_cpu_on(vcpu_idx) else {
                break 'lifecycle;
            };
            // Respect an active host `stop()` before entering the guest.
            sync.wait_if_paused(vcpu_idx, &psci);
            if psci.is_shutting_down() {
                break 'lifecycle;
            }
            if let Err(err) = reset_vcpu_for_entry(
                &mut vcpu,
                entry,
                context_id,
                sync.vtimer_offset(),
                cfg.tso,
                cfg.require_tso,
                &mut shadow,
            ) {
                psci.request_shutdown(ExitReason::Fatal(format!("vCPU {vcpu_idx} CPU_ON reset: {err}")));
                break 'lifecycle;
            }
            if let Some(tel) = sync.telemetry(vcpu_idx) {
                tel.tso_enabled.store(shadow.tso_enabled, Ordering::Relaxed);
            }
            sync.set_parked(vcpu_idx, false);
        }

        // Active execution loop while this vCPU is online.
        loop {
            if psci.is_shutting_down() {
                break 'lifecycle;
            }
            if sync.is_paused() {
                refresh_vcpu_telemetry(vcpu_idx, &vcpu, &mut shadow, &sync, sync.telemetry_sample_gen());
                if sync.wait_if_paused(vcpu_idx, &psci) {
                    if psci.is_shutting_down() {
                        break 'lifecycle;
                    }
                    let _ = vcpu.set_vtimer_offset(sync.vtimer_offset());
                }
            }
            let req_gen = sync.telemetry_sample_gen();
            if req_gen != shadow.last_sampled_gen {
                refresh_vcpu_telemetry(vcpu_idx, &vcpu, &mut shadow, &sync, req_gen);
            }

            let exit = match vcpu.run() {
                Ok(e) => e,
                Err(err) => {
                    psci.request_shutdown(ExitReason::Fatal(format!("vCPU {vcpu_idx} hv_vcpu_run: {err}")));
                    break 'lifecycle;
                }
            };

            match exit {
                VcpuExit::Canceled => {
                    shadow.exits.canceled += 1;
                    // Kicked for pause, shutdown, or on-demand telemetry sample.
                }
                VcpuExit::VtimerActivated => {
                    shadow.exits.vtimer += 1;
                    // With Apple's in-kernel GICv3 (`hv_gic`), PPI 27 is delivered natively
                    // and `Hypervisor.framework` owns vTimer masking. Do not call
                    // `set_vtimer_mask(false)` here, matching QEMU `hvf_handle_vmexit`.
                }
                VcpuExit::Exception(exc) => {
                    match handle_vcpu_exception(vcpu_idx, &mut vcpu, exc, &mut shadow, &phys, &mmio, &psci) {
                        Ok(StepOutcome::Continue) => {}
                        Ok(StepOutcome::CpuOff) => {
                            // Transition back to outer loop which flushes telemetry & parks.
                            after_cpu_off = true;
                            break;
                        }
                        Ok(StepOutcome::Shutdown) => {
                            break 'lifecycle;
                        }
                        Err(err) => {
                            psci.request_shutdown(ExitReason::Fatal(format!(
                                "vCPU {vcpu_idx} exception handling error: {err}"
                            )));
                            break 'lifecycle;
                        }
                    }
                }
                VcpuExit::Unknown(code) => {
                    psci.request_shutdown(ExitReason::Fatal(format!(
                        "vCPU {vcpu_idx} unknown exit reason 0x{code:x}"
                    )));
                    break 'lifecycle;
                }
            }

            let req_gen = sync.telemetry_sample_gen();
            if req_gen != shadow.last_sampled_gen {
                refresh_vcpu_telemetry(vcpu_idx, &vcpu, &mut shadow, &sync, req_gen);
            }
        }
    }

    refresh_vcpu_telemetry(vcpu_idx, &vcpu, &mut shadow, &sync, sync.telemetry_sample_gen());
    // In this order: from here on nobody kicks a handle that is about to go.
    drop(registered);
    drop(vcpu);
}

fn refresh_vcpu_telemetry(
    vcpu_idx: u32,
    vcpu: &Vcpu,
    shadow: &mut VcpuLocalShadow,
    sync: &VmSyncState,
    sample_gen: u64,
) {
    let Some(tel) = sync.telemetry(vcpu_idx) else {
        return;
    };
    if let Ok(exec) = vcpu.exec_time() {
        tel.exec_time_ticks.store(exec, Ordering::Relaxed);
    }
    if shadow.has_wfi_time
        && let Ok(wfi) = vcpu.wait_for_interrupt_time()
    {
        tel.wfi_time_ticks.store(wfi, Ordering::Relaxed);
    }
    if let Ok(cntv_ctl) = vcpu.sys_reg(sys::HV_SYS_REG_CNTV_CTL_EL0) {
        tel.cntv_ctl_el0.store(cntv_ctl as u32, Ordering::Relaxed);
    }
    if let Ok(cntp_ctl) = vcpu.sys_reg(sys::HV_SYS_REG_CNTP_CTL_EL0) {
        tel.cntp_ctl_el0.store(cntp_ctl as u32, Ordering::Relaxed);
    }
    tel.thread_cpu_ns.store(current_thread_cpu_ns(), Ordering::Relaxed);
    tel.store_exit_counts(&shadow.exits);
    shadow.last_sampled_gen = sample_gen;
    sync.publish_telemetry_sample(vcpu_idx, sample_gen);
}

fn init_hvf_vcpu(
    vcpu_idx: u32,
    vm: &Vm,
    cfg: &VcpuRunConfig,
    sync: &VmSyncState,
) -> Result<(Vcpu, VcpuLocalShadow), String> {
    let vcpu_cfg = VcpuConfig::new().map_err(|e| format!("VcpuConfig::new: {e}"))?;
    let mut vcpu = vm.create_vcpu(Some(&vcpu_cfg)).map_err(|e| format!("hv_vcpu_create: {e}"))?;

    // Set the MPIDR_EL1 affinity that the DTB and MADT name, preserving framework RES1 bits.
    let affinity = mpidr_for_vcpu(vcpu_idx);
    let base_mpidr = vcpu.sys_reg(sys::HV_SYS_REG_MPIDR_EL1).unwrap_or(0x8000_0000);
    let target_mpidr = (base_mpidr & !MPIDR_AFFINITY_MASK) | affinity;
    let effective_mpidr = if vcpu.set_sys_reg(sys::HV_SYS_REG_MPIDR_EL1, target_mpidr).is_ok() {
        target_mpidr
    } else {
        vcpu.set_sys_reg(sys::HV_SYS_REG_MPIDR_EL1, affinity)
            .map_err(|e| format!("set MPIDR_EL1({vcpu_idx}): {e}"))?;
        affinity
    };

    // Advertise ID_AA64DFR0_EL1.PMUVer = 1 (bits [11:8]): with Apple's in-kernel GICv3,
    // macOS HVF enables native cycles-counter (`PMCCNTR_EL0`) emulation required by
    // Windows 11 ARM64 (`bootmgfw.efi` / `ntoskrnl.exe`).
    if let Ok(dfr0) = vcpu.sys_reg(sys::HV_SYS_REG_ID_AA64DFR0_EL1) {
        let with_pmu = (dfr0 & !(0xfu64 << 8)) | (1u64 << 8);
        let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_ID_AA64DFR0_EL1, with_pmu);
    }

    // Clear SVE (bits [35:32]) and AMU (bits [47:44]) in ID_AA64PFR0_EL1 while ensuring GIC=1 ([27:24]).
    if let Ok(pfr0) = vcpu.sys_reg(sys::HV_SYS_REG_ID_AA64PFR0_EL1) {
        let cleaned = (pfr0 & !((0xfu64 << 32) | (0xfu64 << 44) | (0xfu64 << 24))) | (1u64 << 24);
        let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_ID_AA64PFR0_EL1, cleaned);
    }

    // Clamp ID_AA64MMFR0_EL1.PARange (bits [3:0]) to the selected IPA layout encoding.
    if let Ok(mmfr0) = vcpu.sys_reg(sys::HV_SYS_REG_ID_AA64MMFR0_EL1) {
        let parange = (mmfr0 & 0xf).min(cfg.parange_encoding);
        let clamped = (mmfr0 & !0xf) | parange;
        let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_ID_AA64MMFR0_EL1, clamped);
    }

    if cfg.el2 {
        super::el2::sanitize_el2_feature_regs(&mut vcpu);
    }

    sys::pre_resolve_optional_symbols();

    let mut shadow = VcpuLocalShadow {
        oslsr_el1: OSLSR_EL1_RESET,
        tso_enabled: false,
        el2: cfg.el2,
        mpidr: effective_mpidr,
        has_wfi_time: sys::has_wfi_time_symbol(),
        has_tlbi: sys::has_invalidate_tlb_symbol(),
        has_sme: sys::has_sme_symbols(),
        exits: VcpuExitCounts::default(),
        isv0_failures: 0,
        last_sampled_gen: 0,
    };

    let (entry, x0) = if vcpu_idx == 0 { (cfg.entry_pc, cfg.boot_x0) } else { (0, 0) };
    reset_vcpu_for_entry(&mut vcpu, entry, x0, sync.vtimer_offset(), cfg.tso, cfg.require_tso, &mut shadow)?;

    Ok((vcpu, shadow))
}

/// Reinitialize all architectural EL1/GP registers, TSO bit, and vTimer state on boot or `CPU_ON`.
fn reset_vcpu_for_entry(
    vcpu: &mut Vcpu,
    entry_pc: u64,
    context_id: u64,
    vtimer_offset: u64,
    want_tso: bool,
    require_tso: bool,
    shadow: &mut VcpuLocalShadow,
) -> Result<(), String> {
    // Disable SME streaming SVE mode and ZA storage before clearing FPSR/SIMD registers:
    // exiting streaming SVE mode sets all FPSR flags and zeros Z/P per hv_vcpu.h.
    if shadow.has_sme {
        let _ = vcpu.set_sme_state(&sys::hv_vcpu_sme_state_t::default());
    }

    // Clear GP registers X1..=X30 and set X0 = context_id, PC = entry_pc, CPSR = EL1h+DAIF.
    vcpu.set_reg(sys::HV_REG_X0, context_id).map_err(|e| format!("set X0: {e}"))?;
    for reg in (sys::HV_REG_X1)..=(sys::HV_REG_X30) {
        vcpu.set_reg(reg, 0).map_err(|e| format!("clear X{reg}: {e}"))?;
    }
    vcpu.set_reg(sys::HV_REG_PC, entry_pc).map_err(|e| format!("set PC: {e}"))?;
    let reset_cpsr = if shadow.el2 { RESET_CPSR_EL2H } else { RESET_CPSR_EL1H };
    vcpu.set_reg(sys::HV_REG_CPSR, reset_cpsr).map_err(|e| format!("set CPSR: {e}"))?;
    vcpu.set_reg(sys::HV_REG_FPCR, 0).map_err(|e| format!("set FPCR: {e}"))?;
    vcpu.set_reg(sys::HV_REG_FPSR, 0).map_err(|e| format!("set FPSR: {e}"))?;
    for q in 0..32u32 {
        let _ = vcpu.set_simd_fp_reg(sys::HV_SIMD_FP_REG_Q0 + q, [0u8; 16]);
    }

    // Reset architectural EL1 control & translation registers cleanly.
    let sys_inits: [(sys::hv_sys_reg_t, u64); 19] = [
        (sys::HV_SYS_REG_SCTLR_EL1, RESET_SCTLR_EL1),
        (sys::HV_SYS_REG_TCR_EL1, 0),
        (sys::HV_SYS_REG_TTBR0_EL1, 0),
        (sys::HV_SYS_REG_TTBR1_EL1, 0),
        (sys::HV_SYS_REG_MAIR_EL1, 0),
        (sys::HV_SYS_REG_AMAIR_EL1, 0),
        (sys::HV_SYS_REG_VBAR_EL1, 0),
        (sys::HV_SYS_REG_CPACR_EL1, 0),
        (sys::HV_SYS_REG_SP_EL0, 0),
        (sys::HV_SYS_REG_SP_EL1, 0),
        (sys::HV_SYS_REG_SPSR_EL1, 0),
        (sys::HV_SYS_REG_ELR_EL1, 0),
        (sys::HV_SYS_REG_ESR_EL1, 0),
        (sys::HV_SYS_REG_FAR_EL1, 0),
        (sys::HV_SYS_REG_PAR_EL1, 0),
        (sys::HV_SYS_REG_CONTEXTIDR_EL1, 0),
        (sys::HV_SYS_REG_TPIDR_EL0, 0),
        (sys::HV_SYS_REG_TPIDR_EL1, 0),
        (sys::HV_SYS_REG_TPIDRRO_EL0, 0),
    ];
    for (reg, val) in sys_inits {
        vcpu.set_sys_reg(reg, val).map_err(|e| format!("set sysreg 0x{reg:x}: {e}"))?;
    }
    let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_MDSCR_EL1, 0);
    let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_CNTKCTL_EL1, 0);
    let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_CNTV_CTL_EL0, 0);
    let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_CNTV_CVAL_EL0, 0);
    let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_CNTP_CTL_EL0, 0);
    let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_CNTP_CVAL_EL0, 0);

    if shadow.el2 {
        super::el2::reset_el2_sys_regs(vcpu, shadow.mpidr)?;
    }

    // Best-effort reset of SME/context (macOS 15.2+) and Pointer Authentication key registers
    // so secondary vCPUs and rebooted vCPUs start with clean SME and PAC state without failing
    // on older macOS versions or hardware where optional registers return an error.
    const OPTIONAL_ZERO_SYS_REGS: [sys::hv_sys_reg_t; 15] = [
        sys::HV_SYS_REG_SMCR_EL1,
        sys::HV_SYS_REG_SMPRI_EL1,
        sys::HV_SYS_REG_TPIDR2_EL0,
        sys::HV_SYS_REG_SCXTNUM_EL0,
        sys::HV_SYS_REG_SCXTNUM_EL1,
        sys::HV_SYS_REG_APIAKEYLO_EL1,
        sys::HV_SYS_REG_APIAKEYHI_EL1,
        sys::HV_SYS_REG_APIBKEYLO_EL1,
        sys::HV_SYS_REG_APIBKEYHI_EL1,
        sys::HV_SYS_REG_APDAKEYLO_EL1,
        sys::HV_SYS_REG_APDAKEYHI_EL1,
        sys::HV_SYS_REG_APDBKEYLO_EL1,
        sys::HV_SYS_REG_APDBKEYHI_EL1,
        sys::HV_SYS_REG_APGAKEYLO_EL1,
        sys::HV_SYS_REG_APGAKEYHI_EL1,
    ];
    for reg in OPTIONAL_ZERO_SYS_REGS {
        let _ = vcpu.set_sys_reg(reg, 0);
    }

    // With Apple's in-kernel GICv3 (`hv_gic`), the framework owns vTimer masking and injects
    // PPI 27 directly; never call `hv_vcpu_set_vtimer_mask(false)` (matching QEMU `hvf.c`).
    vcpu.set_vtimer_offset(vtimer_offset).map_err(|e| format!("set vtimer_offset: {e}"))?;

    // Flush any stale guest TLB entries from prior execution before CPU_OFF.
    if shadow.has_tlbi {
        let _ = vcpu.invalidate_tlb(sys::HV_TLBI_OP_VMALLE1IS, 0);
    }

    // Configure ACTLR_EL1.EnTSO and verify readback.
    if want_tso {
        let latched = vcpu.enable_tso().map_err(|e| format!("enable_tso: {e}"))?;
        if !latched && require_tso {
            return Err("host refused ACTLR_EL1.EnTSO while tso=on is required".to_string());
        }
        shadow.tso_enabled = latched;
    } else {
        let _ = vcpu.disable_tso();
        shadow.tso_enabled = false;
    }

    shadow.oslsr_el1 = OSLSR_EL1_RESET;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    /// What `spawn_with_sync_held` returns, with threads that wait at the gate but have no vCPU, as
    /// a test binary may not create one.
    fn parked(num_vcpus: u32) -> (VcpuManager, VcpuStartGuard) {
        let gate = Arc::new(StartGate::new());
        let handles = (0..num_vcpus)
            .map(|idx| {
                let gate = Arc::clone(&gate);
                let thread = thread::spawn(move || {
                    assert!(gate.wait_turn(idx));
                    assert!(!gate.finish_ok_and_wait_go(), "vCPU {idx} would have run the guest");
                });
                (idx, thread)
            })
            .collect();
        assert_eq!(gate.wait_all_ready(num_vcpus), None);
        let manager = VcpuManager {
            sync: Arc::new(VmSyncState::new(num_vcpus, 0)),
            psci: Arc::new(PsciCoordinator::new(num_vcpus, Arc::new(|| {}))),
            gate: Arc::clone(&gate),
            handles: Mutex::new(handles),
            last_saves: SavesSlot::default(),
        };
        (manager, VcpuStartGuard { gate, released: false })
    }

    /// Fail instead of hanging the whole test run on a deadlock.
    fn ends(what: &str, work: impl FnOnce() + Send + 'static) {
        let (done, ended) = mpsc::channel();
        let worker = thread::spawn(move || {
            work();
            done.send(()).unwrap();
        });
        let waited = ended.recv_timeout(Duration::from_secs(10));
        assert_ne!(waited, Err(mpsc::RecvTimeoutError::Timeout), "{what}: deadlock");
        worker.join().unwrap();
    }

    #[test]
    fn a_start_that_fails_before_the_release_ends_the_parked_vcpus() {
        ends("early return", || {
            let start = |socket: Result<(), String>| -> Result<(), String> {
                let (vcpus, start_guard) = {
                    let (vcpus, start_guard) = parked(4);
                    (Arc::new(vcpus), start_guard)
                };
                let _control_target = Arc::clone(&vcpus);
                socket?;
                start_guard.release();
                Ok(())
            };
            assert!(start(Err("bind".to_string())).is_err());
        });
    }

    #[test]
    fn whoever_ends_the_machine_starts_the_time_limit_for_the_last_saves() {
        use crate::psci::PSCI_0_2_FN_SYSTEM_OFF;

        type End = fn(&PsciCoordinator);
        let by_the_guest: End = |psci| drop(psci.handle_call(0, u64::from(PSCI_0_2_FN_SYSTEM_OFF), 0, 0, 0));
        let by_the_host: End = |psci| psci.request_shutdown(ExitReason::Quit);
        for end in [by_the_guest, by_the_host] {
            let (sync, slot) = (Arc::new(VmSyncState::new(1, 0)), SavesSlot::default());
            let psci = PsciCoordinator::new(1, on_shutdown(sync, Arc::clone(&slot)));
            let saves = LastSaves::nothing();
            assert!(slot.set(Arc::clone(&saves)).is_ok());
            assert!(!saves.is_asked());
            end(&psci);
            assert!(saves.is_asked());
        }
        // Also if the end was asked for before anybody knew what there is to save.
        let (vcpus, start_guard) = parked(1);
        vcpus.request_shutdown(ExitReason::Quit);
        let saves = LastSaves::nothing();
        vcpus.limit_the_end(Arc::clone(&saves));
        assert!(saves.is_asked());
        drop(start_guard);
    }

    #[test]
    fn nobody_finds_the_handle_of_a_vcpu_that_is_being_destroyed() {
        struct Destroyed<'a>(&'a VmSyncState);
        impl Drop for Destroyed<'_> {
            fn drop(&mut self) {
                assert!(self.0.active_vcpu_ids().is_empty());
            }
        }
        let sync = VmSyncState::new(1, 0);
        // As in `vcpu_thread_main`, also when it returns early.
        let _vcpu = Destroyed(&sync);
        let _registered = RegisteredVcpu::new(&sync, 0, 7);
        assert_eq!(sync.active_vcpu_ids(), [7]);
    }

    #[test]
    fn neither_drop_order_of_manager_and_guard_deadlocks() {
        ends("guard first", || {
            let (vcpus, start_guard) = parked(4);
            drop(start_guard);
            drop(Arc::new(vcpus));
        });
        ends("manager first", || {
            let (vcpus, start_guard) = parked(4);
            drop(Arc::new(vcpus));
            drop(start_guard);
        });
        // A tuple drops its first field first.
        ends("both as one value", || drop(parked(4)));
    }
}
