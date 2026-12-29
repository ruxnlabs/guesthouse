// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What starting a machine runs: the launch specification and command line of
//! `guesthouse-pvg-host`, the graphics process. Paths here are absolute, so nothing depends on
//! where the agent was started.
//!
//! Keys older versions wrote to `machine.json` for a choice of graphics device (`graphics`,
//! `graphics_device`, `default_graphics_device`, `guest_graphics`, `option_rom`) are ignored.

use crate::extra_disks::DiskController;
use std::path::{Path, PathBuf};

/// The modes the device offers when a machine names none, as in run.sh.
pub const DEFAULT_MODES: [&str; 4] = ["640x480@60", "1024x768@60", "1280x800@60", "1920x1080@60"];

/// The `kind` in `machine.json` that gets a network and a scale.
pub const LINUX: &str = "linux";
/// The `kind` of a machine the app made for Windows.
pub const WINDOWS: &str = "windows";

/// The firmware config file (`fw_cfg`) a Linux guest reads its scale from: `1` or `2`.
pub const SCALE_FILE: &str = "opt/com.ruxn.guesthouse/scale";

/// The firmware config file a Linux guest reads its keyboard's layout from, as XKB names it: the
/// layout, and the variant after a space (`de`, `ch fr`). Only when the Mac's is known.
pub const KEYBOARD_FILE: &str = "opt/com.ruxn.guesthouse/keyboard";

/// Guest stream/serial port names for clipboard, guest agent, and video decode. A Linux guest has
/// each as `/dev/virtio-ports/NAME` (or a Guesthouse-Bus stream channel), and a Windows guest with
/// `vioser` as `\\.\Global\NAME`.
pub const CLIPBOARD_PORT: &str = crate::clipboard::PORT_NAME;
pub const GUEST_AGENT_PORT: &str = crate::guest_channel::PORT_NAME;
pub const VDEC_PORT: &str = "com.ruxn.guesthouse.vdec";
pub(crate) use validate::AGENT_GUEST_SOCKET_NAME;

/// The firmware config file a Linux guest reads its shared folder type and access mode from.
pub const SHARE_FILE: &str = "opt/com.ruxn.guesthouse/share";
/// Relative to the machine's private run folder, the working directory of the VMM and share helper.
pub const WEBDAV_SOCKET: &str = "share.sock";
/// The VirtIO-FS mount tag stays the same for both access modes.
pub const VIRTIOFS_TAG: &str = "guesthouse-fs";

/// The firmware config file a Linux guest learns from that its processors run in x86's memory
/// ordering: `1`, there only when they do. Only then may the guest turn off the ordering FEX makes
/// for x86 programs.
pub const TSO_FILE: &str = "opt/com.ruxn.guesthouse/tso";

mod memory;
mod validate;

pub use memory::{
    BUS_DEFAULT_AUDIO_CHANNELS, BUS_DEFAULT_AUDIO_RATE, BUS_DEFAULT_AUDIO_VOLUME, BUS_DEFAULT_NET_MTU,
    BUS_DEFAULT_NET_QUEUES, BUS_ENV, BUS_SERVICES_ENV, BusServices, COMPACT_HOST_RAM_MB,
    COMPACT_MAX_HOSTMEM_MB, DEFAULT_HOSTMEM_MB, GRAPHICS_FILE, GRAPHICS_KOSM, HOST_MEMORY_RESERVE_MB,
    HOST_SWAP_MB_ENV, HOSTMEM_ENV, INPUT_RING_FILE, INPUT_SOCKET_FILE, INPUT_WAKE_FILE, KOSM_DYLIB,
    KOSM_ROM_FILE, LEGACY_KOSM_BUS_ENV, LEGACY_KOSM_BUS_SERVICES_ENV, MIN_AUTO_HOSTMEM_MB, MemoryBudget,
    budget_for_launch_with_override, bus_services, host_swap_mb_override, kosm_cannot_start,
    resolve_memory_budget,
};
pub(crate) use validate::NATIVE_RUN_SOCKETS;
pub use validate::socket_problem;

/// Whether a machine of this `kind` gets the clipboard's port: the guests there is a helper for.
/// A label of the person's own is a machine the app knows nothing of, and gets nothing.
pub fn has_clipboard_port(kind: &str) -> bool {
    kind == LINUX || kind == WINDOWS
}

/// The scales a guest is started with: 2 for Sharp, 1 for Standard.
pub const SCALES: [u32; 2] = [1, 2];

/// The scale when the app says nothing: Sharp, as the app's own default is.
pub const DEFAULT_SCALE: u32 = 2;

/// The longest socket path macOS takes, less its ending nul.
pub const MAX_SOCKET_PATH: usize = 103;

