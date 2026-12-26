// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The files the guest's firmware starts from, and its TPM.

use super::*;
use crate::firmware::Firmware;
use crate::firmware::raw_code::{self, MadeCode};

pub(crate) mod secure_boot;

pub(super) fn resolve_fw_cfg_file(path: &Path) -> Result<PathBuf> {
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return fs::canonicalize(path).map_err(|err| {
            Failure(format!(
                "Native guesthouse-vmm could not resolve fw_cfg file '{}': {err}",
                path.display()
            ))
        });
    }
    Ok(path.to_path_buf())
}

/// Validates that a UEFI firmware path is raw (never `.qcow2`) and canonicalizes existing paths
/// (including distro OVMF symlinks) so `guesthouse-vmm`'s `O_NOFOLLOW` open succeeds.
///
/// For read-only `--code` (`allow_sibling_fd = true`), if a `.qcow2` path has an adjacent raw
/// `.fd` sibling that exists and is verified non-qcow2, that sibling is selected and canonicalized.
pub(crate) fn resolve_native_firmware_path(
    path: &Path,
    role: &str,
    allow_sibling_fd: bool,
) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Ok(PathBuf::new());
    }

    let mut candidate = path.to_path_buf();
    if is_qcow2_extension(&candidate) {
        if allow_sibling_fd {
            let sibling = candidate.with_extension("fd");
            if sibling.exists() && !looks_like_qcow2(&sibling) {
                candidate = sibling;
            } else {
                return Err(Failure(format!(
                    "Native guesthouse-vmm requires raw .fd UEFI firmware images, but {role} '{}' is .qcow2 and no raw .fd sibling exists beside it. \
                     Install raw OVMF .fd firmware or use the QEMU backend.",
                    path.display()
                )));
            }
        } else {
            return Err(Failure(format!(
                "Native guesthouse-vmm requires raw .fd UEFI firmware images, but {role} '{}' is .qcow2. \
                 Use the QEMU backend for this machine.",
                path.display()
            )));
        }
    }

    if looks_like_qcow2(&candidate) {
        return Err(Failure(format!(
            "Native guesthouse-vmm requires raw .fd UEFI firmware images, but {role} '{}' has a QCOW2 header (QFI\\xfb). \
             Use the QEMU backend for this machine.",
            candidate.display()
        )));
    }

    // Canonicalize existing files and symlinks so distro OVMF symlinks never trip `O_NOFOLLOW`.
    if fs::symlink_metadata(&candidate).is_ok() {
        let canonical = fs::canonicalize(&candidate).map_err(|err| {
            Failure(format!(
                "Native guesthouse-vmm could not resolve {role} '{}': {err}",
                candidate.display()
            ))
        })?;
        if is_qcow2_extension(&canonical) || looks_like_qcow2(&canonical) {
            return Err(Failure(format!(
                "Native guesthouse-vmm requires raw .fd UEFI firmware images, but {role} '{}' resolves to QCOW2 file '{}'. \
                 Use raw .fd firmware or the QEMU backend.",
                path.display(),
                canonical.display()
            )));
        }
        return Ok(canonical);
    }

    Ok(candidate)
}

const NO_SECURE_BOOT_WITH_LINUX_GPU: &str = "The native backend can't give a Linux machine its GPU together \
    with a TPM and Secure Boot yet. Use the QEMU backend for this machine.";
const NO_FIRMWARE_WITHOUT_SMM: &str = "The native backend can't give a Linux machine its GPU here: that needs \
    UEFI firmware built without SMM, and none was found that goes with the machine's firmware settings. \
    Install your distribution's OVMF package, or use the QEMU backend for this machine.";

const NO_OWN_KEYS_WITH_LINUX_GPU: &str = "Secure Boot is on in this machine's firmware settings, and the native \
    backend can't have it together with a Linux machine's GPU. Use the QEMU backend for this machine, or turn its \
    GPU off.";
