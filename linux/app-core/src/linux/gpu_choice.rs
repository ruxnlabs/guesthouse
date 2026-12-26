// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Whether a Linux machine gets a GPU on this PC, and which card. A start goes by this, and so does what is
//! asked before one, such as a move to the native backend. Only what a start tries out can still cost it the
//! GPU after that, such as making the driver image.

use super::amd::{AmdCard, linux_card, linux_maker};
use super::card::{ForwardedCard, forwarded_card};
use super::forwarding::{amd_problem, forwarding_problem};
use super::gpu_off::{
    GUEST_NO_ALLOW_LIST, GUEST_NO_AMD_CARD, GUEST_NO_FIRMWARE, GUEST_NO_GL, GUEST_NO_NATIVE_GPU,
    GUEST_NO_XE_CARD, GUEST_TURNED_OFF, GpuOff,
};
use super::guest_sources;
use super::layout::ALLOW_LIST;
use crate::context::Context;
use crate::gpu_maker::GpuMaker;
use crate::machine::Machine;
use crate::native_vmm::{firmware_there, native_code, no_own_keys};
use crate::vmm_backend::NativeVmmBinaries;
use std::path::{Path, PathBuf};

/// What the machine is to run on, which need not be what it runs on now.
#[derive(Clone, Copy)]
pub enum RunsOn<'a> {
    Qemu(&'a Path),
    /// Its programs, if they are there.
    Native(Option<&'a NativeVmmBinaries>),
}

#[derive(Debug, PartialEq, Eq)]
pub enum LinuxGpu {
    Off {
        why: GpuOff,
        /// The card is here, and only what the machine is to run on can't give it to the guest.
        card_is_here: bool,
    },
    /// NVIDIA's. With no card the driver can still say best why there is none.
    Nvidia(Option<ForwardedCard>),
    /// An AMD card, or Intel's on xe. The native backend has the worker that serves it.
    Render { maker: GpuMaker, card: AmdCard, worker: Option<PathBuf> },
}

pub fn linux_gpu(context: &Context, machine: &Machine, runs_on: RunsOn) -> LinuxGpu {
    let wanted = machine.gpu_preview && (machine.wants_forwarded_gpu() || machine.own_linux_gpu());
    if !wanted {
        return LinuxGpu::Off { why: GpuOff::new(GUEST_TURNED_OFF, GUEST_TURNED_OFF), card_is_here: false };
    }
    let Some(pci) = machine.amd_card() else { return nvidia(context, machine, runs_on) };
    let card = linux_card(context, pci);
    let worker = match runs_on {
        RunsOn::Qemu(qemu) => amd_problem(qemu).map_or(Ok(None), Err),
        RunsOn::Native(native) => virgl_worker(context, machine, native).map(Some),
    };
    match (worker, card) {
        (Err(why), card) => LinuxGpu::Off { why, card_is_here: card.is_some() },
        (Ok(worker), Some((maker, card))) => LinuxGpu::Render { maker, card, worker },
        (Ok(_), None) => LinuxGpu::Off { why: no_card_at(context, pci), card_is_here: false },
    }
}

fn nvidia(context: &Context, machine: &Machine, runs_on: RunsOn) -> LinuxGpu {
    let card = forwarded_card(context);
    let allow_list = guest_sources(context).join(ALLOW_LIST);
    let problem = match runs_on {
        RunsOn::Qemu(qemu) => forwarding_problem(qemu, &allow_list),
        RunsOn::Native(native) => nvfwd_problem(context, machine, native),
    };
    if let Some(why) = problem {
        return LinuxGpu::Off { why, card_is_here: card.is_some() };
    }
    if !allow_list.exists() {
        let detail = format!("{} is missing, so no call could reach the host.", allow_list.display());
        // No other backend would do without it.
        return LinuxGpu::Off { why: GpuOff::new(GUEST_NO_ALLOW_LIST, detail), card_is_here: false };
    }
    LinuxGpu::Nvidia(card)
}

fn virgl_worker(
    context: &Context,
    machine: &Machine,
    native: Option<&NativeVmmBinaries>,
) -> Result<PathBuf, GpuOff> {
    let worker = native.and_then(|programs| programs.virgl_worker.clone()).ok_or_else(|| {
        GpuOff::new(
            GUEST_NO_GL,
            "guesthouse-virgl-worker was not found beside guesthouse-vmm, so this machine has no Linux GPU \
             on the native backend. Turn off the Linux GPU or use QEMU instead.",
        )
    })?;
    firmware_problem(context, machine).map_or(Ok(worker), Err)
}

fn nvfwd_problem(context: &Context, machine: &Machine, native: Option<&NativeVmmBinaries>) -> Option<GpuOff> {
    if native.is_none_or(|programs| programs.nvfwd_worker.is_none()) {
        return Some(GpuOff::new(
            GUEST_NO_NATIVE_GPU,
            "guesthouse-nvfwd-worker was not found beside guesthouse-vmm, so this machine has no NVIDIA GPU \
             on the native backend. Turn off the Linux GPU or use QEMU instead.",
        ));
    }
    firmware_problem(context, machine)
}

/// Why there is no firmware that the native backend can start this machine from with a GPU.
fn firmware_problem(context: &Context, machine: &Machine) -> Option<GpuOff> {
    let code = native_code(&context.paths.firmware, machine.tpm, true).and_then(firmware_there);
    code.and_then(|_| no_own_keys(Path::new(&machine.vars)))
        .err()
        .map(|why| GpuOff::new(GUEST_NO_FIRMWARE, why.0))
}

fn no_card_at(context: &Context, pci: &str) -> GpuOff {
    match linux_maker(context, pci) {
        GpuMaker::Intel => GpuOff::new(
            GUEST_NO_XE_CARD,
            format!(
                "The Intel card at {pci} isn't on the xe driver now, which a Linux guest's GPU needs. \
                 Choose the GPU again in the machine's settings."
            ),
        ),
        _ => GpuOff::new(
            GUEST_NO_AMD_CARD,
            format!(
                "The AMD card at {pci} isn't in this PC now. Choose the GPU again in the machine's settings."
            ),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::amd::stand_in::fake_render_node;
    use crate::machine::Kind;
    use crate::native_vmm::firmware::secure_boot::tests::with_keys;
    use crate::testing::{Scratch, scratch_context, with_native_backend};
    use crate::vmm_backend::find_native_vmm_binaries;

    #[test]
    fn a_machine_with_secure_boot_on_is_told_before_the_switch_that_its_gpu_stays_off() {
        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        context.drm_class = scratch.path("drm");
        with_native_backend(&scratch, &context);
        context.paths.firmware.code_without_smm = Some(scratch.write("firmware/without-smm.fd", "firmware"));
        let mut native = find_native_vmm_binaries(&context.paths).unwrap();
        native.virgl_worker = Some(scratch.program("bin/guesthouse-virgl-worker", "#!/bin/sh\n"));
        fake_render_node(&scratch, 128, "0000:7c:00.0", "0x1002", 0x13c0);
        let why = |vars: PathBuf| {
            let machine = Machine {
                kind: Kind::Plain,
                linux_gpu: true,
                amd_gpu: "0000:7c:00.0".into(),
                ..Machine::new("amd", "AMD", "/d", &vars.to_string_lossy())
            };
            match linux_gpu(&context, &machine, RunsOn::Native(Some(&native))) {
                LinuxGpu::Off { why, .. } => why.detail,
                _ => String::new(),
            }
        };
        let own_keys = scratch.write("own-keys.fd", with_keys());
        let with_own = why(own_keys);
        assert!(with_own.contains("Secure Boot is on"), "{with_own}");
        assert!(!why(scratch.write("no-keys.fd", vec![0xff; 4096])).contains("Secure Boot"));
    }

    #[test]
    fn missing_native_gpu_workers_offer_clear_ways_out() {
        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        context.drm_class = scratch.path("drm");
        with_native_backend(&scratch, &context);
        let native = find_native_vmm_binaries(&context.paths).unwrap();
        let mut no_workers = native.clone();
        no_workers.virgl_worker = None;
        no_workers.nvfwd_worker = None;

        // NVIDIA Linux guest without nvfwd worker.
        let nvidia_vm =
            Machine { kind: Kind::Plain, linux_gpu: true, ..Machine::new("nv", "NV", "/d", "/v") };
        let LinuxGpu::Off { why, .. } = linux_gpu(&context, &nvidia_vm, RunsOn::Native(Some(&no_workers)))
        else {
            panic!("expected NVIDIA worker refusal");
        };
        assert!(why.detail.contains("guesthouse-nvfwd-worker"), "{}", why.detail);
        assert!(
            why.detail.contains("Turn off the Linux GPU") && why.detail.contains("QEMU"),
            "{}",
            why.detail
        );

        // AMD Linux guest without virgl worker.
        fake_render_node(&scratch, 128, "0000:7c:00.0", "0x1002", 0x13c0);
        let amd_vm = Machine { amd_gpu: "0000:7c:00.0".into(), ..nvidia_vm };
        let LinuxGpu::Off { why, card_is_here } =
            linux_gpu(&context, &amd_vm, RunsOn::Native(Some(&no_workers)))
        else {
            panic!("expected virgl worker refusal");
        };
        assert!(card_is_here);
        assert!(why.detail.contains("guesthouse-virgl-worker"), "{}", why.detail);
        assert!(
            why.detail.contains("Turn off the Linux GPU") && why.detail.contains("QEMU"),
            "{}",
            why.detail
        );
    }
}