/// An installer started by the firmware from a kernel handed to the VMM (`--kernel`), with the
/// kernel line the installer needs to run on its own. Ubuntu's installer asks before it writes the
/// disk unless its kernel line says `autoinstall`, and its own boot menu does not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallerBoot {
    pub kernel: PathBuf,
    pub initrd: PathBuf,
    pub command_line: String,
}

/// How a host folder is exposed to the guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareWay {
    /// Forward every stream to the WebDAV helper server in the run folder.
    WebDav { program: PathBuf, key: String, socket: bool, folders: Vec<crate::share::folders::Grant> },
    /// Linux guest, served by `guesthouse-fsd` over Guesthouse-FS.
    VirtioFs { project_files: bool, cache_ms: u32, iothread: bool },
}

/// Shared folder configuration attached to a VM launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedFolder {
    pub path: PathBuf,
    pub read_only: bool,
    pub quarantine: bool,
    pub way: ShareWay,
}

/// An extra raw disk image attached to a VM launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtraDiskLaunch {
    pub path: PathBuf,
    pub read_only: bool,
    pub controller: DiskController,
}

/// What a guest flush asks of the Mac for each writable disk image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DiskFlush {
    /// Ask the host drive to flush its write cache too (`F_FULLFSYNC`).
    Full,
    /// Standard host `fsync` barrier. Keep existing machines on the same path.
    #[default]
    Fsync,
    /// Ignore guest flushes. A crash can corrupt the image.
    None,
}

impl DiskFlush {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Fsync => "fsync",
            Self::None => "none",
        }
    }
}

/// Everything the command line is made of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// `machine.json`'s `kind`: `windows`, `linux`, or a label of the person's own.
    pub kind: String,
    /// The scale a Linux guest draws its desktop at, from the app's Sharp or Standard when it
    /// starts the machine (`SCALES`). Not passed to other guests.
    pub scale: u32,
    /// The Mac's keyboard layout for a Linux guest, as XKB names it (`KEYBOARD_FILE`), when it is
    /// known: set when the machine starts. Not passed to other guests.
    pub keyboard: Option<String>,
    /// Whether host audio output is enabled for this run.
    pub sound: bool,
    /// The person's switch for the machine's sound (`sound` in `machine.json`, on unless turned
    /// off, as on the Linux host).
    pub sound_on: bool,
    /// Whether a Linux or Windows machine's processors run in x86's memory ordering (`--tso 1`),
    /// from `machine.json`'s `tso`. Linux also gets `TSO_FILE` over `fw-cfg` so FEX can leave its
    /// own ordering out; the VMM ends the start if the Mac refuses the mode. Not passed to other
    /// guest kinds.
    pub tso: bool,
    /// Whether the Linux NAT link advertises a larger MTU (32 KiB over Guesthouse-Net).
    pub large_mtu: bool,
    /// Whether a Linux machine enables the memory balloon that gives free guest pages back to the
    /// Mac, from `machine.json`'s `memory_give_back`. Not passed to other guests.
    pub memory_give_back: bool,
    /// Whether opt-in nested virtualization is enabled for a Linux machine, from `machine.json`'s
    /// `nested`. Always `false` for non-Linux.
    pub nested: bool,
    /// Paravirtual host-swap size in MiB for a Linux machine (`ram-swap` block device), from
    /// `machine.json`'s `host_swap_mb` or `GUESTHOUSE_HOST_SWAP_MB`. Always `0` for non-Linux.
    pub host_swap_mb: u64,
    /// Whether the machine attaches the Guesthouse-Bus PCIe hub (`guesthouse-bus-pci`) alongside `pvg-fwd`.
    pub guesthouse_bus: bool,
    /// Which Guesthouse-Bus services are active on `guesthouse-bus-pci` when `guesthouse_bus` is true.
    pub bus_services: BusServices,
    /// Optional sibling `guesthouse-fsd` binary path used when Guesthouse-FS is active.
    pub bus_fs_bin: Option<PathBuf>,
    /// Kosmodrom's option ROM (`KOSM_ROM_FILE`), where there is one.
    pub kosm_rom: Option<PathBuf>,
    /// Size in MiB of Kosmodrom's BAR 2 shared hostmem aperture for Linux machines (`0` disables
    /// it; never emitted for Windows).
    pub hostmem_mb: u64,
    pub cores: u32,
    pub memory_mb: u64,
    pub disk: PathBuf,
    pub disk_flush: DiskFlush,
    /// Use VirtIO block for a Linux machine's main boot disk instead of NVMe.
    pub system_disk_virtio: bool,
    pub firmware_code: PathBuf,
    pub firmware_vars: PathBuf,
    pub stick: Option<PathBuf>,
    /// Linux installed from a custom ISO, with an interactive serial console.
    pub manual_linux: bool,
    /// An installer disc to boot from, while a machine is being installed.
    pub installer: Option<PathBuf>,
    /// Boot the disk before the installer's disc: a Linux restarts, which may have been installed.
    pub disk_first: bool,
    /// The user's removable CD. Never a setup disc and never first in the boot order.
    pub disc: Option<PathBuf>,
    /// The answers the installer reads, on a disc of their own.
    pub answer_disc: Option<PathBuf>,
    /// The installer's kernel, when the installer disc is not to be booted by its own menu.
    pub installer_boot: Option<InstallerBoot>,
    pub modes: Vec<String>,
    /// The bootstrap name the device publishes its frames under.
    pub frame_name: String,
    /// The machine's run folder: sockets, the log and the pid file.
    pub run_dir: PathBuf,
    /// The VMM control socket (`<run_dir>/vmm.sock`) the agent controls the machine through.
    pub control_socket: PathBuf,
    /// The clipboard's port of a Linux or Windows machine, as a socket the app's window connects to.
    pub clipboard_socket: PathBuf,
    /// The guest agent's stream/serial port of a Linux or Windows machine (`run_dir/agent.sock`).
    pub guest_agent_socket: PathBuf,
    /// Dedicated, private connection to the interactive Windows session, when enabled.
    pub app_windows_socket: Option<PathBuf>,
    /// Where `guesthouse-vmm`'s `pvg-fwd` device finds `guesthouse-pvg-host`, and the socket that
    /// process is controlled and asked its `status` through.
    pub host_socket: PathBuf,
    pub host_control: PathBuf,
    /// Shared folder exposed to the guest for this run, if configured.
    pub shared_folder: Option<SharedFolder>,
    /// Extra virtual disks attached after the main system disk.
    pub extra_disks: Vec<ExtraDiskLaunch>,
    /// Networking mode, port forwards, and optional custom MAC.
    pub network: crate::network::NetworkSettings,
    /// Persistent `swtpm` state directory inside the machine folder, when vTPM 2.0 is enabled.
    pub tpm_state: Option<PathBuf>,
    /// Unix socket for `guesthouse-vmm` <-> `swtpm`, inside `run_dir`.
    pub tpm_socket: Option<PathBuf>,
    /// Whether to boot using Secure Boot firmware (`edk2-aarch64-secure-code.fd`).
    pub secure_boot: bool,
    /// Preferred VMM backend from `machine.json` (`"auto"` or `"guesthouse-vmm"`; legacy `"qemu"`
    /// loads as `Auto`).
    pub vmm: crate::vmm::VmmPreference,
    /// Per-VM HDR override (`None` follows Mac display capability, `Some(true)` forces on, `Some(false)` forces off).
    pub hdr: Option<bool>,
}