const UNREADABLE_QCOW2_KEYS: &str = "This machine's firmware settings are in a qcow2 file that couldn't be \
    checked for Secure Boot keys, and the native backend can't have Secure Boot together with a Linux \
    machine's GPU. Use the QEMU backend for this machine, or turn its GPU off.";
const QEMU_IMG: &str = "qemu-img";

/// What a machine starts from, and the `--smm` that goes with it. The firmware decides that: one that needs
/// SMM hangs without it, and one built without it can't write its settings while the VMM keeps them for SMM.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct NativeFirmware {
    pub(crate) code: PathBuf,
    pub(crate) vars: Option<PathBuf>,
    pub(crate) smm: &'static str,
    /// Where `code` was made for this start.
    pub(crate) made: Option<Arc<MadeCode>>,
}

/// The code a machine starts from. Its GPU's worker maps all of a Linux machine's RAM, which SMM would have to
/// hide parts of, so such a machine takes the firmware without SMM. That has no Secure Boot, which a machine
/// with a TPM must not lose without a word.
pub(crate) fn native_code(firmware: &Firmware, tpm: bool, linux_gpu: bool) -> Result<&Path> {
    match (linux_gpu, tpm) {
        (false, true) => Ok(&firmware.code_secure),
        (false, false) => Ok(&firmware.code),
        (true, true) => Err(Failure::new(NO_SECURE_BOOT_WITH_LINUX_GPU)),
        (true, false) => {
            firmware.code_without_smm.as_deref().ok_or_else(|| Failure::new(NO_FIRMWARE_WITHOUT_SMM))
        }
    }
}

/// Whether `code` is a qcow2 without the same build as a raw `.fd` beside it, as Fedora's 4 MiB firmware is.
/// The settings of a machine that has it are laid out for that build. The distribution's raw 2 MiB one can't go
/// on with them, so the code itself is written again as raw.
fn is_only_qcow2(code: &Path) -> bool {
    is_qcow2_extension(code) && !code.with_extension("fd").exists()
}

/// What the native backend starts `code` from, which has to be there.
pub(crate) fn firmware_there(code: &Path) -> Result<PathBuf> {
    let missing = |code: &Path| Failure(format!("The UEFI firmware {} is missing.", code.display()));
    if is_only_qcow2(code) {
        if !code.is_file() {
            return Err(missing(code));
        }
        raw_code::check(code).map_err(|why| not_raw(code, &why.0))?;
        if program_on_path(QEMU_IMG).is_none() {
            return Err(not_raw(code, &format!("{QEMU_IMG} is missing")));
        }
        return Ok(code.to_path_buf());
    }
    let code = resolve_native_firmware_path(code, "UEFI firmware code", true)?;
    if code.is_file() { Ok(code) } else { Err(missing(&code)) }
}

fn not_raw(code: &Path, why: &str) -> Failure {
    Failure(format!(
        "The native backend needs raw .fd UEFI firmware. {} is a qcow2 and couldn't be written as one: {why}. \
         Use the QEMU backend for this machine.",
        code.display()
    ))
}

/// The raw file a machine starts `code` from, made for this start where the distribution has only a qcow2.
fn code_to_start(code: &Path, run_folder: &Path) -> Result<(PathBuf, Option<Arc<MadeCode>>)> {
    if !is_only_qcow2(code) {
        return Ok((resolve_native_firmware_path(code, "UEFI firmware code", true)?, None));
    }
    firmware_there(code)?;
    let made = raw_code::make(code, run_folder);
    let made = made.map_err(|why| not_raw(code, why.0.trim_end_matches('.')))?;
    Ok((fs::canonicalize(made.path())?, Some(Arc::new(made))))
}

/// The code without SMM, which a Linux machine's GPU needs, would start from the same settings and check nothing
/// that the owner's keys are for.
pub(crate) fn no_own_keys(vars: &Path) -> Result<()> {
    match secure_boot::check(vars) {
        secure_boot::State::Off => Ok(()),
        secure_boot::State::On => Err(Failure::new(NO_OWN_KEYS_WITH_LINUX_GPU)),
        secure_boot::State::UnreadableQcow2 => Err(Failure::new(UNREADABLE_QCOW2_KEYS)),
    }
}

/// Validates both firmware code and vars paths for `plan` (no-op for direct Linux kernel boots).
pub(crate) fn validate_and_resolve_firmware(plan: &VmPlan) -> Result<Option<NativeFirmware>> {
    if matches!(plan.boot, Boot::UbuntuInstall(_)) {
        return Ok(None);
    }
    let linux_gpu =
        matches!(linux_gpu_boot(&plan.boot), Some(UbuntuBoot::WithGpu { .. } | UbuntuBoot::Amd(_)));
    let raw_code = native_code(&plan.firmware, plan.tpm.is_some(), linux_gpu)?;
    let vars = if plan.vars.is_empty() {
        None
    } else {
        Some(resolve_native_firmware_path(Path::new(&plan.vars), "UEFI NVRAM vars", false)?)
    };
    if let Some(vars) = vars.as_deref().filter(|_| linux_gpu) {
        no_own_keys(vars)?;
    }
    let (code, made) = code_to_start(raw_code, &plan.run_folder)?;
    Ok(Some(NativeFirmware { code, vars, smm: if linux_gpu { "off" } else { "on" }, made }))
}