pub(crate) fn share_env(share: &SharedFolder, key: &str, run_dir: &Path) -> Vec<(&'static str, String)> {
    let access = if share.read_only {
        guesthouse_share_core::Access::ReadOnly
    } else {
        guesthouse_share_core::Access::ReadWrite
    };
    let mut policy = access.word().to_owned();
    if share.quarantine {
        policy.push_str("-quarantine");
    }
    let mut env = crate::environment::share(&share.path, key, &policy);
    env.push((
        "SHARE_DRIVE_STATUS",
        run_dir.join(guesthouse_share_core::drive::STATUS).display().to_string(),
    ));
    env
}

/// Rewrites each `WxH@R` entry in `modes` to advertise `refresh_hz` (clamped to `1..=240`),
/// preserving any string that does not contain `@`.
pub fn modes_at_refresh(modes: &[String], refresh_hz: u16) -> Vec<String> {
    let hz = crate::screen_size::clamp_refresh_hz(u32::from(refresh_hz));
    modes
        .iter()
        .map(|mode| match mode.split_once('@') {
            Some((size, _)) => format!("{size}@{hz}"),
            None => mode.clone(),
        })
        .collect()
}

/// The arguments for `guesthouse-pvg-host`. The picture goes to the app through the frames it
/// publishes under the machine's name.
pub fn host_args(launch: &Launch) -> Vec<String> {
    let mut args = vec![
        "--socket".into(),
        launch.host_socket.display().to_string(),
        "--control".into(),
        launch.host_control.display().to_string(),
        "--frames".into(),
        launch.frame_name.clone(),
        "--modes".into(),
        launch.modes.join(","),
    ];
    match launch.hdr {
        Some(true) => args.extend(["--hdr".into(), "on".into()]),
        Some(false) => args.extend(["--hdr".into(), "off".into()]),
        None => {}
    }
    args
}

#[cfg(test)]
#[path = "launch/tests.rs"]
mod tests;