pub(super) fn build_native_tpm(
    plan: &VmPlan,
    binaries: &NativeVmmBinaries,
    jailed: bool,
    may_go_without: bool,
) -> Result<Option<NativeTpmSpec>> {
    let Some(state_dir) = plan.tpm.as_ref() else {
        return Ok(None);
    };
    let run_dir = &plan.run_folder;
    let tpm_dir = run_dir.join(TPM_SUBDIR);
    let socket = tpm_dir.join(TPM_SOCKET);
    let swtpm_log = tpm_dir.join(SWTPM_LOG);
    let log_file = run_dir.join(BUS_SWTPM_LOG);

    // Run `swtpm` foreground (without `--daemon`) with its control socket and internal log inside
    // `<run>/tpm/` so directory-scoped Landlock `Grant::Own` never reaches sibling VMM sockets.
    let raw_swtpm_args = vec![
        "socket".to_owned(),
        "--tpm2".to_owned(),
        "--tpmstate".to_owned(),
        format!("dir={}", state_dir.display()),
        "--ctrl".to_owned(),
        format!("type=unixio,path={}", socket.display()),
        "--terminate".to_owned(),
        "--log".to_owned(),
        format!("file={}", swtpm_log.display()),
    ];
    let swtpm_bin = program_on_path(SWTPM_BINARY).unwrap_or_else(|| PathBuf::from(SWTPM_BINARY));

    if jailed {
        if let Some(helper_bin) = binaries.bus_helper.as_deref() {
            let mut args = vec![
                "swtpm-jail".to_owned(),
                "--detached".to_owned(),
                "--bin".to_owned(),
                swtpm_bin.display().to_string(),
                "--state-dir".to_owned(),
                state_dir.display().to_string(),
                "--sock".to_owned(),
                socket.display().to_string(),
                "--log".to_owned(),
                swtpm_log.display().to_string(),
                "--".to_owned(),
            ];
            args.extend(raw_swtpm_args);
            return Ok(Some(NativeTpmSpec {
                program: helper_bin.to_path_buf(),
                args,
                state_dir: state_dir.clone(),
                socket,
                swtpm_log,
                log_file,
                jailed: true,
            }));
        }
        if plan.jail.is_some()
            && let Some(command) = plan.swtpm_command()
            && let Some((program, rest)) = command.split_first()
            && let Some(sep) = rest.iter().position(|arg| arg == "--")
        {
            let run_str = run_dir.display().to_string();
            let tpm_dir_str = tpm_dir.display().to_string();
            let mut args: Vec<String> = rest[..=sep]
                .iter()
                .map(|arg| if arg == &run_str { tpm_dir_str.clone() } else { arg.clone() })
                .collect();
            args.push(rest.get(sep + 1).cloned().unwrap_or_else(|| swtpm_bin.display().to_string()));
            args.extend(raw_swtpm_args);
            return Ok(Some(NativeTpmSpec {
                program: PathBuf::from(program),
                args,
                state_dir: state_dir.clone(),
                socket,
                swtpm_log,
                log_file,
                jailed: true,
            }));
        }
        if !may_go_without {
            return Err(Failure::new(
                "Native guesthouse-vmm requires guesthouse-bus-helper (swtpm-jail) or guesthouse-jail to confine swtpm; \
                 refusing to start an unjailed TPM unless Start without a jail is enabled.",
            ));
        }
    }

    Ok(Some(NativeTpmSpec {
        program: swtpm_bin,
        args: raw_swtpm_args,
        state_dir: state_dir.clone(),
        socket,
        swtpm_log,
        log_file,
        jailed: false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::amd::AmdCard;
    use crate::slots;
    use crate::testing::{Scratch, scratch_context};
    use std::process::Command;

    fn qcow2(scratch: &Scratch, name: &str, holds: &[u8]) -> PathBuf {
        let raw = scratch.write("as-raw", holds);
        let to = scratch.path(name);
        let mut convert = Command::new(QEMU_IMG);
        convert.args(["convert", "-f", "raw", "-O", "qcow2"]).args([&raw, &to]);
        assert!(convert.status().unwrap().success());
        to
    }

    #[test]
    fn firmware_that_is_only_there_as_a_qcow2_is_started_from_as_raw() {
        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        let vars = scratch.write("vars.fd", vec![0xff; 4096]);
        let machine = Machine {
            kind: Kind::Windows,
            tpm: true,
            ..Machine::new("w", "W", "/w.raw", &vars.to_string_lossy())
        };
        let builds: [Vec<u8>; 2] = [1, 2].map(|build| vec![build; 128 << 10]);
        let code = qcow2(&scratch, "firmware/CODE_4M.secboot.qcow2", &builds[0]);
        // Of the other size, which the machine's settings don't go with.
        scratch.write("firmware/CODE.secboot.fd", vec![9; 64 << 10]);
        context.paths.firmware.code_secure = code.clone();
        assert_eq!(firmware_there(&code).unwrap(), code);

        let started = || {
            let plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
            let firmware = validate_and_resolve_firmware(&plan).unwrap().unwrap();
            assert!(!firmware.code.starts_with(&plan.run_folder), "the VM's helpers can write there");
            firmware
        };
        let first = started();
        assert_eq!((first.smm, first.vars.clone()), ("on", Some(fs::canonicalize(&vars).unwrap())));
        assert_eq!(fs::read(&first.code).unwrap(), builds[0]);
        // The next start takes what the distribution has by then, and leaves a VM that still runs its own.
        let before = fs::File::open(&first.code).unwrap();
        qcow2(&scratch, "firmware/CODE_4M.secboot.qcow2", &builds[1]);
        assert_eq!(fs::read(&started().code).unwrap(), builds[1]);
        assert_eq!(std::io::read_to_string(before).unwrap().into_bytes(), builds[0]);

        fs::remove_file(&code).unwrap();
        assert!(firmware_there(&code).unwrap_err().0.contains("is missing"));
        let plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
        let refused = validate_and_resolve_firmware(&plan).unwrap_err();
        assert!(refused.0.contains("is missing") && !refused.0.contains("QEMU"), "{refused}");
    }

    #[test]
    fn a_linux_machine_whose_owner_has_secure_boot_on_is_not_started_without_it() {
        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        for code in ["code", "code-without-smm"] {
            scratch.write(&format!("firmware/{code}"), "firmware");
        }
        let card = AmdCard {
            pci: "0000:02:00.0".into(),
            render_node: "/dev/dri/renderD128".into(),
            name: "AMD".into(),
            device: 0x13c0,
        };
        let gpu = AmdBoot { maker: GpuMaker::Amd, card, mode: AmdMode::Native, setup_image: None };
        let with_gpu = Boot::OwnLinux { iso: String::new(), gpu: UbuntuBoot::Amd(gpu) };
        let without =
            Boot::OwnLinux { iso: String::new(), gpu: UbuntuBoot::NoGpu { reason_file: PathBuf::new() } };
        let own_keys = scratch.write("own-keys.fd", secure_boot::tests::with_keys());
        let no_keys = scratch.write("no-keys.fd", vec![0xff; 4096]);
        context.paths.firmware.code_secure = scratch.path("not-there");
        let start = |vars: &Path, boot: &Boot| {
            let machine = Machine::new("l", "L", "/l.raw", &vars.to_string_lossy());
            validate_and_resolve_firmware(&VmPlan::new(&context, &machine, boot.clone(), slots::first(), 0))
        };
        let refused = start(&own_keys, &with_gpu).unwrap_err();
        assert!(refused.0.contains("Secure Boot is on"), "{refused}");
        assert_eq!(start(&own_keys, &without).unwrap().unwrap().smm, "on");
        assert_eq!(start(&no_keys, &with_gpu).unwrap().unwrap().smm, "off");
    }

    #[test]
    fn no_own_keys_checks_qcow2_vars_before_switching_to_native() {
        use crate::linux::amd::stand_in::fake_render_node;
        use crate::linux::gpu_choice::{LinuxGpu, RunsOn, linux_gpu};
        use crate::testing::with_native_backend;
        use crate::vmm_backend::find_native_vmm_binaries;

        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        context.drm_class = scratch.path("drm");
        with_native_backend(&scratch, &context);
        context.paths.firmware.code_without_smm = Some(scratch.write("firmware/without-smm.fd", "firmware"));
        let mut native = find_native_vmm_binaries(&context.paths).unwrap();
        native.virgl_worker = Some(scratch.program("bin/guesthouse-virgl-worker", "#!/bin/sh\n"));
        fake_render_node(&scratch, 128, "0000:7c:00.0", "0x1002", 0x13c0);

        let qcow2_on = qcow2(&scratch, "vars-on.qcow2", &secure_boot::tests::with_keys());
        let qcow2_off = qcow2(&scratch, "vars-off.qcow2", &vec![0xff; 4096]);
        let qcow2_bad = scratch.write("vars-bad.qcow2", b"QFI\xfb\x00\x00\x00\x03");

        let check = |vars: &Path| {
            let machine = Machine {
                kind: Kind::Plain,
                linux_gpu: true,
                amd_gpu: "0000:7c:00.0".into(),
                ..Machine::new("amd", "AMD", "/d", &vars.to_string_lossy())
            };
            linux_gpu(&context, &machine, RunsOn::Native(Some(&native)))
        };

        match check(&qcow2_on) {
            LinuxGpu::Off { why, card_is_here: true } => {
                assert!(why.detail.contains("Secure Boot is on"), "{}", why.detail);
            }
            other => panic!("expected Secure Boot refusal for qcow2 with keys, got {other:?}"),
        }
        assert!(matches!(check(&qcow2_off), LinuxGpu::Render { .. }));
        match check(&qcow2_bad) {
            LinuxGpu::Off { why, card_is_here: true } => {
                assert!(why.detail.contains("couldn't be checked for Secure Boot keys"), "{}", why.detail);
            }
            other => panic!("expected fail-closed refusal for unreadable qcow2, got {other:?}"),
        }
    }
}
