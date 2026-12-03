// SPDX-License-Identifier: GPL-2.0-or-later
//! What starting a machine runs: the QEMU command line for a Windows guest with QEMU's own
//! graphics device and frame export, the same one `win/run.sh` builds for `WIN_PVG=qemu
//! WIN_RAMFB=no WIN_RMHOST=NAME`. Where the lab script is given a run folder and changes into
//! it, the paths here are absolute, so nothing depends on where the agent was started.
//!
//! The guarded path (`WIN_PVG=host`) runs the device in `guesthouse-pvg-host`, a process of its
//! own, and QEMU forwards to it through `pvg-fwd` over shared guest memory. `host_args` is the
//! process's command line and `qemu_args` makes QEMU's for either path, by `Launch::graphics`.
//! Lines of run.sh that are only for debugging (the `-trace` options) are left out.
//!
//! A Linux machine (`kind` `linux`) gets four things more: QEMU's user-mode network with a
//! virtio card, which its packages come over; its clock in UTC, as Linux keeps it; the scale its
//! desktop should draw at, as a firmware file the guest reads (`SCALE_FILE`); and a sound card
//! (`SOUND_CARD`). A Windows machine's line is run.sh's, plus the relative mouse that both kinds
//! have beside the tablet, for games (`RELATIVE_MOUSE`). Both get the clipboard's port last.
//! A Linux machine whose `machine.json` asks for it runs its processors in x86's memory
//! ordering (`Launch::tso`), and is told so (`TSO_FILE`). One whose `machine.json` names its way to
//! the GPU is told that last (`guest_graphics::FILE`).

use crate::guest_graphics::{FILE as GUEST_GRAPHICS_FILE, VALUES as GUEST_GRAPHICS};
use guesthouse_basics::text::qemu_value;
use std::path::{Path, PathBuf};

/// The modes the device offers when a machine names none, as in run.sh.
pub const DEFAULT_MODES: [&str; 4] = ["640x480@60", "1024x768@60", "1280x800@60", "1920x1080@60"];

/// The `kind` in `machine.json` that gets a network and a scale.
pub const LINUX: &str = "linux";
/// The `kind` of a machine the app made for Windows.
pub const WINDOWS: &str = "windows";

/// A Linux machine's network card, on QEMU's user-mode network. With no option ROM: the
/// firmware has no use for booting from the network, and QEMU then needs no `efi-virtio.rom`
/// from its data folder, which a QEMU copied out of its build folder does not find.
pub const NETWORK_DEVICE: &str = "virtio-net-pci,netdev=net,romfile=";
/// QEMU's own NAT, with the Mac's loopback out of the guest's reach: 10.0.2.2 leads to no service on
/// it. `host-loopback=off` is in qemu/mac/patches/0007-host-loopback.patch.
pub const NETWORK: &str = "user,id=net,host-loopback=off";

/// The firmware file (QEMU's `-fw_cfg`) a Linux guest reads its scale from: `1` or `2`.
pub const SCALE_FILE: &str = "opt/com.ruxn.guesthouse/scale";

/// The firmware file a Linux guest reads its keyboard's layout from, as XKB names it: the layout,
/// and the variant after a space (`de`, `ch fr`). Only when the Mac's is known.
pub const KEYBOARD_FILE: &str = "opt/com.ruxn.guesthouse/keyboard";

/// The clipboard's port: a serial port of virtio's with this name, which the Mac has as a socket
/// in the run folder (`clipboard`). A Linux guest has it as `/dev/virtio-ports/NAME`, a Windows
/// guest with virtio-win's serial driver (`vioser`) as `\\.\Global\NAME`.
pub const PORTS_DEVICE: &str = "virtio-serial-pci,id=ports";
pub const CLIPBOARD_PORT: &str = crate::clipboard::PORT_NAME;

/// The firmware file a Linux guest learns from that its processors run in x86's memory ordering:
/// `1`, there only when they do. Only then may the guest turn off the ordering FEX makes for x86
/// programs.
pub const TSO_FILE: &str = "opt/com.ruxn.guesthouse/tso";

/// QEMU's accelerator, and the same with every processor in the Mac's TSO mode, x86's ordering of
/// loads and stores (qemu/mac/patches/0013-hvf-tso.patch).
pub const ACCEL: &str = "hvf";
pub const ACCEL_TSO: &str = "hvf,tso=on";

/// A machine's second pointer, for games (Linux and Windows both have a stock driver for it): a game that holds the pointer reads how far it
/// moved, which the tablet cannot say. The window sends it motion while it has taken the pointer
/// (`input`), and the tablet has the pointer the rest of the time.
pub const RELATIVE_MOUSE: &str = "usb-mouse";

/// Whether a machine of this `kind` gets the clipboard's port: the guests there is a helper for.
/// A label of the person's own is a machine the app knows nothing of, and gets nothing.
pub fn has_clipboard_port(kind: &str) -> bool {
    kind == LINUX || kind == WINDOWS
}

/// A Linux machine's sound card and what is plugged into it, as the Linux host gives a machine:
/// Intel's HD Audio with a line out and no input, so nothing ever asks for the Mac's microphone.
pub const SOUND_CARD: &str = "ich9-intel-hda";
pub const SOUND_OUTPUT: &str = "hda-output";

/// QEMU's sound through the Mac's own, for a QEMU built with it (`qemu/mac/build.sh`).
pub const SOUND_BACKEND: &str = "coreaudio";

/// The system's serial number in the firmware's tables while a Linux machine has its answers: what
/// cloud-init reads as "the seed is NoCloud's".
pub const NOCLOUD_SMBIOS: &str = "type=1,serial=ds=nocloud";

/// The scales a guest is started with: 2 for Sharp, 1 for Standard.
pub const SCALES: [u32; 2] = [1, 2];

/// The scale when the app says nothing: Sharp, as the app's own default is.
pub const DEFAULT_SCALE: u32 = 2;

/// The longest socket path macOS takes, less its ending nul.
pub const MAX_SOCKET_PATH: usize = 103;

/// Where a machine's graphics device lives.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Graphics {
    /// In `guesthouse-pvg-host`, a process of its own behind a guard, which QEMU forwards to.
    /// What a machine gets unless it says otherwise.
    #[default]
    Guarded,
    /// QEMU's own device, inside QEMU. Kept for comparison and for tests.
    Qemu,
}

impl Graphics {
    pub fn name(self) -> &'static str {
        match self {
            Graphics::Guarded => "guarded",
            Graphics::Qemu => "qemu",
        }
    }

    pub fn from_name(name: &str) -> Option<Graphics> {
        match name {
            "guarded" => Some(Graphics::Guarded),
            "qemu" => Some(Graphics::Qemu),
            _ => None,
        }
    }
}

/// An installer started by the firmware from a kernel QEMU hands it (`-kernel`), with the kernel
/// line the installer needs to run on its own. Ubuntu's installer asks before it writes the disk
/// unless its kernel line says `autoinstall`, and its own boot menu does not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallerBoot {
    pub kernel: PathBuf,
    pub initrd: PathBuf,
    pub command_line: String,
}

/// Everything the command line is made of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub graphics: Graphics,
    /// `machine.json`'s `kind`: `windows`, `linux`, or a label of the person's own.
    pub kind: String,
    /// The scale a Linux guest draws its desktop at, from the app's Sharp or Standard when it
    /// starts the machine (`SCALES`). Not passed to other guests.
    pub scale: u32,
    /// The Mac's keyboard layout for a Linux guest, as XKB names it (`KEYBOARD_FILE`), when it is
    /// known: set when the machine starts. Not passed to other guests.
    pub keyboard: Option<String>,
    /// Whether the QEMU that runs a Linux machine can play on the Mac (`SOUND_BACKEND`), which
    /// the agent asks it when the machine starts. The guest has its sound card either way; with
    /// a QEMU that cannot play, what it plays goes nowhere.
    pub sound: bool,
    /// The person's switch for the machine's sound (`sound` in `machine.json`, on unless turned
    /// off, as on the Linux host). Off, the card is still there and plays into nothing, as with a
    /// QEMU that cannot play.
    pub sound_on: bool,
    /// Whether a Linux machine's processors run in x86's memory ordering (`ACCEL_TSO`), from
    /// `machine.json`'s `tso`; the agent turns it off again when its QEMU does not know the option.
    /// Not passed to other guests.
    pub tso: bool,
    /// A Linux machine's way to the GPU, `pvg` or `kosm` (`guest_graphics::VALUES`), from
    /// `machine.json` or the app's start. None tells the guest nothing. Not passed to other guests.
    pub guest_graphics: Option<String>,
    pub cores: u32,
    pub memory_mb: u64,
    pub disk: PathBuf,
    pub firmware_code: PathBuf,
    pub firmware_vars: PathBuf,
    pub stick: Option<PathBuf>,
    /// An installer disc to boot from, while a machine is being installed.
    pub installer: Option<PathBuf>,
    /// The answers the installer reads, on a disc of their own.
    pub answer_disc: Option<PathBuf>,
    /// The installer's kernel, when the installer disc is not to be booted by its own menu.
    pub installer_boot: Option<InstallerBoot>,
    pub option_rom: Option<PathBuf>,
    pub modes: Vec<String>,
    /// The bootstrap name the device publishes its frames under.
    pub frame_name: String,
    /// The machine's run folder: sockets, the log and the pid file.
    pub run_dir: PathBuf,
    /// The QMP socket the agent controls the machine through.
    pub control_socket: PathBuf,
    /// The QMP socket the app's input goes to.
    pub input_socket: PathBuf,
    /// A QMP socket for the screen sharing process. A QMP socket takes one client at a time, so
    /// it cannot be the app's input socket: viewing from another device would lock the app's
    /// own window out of the keyboard, or the other way round.
    pub remote_socket: PathBuf,
    /// The clipboard's port of a Linux or Windows machine, as a socket the app's window connects to.
    pub clipboard_socket: PathBuf,
    /// Guarded path: where QEMU's `pvg-fwd` finds the graphics process, and the socket that
    /// process is controlled and asked its `status` through.
    pub host_socket: PathBuf,
    pub host_control: PathBuf,
}

/// Why a socket cannot live at one of `sockets`, if one is too long for a socket address.
pub fn socket_problem(sockets: &[&Path]) -> Option<String> {
    sockets.iter().find(|socket| socket.as_os_str().len() > MAX_SOCKET_PATH).map(|socket| {
        format!("{} is too long for a socket; give the machine's folder a shorter name", socket.display())
    })
}

impl Launch {
    /// Why this cannot be started as it stands, if it cannot.
    pub fn problem(&self) -> Option<String> {
        let mut sockets = vec![&self.control_socket, &self.input_socket, &self.remote_socket];
        if has_clipboard_port(&self.kind) {
            sockets.push(&self.clipboard_socket);
        }
        if self.graphics == Graphics::Guarded {
            sockets.extend([&self.host_socket, &self.host_control]);
        }
        let sockets: Vec<&Path> = sockets.into_iter().map(PathBuf::as_path).collect();
        if let Some(problem) = socket_problem(&sockets) {
            return Some(problem);
        }
        if let Some(problem) = self.guest_graphics.as_deref().and_then(crate::guest_graphics::problem) {
            return Some(problem);
        }
        for (what, file) in [
            ("disk image", &self.disk),
            ("firmware code", &self.firmware_code),
            ("firmware variables", &self.firmware_vars),
        ] {
            if !file.exists() {
                return Some(format!("the {what} {} is not there", file.display()));
            }
        }
        None
    }
}

/// The arguments for QEMU, in run.sh's order.
pub fn qemu_args(launch: &Launch) -> Vec<String> {
    let mut args = Vec::new();
    let mut add = |items: &[&str]| args.extend(items.iter().map(|item| item.to_string()));
    let path = |path: &Path| path.display().to_string();
    // A path inside one of QEMU's `key=value,...` options, where a comma would end it.
    let value = |path: &Path| qemu_value(&path.display().to_string());

    if launch.graphics == Graphics::Guarded {
        // Shared guest memory, which the graphics process maps too. run.sh puts these first,
        // before its own plain `-M virt`, which QEMU merges with this one.
        add(&["-M", "virt,memory-backend=ram"]);
        add(&["-object", &format!("memory-backend-shm,id=ram,size={}M", launch.memory_mb)]);
    }
    // Only a Linux machine has its scale as a file for the guest to read, and its processors in
    // x86's ordering when it asks.
    let linux = launch.kind == LINUX;
    let tso = linux && launch.tso;
    add(&["-M", "virt", "-accel", if tso { ACCEL_TSO } else { ACCEL }, "-cpu", "host"]);
    add(&["-m", &launch.memory_mb.to_string()]);
    add(&["-smp", &launch.cores.to_string()]);
    add(&["-drive", &format!("if=pflash,format=raw,readonly=on,file={}", value(&launch.firmware_code))]);
    add(&["-drive", &format!("if=pflash,format=raw,file={}", value(&launch.firmware_vars))]);
    add(&["-display", "none"]);
    add(&["-qmp", &format!("unix:{},server,nowait", value(&launch.control_socket))]);
    // QEMU takes all after `file:` as the path, commas too.
    add(&["-serial", &format!("file:{}", path(&launch.run_dir.join("serial.log")))]);
    // Every guest gets QEMU's user-mode NAT on virtio-net-pci (host loopback blocked).
    // Linux has an inbox virtio-net driver; Windows installs WHQL-signed NetKVM at first logon,
    // which also keeps Windows 11 OOBE offline so unattended local-account setup stays fast.
    let linux = launch.kind == LINUX;
    add(&["-netdev", NETWORK, "-device", NETWORK_DEVICE]);
    // Windows keeps the clock in local time, Linux in UTC.
    add(&["-rtc", if linux { "base=utc" } else { "base=localtime" }]);
    if linux {
        add(&["-fw_cfg", &format!("name={SCALE_FILE},string={}", launch.scale)]);
        if let Some(keyboard) = &launch.keyboard {
            add(&["-fw_cfg", &format!("name={KEYBOARD_FILE},string={}", qemu_value(keyboard))]);
        }
        if tso {
            add(&["-fw_cfg", &format!("name={TSO_FILE},string=1")]);
        }
        // Only a value the guest takes: `problem` refuses the start for any other.
        if let Some(way) = launch.guest_graphics.as_deref().filter(|way| GUEST_GRAPHICS.contains(way)) {
            add(&["-fw_cfg", &format!("name={GUEST_GRAPHICS_FILE},string={way}")]);
        }
    }
    add(&["-device", "qemu-xhci,id=xhci", "-device", "usb-kbd", "-device", "usb-tablet"]);
    add(&["-device", RELATIVE_MOUSE]);
    if linux {
        // The card is there whether or not this QEMU can play, so a machine's devices do not
        // change with the QEMU it is started by.
        let (backend, id) = if launch.sound { (SOUND_BACKEND, "sound") } else { ("none", "silent") };
        add(&["-audiodev", &format!("{backend},id={id}")]);
        add(&["-device", SOUND_CARD, "-device", &format!("{SOUND_OUTPUT},audiodev={id}")]);
    }
    add(&["-drive", &format!("if=none,id=hd,format=raw,file={},discard=unmap", value(&launch.disk))]);
    add(&["-device", "nvme,drive=hd,serial=win0,bootindex=1"]);
    // No ramfb: Windows draws into the PV device's own framebuffer.
    // The installer boots first, as run.sh's WIN_ISO does; the answers are a second disc.
    if let Some(installer) = &launch.installer {
        add(&[
            "-drive",
            &format!("if=none,id=cd,format=raw,media=cdrom,readonly=on,file={}", value(installer)),
        ]);
        add(&["-device", "usb-storage,drive=cd,bootindex=0"]);
        // Windows' own USB storage driver reads the disc at well under 1 MB/s here, so Setup's
        // copy took most of an hour; the firmware boots from the USB disc quickly, and has no SATA
        // driver to boot from anything else. So Windows gets the same file again as a SATA CD,
        // which its built-in AHCI driver reads at about 80 MB/s, and Setup copies from that one:
        // on an M5 Max the copy took two minutes.
        if launch.kind != LINUX {
            add(&[
                "-drive",
                &format!("if=none,id=cd-sata,format=raw,media=cdrom,readonly=on,file={}", value(installer)),
            ]);
            add(&["-device", "ich9-ahci,id=sata", "-device", "ide-cd,drive=cd-sata,bus=sata.0"]);
        }
    }
    // The firmware starts a kernel it is handed before it looks at any disk.
    if let Some(boot) = &launch.installer_boot {
        add(&["-kernel", &path(&boot.kernel), "-initrd", &path(&boot.initrd)]);
        add(&["-append", &boot.command_line]);
    }
    if let Some(answers) = &launch.answer_disc {
        add(&[
            "-drive",
            &format!("if=none,id=answers,format=raw,media=cdrom,readonly=on,file={}", value(answers)),
        ]);
        add(&["-device", "usb-storage,drive=answers"]);
        // A Linux guest's cloud-init decides early in the start whether it has a seed, before a
        // USB disc is there, and turns itself off when it finds none (Debian's cloud image does).
        // The firmware's serial number says it is NoCloud's; cloud-init then finds the disc.
        if linux {
            add(&["-smbios", NOCLOUD_SMBIOS]);
        }
    }
    if let Some(stick) = &launch.stick {
        add(&["-drive", &format!("if=none,id=stick,format=raw,file={}", value(stick))]);
        add(&["-device", "usb-storage,drive=stick,removable=on"]);
    }
    add(&["-qmp", &format!("unix:{},server,nowait", value(&launch.input_socket))]);
    // Always there, so the screen can be shared with a machine that is already running. With
    // nobody connected it costs nothing.
    add(&["-qmp", &format!("unix:{},server,nowait", value(&launch.remote_socket))]);
    match launch.graphics {
        Graphics::Qemu => add(&["-device", &graphics_device(launch)]),
        Graphics::Guarded => add(&["-device", &forwarding_device(launch)]),
    }
    // Last, so that every device a machine had before this keeps its place on the bus: Windows
    // ties a device's drivers and settings to the slot it found it in.
    if has_clipboard_port(&launch.kind) {
        add(&["-device", PORTS_DEVICE]);
        let socket = value(&launch.clipboard_socket);
        add(&["-chardev", &format!("socket,id=clipboard,path={socket},server=on,wait=off")]);
        add(&["-device", &format!("virtserialport,chardev=clipboard,name={CLIPBOARD_PORT}")]);
    }
    args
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

/// The arguments for `guesthouse-pvg-host`, in run.sh's order. No `--window`: the picture goes
/// to the app through the frames it publishes under the machine's name.
pub fn host_args(launch: &Launch) -> Vec<String> {
    vec![
        "--socket".into(),
        launch.host_socket.display().to_string(),
        "--control".into(),
        launch.host_control.display().to_string(),
        "--frames".into(),
        launch.frame_name.clone(),
        "--modes".into(),
        launch.modes.join(","),
    ]
}

/// QEMU's end of the guarded path: it forwards the device's registers and interrupts to the
/// graphics process, whose socket it names.
fn forwarding_device(launch: &Launch) -> String {
    let value = |path: &Path| qemu_value(&path.display().to_string());
    let mut device = format!("pvg-fwd,id=pvg,socket={}", value(&launch.host_socket));
    if let Some(rom) = &launch.option_rom {
        device += &format!(",romfile={}", value(rom));
    }
    device
}

/// The PV device as the JSON form of `-device`, with its properties in run.sh's order.
fn graphics_device(launch: &Launch) -> String {
    let text = |value: &str| serde_json::to_string(value).expect("a string is JSON");
    let modes: Vec<String> = launch.modes.iter().map(|mode| text(mode)).collect();
    let mut device =
        format!(r#"{{"driver":"apple-gfx-pci","id":"pvg","display-modes":[{}]"#, modes.join(","));
    if let Some(rom) = &launch.option_rom {
        device += &format!(r#","romfile":{}"#, text(&rom.display().to_string()));
    }
    device += &format!(r#","frame-export":{}}}"#, text(&launch.frame_name));
    device
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch() -> Launch {
        Launch {
            kind: "windows".into(),
            scale: DEFAULT_SCALE,
            keyboard: None,
            sound: false,
            sound_on: true,
            tso: false,
            guest_graphics: None,
            cores: 4,
            memory_mb: 6144,
            disk: "/m/win/win.img".into(),
            firmware_code: "/m/win/code.fd".into(),
            firmware_vars: "/m/win/vars.fd".into(),
            stick: None,
            installer: None,
            answer_disc: None,
            installer_boot: None,
            option_rom: Some("/m/win/pvgfb.rom".into()),
            modes: vec!["1024x768@60".into()],
            frame_name: "guesthouse.win".into(),
            run_dir: "/s/Run/win".into(),
            control_socket: "/s/Run/win/qmp.sock".into(),
            input_socket: "/s/Run/win/input.sock".into(),
            remote_socket: "/s/Run/win/remote.sock".into(),
            clipboard_socket: "/s/Run/win/clip.sock".into(),
            graphics: Graphics::Qemu,
            host_socket: "/s/Run/win/host.sock".into(),
            host_control: "/s/Run/win/control.sock".into(),
        }
    }

    fn guarded() -> Launch {
        Launch { graphics: Graphics::Guarded, ..launch() }
    }

    /// The clipboard's port, which a Windows or Linux machine gets after everything run.sh has.
    const CLIPBOARD_PORT_ARGS: [&str; 6] = [
        "-device",
        "virtio-serial-pci,id=ports",
        "-chardev",
        "socket,id=clipboard,path=/s/Run/win/clip.sock,server=on,wait=off",
        "-device",
        "virtserialport,chardev=clipboard,name=com.ruxn.guesthouse.clipboard",
    ];

    fn with_clipboard_port<T: ToString>(run_sh: &[T]) -> Vec<String> {
        let mut line: Vec<String> = run_sh.iter().map(ToString::to_string).collect();
        line.extend(CLIPBOARD_PORT_ARGS.map(String::from));
        line
    }

    /// What run.sh passes for `WIN_PVG=host WIN_RMHOST=guesthouse.win WIN_MODES=1024x768@60
    /// WIN_ROM=/m/win/pvgfb.rom` with `-m 6144 -smp 4`: the same as the QEMU path from the
    /// second `-M` to the input sockets, with the shared memory first and `pvg-fwd` last in
    /// place of `apple-gfx-pci`, and the sockets made absolute.
    fn expected_guarded_like_run_sh() -> Vec<String> {
        let mut want: Vec<String> = expected_like_run_sh().iter().map(|a| a.to_string()).collect();
        want.pop();
        want.push("pvg-fwd,id=pvg,socket=/s/Run/win/host.sock,romfile=/m/win/pvgfb.rom".into());
        let mut first: Vec<String> =
            ["-M", "virt,memory-backend=ram", "-object", "memory-backend-shm,id=ram,size=6144M"]
                .iter()
                .map(|a| a.to_string())
                .collect();
        first.extend(want);
        first
    }

    #[test]
    fn the_guarded_qemu_line_matches_run_sh_argument_by_argument() {
        let got = qemu_args(&guarded());
        let want = with_clipboard_port(&expected_guarded_like_run_sh());
        for (index, (got, want)) in got.iter().zip(&want).enumerate() {
            assert_eq!(got, want, "argument {index}");
        }
        assert_eq!(got.len(), want.len());
        // Nothing of QEMU's own device is left, and no frame export on QEMU.
        assert!(!got.iter().any(|a| a.contains("apple-gfx") || a.contains("frame-export")));
    }

    #[test]
    fn the_graphics_process_gets_its_sockets_frame_name_and_modes_as_run_sh_gives_them() {
        let mut launch = guarded();
        launch.modes = vec!["1024x768@60".into(), "640x480@60".into()];
        assert_eq!(
            host_args(&launch),
            [
                "--socket",
                "/s/Run/win/host.sock",
                "--control",
                "/s/Run/win/control.sock",
                "--frames",
                "guesthouse.win",
                "--modes",
                "1024x768@60,640x480@60"
            ]
        );
        assert!(!host_args(&launch).contains(&"--window".to_string()));
    }

    #[test]
    fn without_an_option_rom_pvg_fwd_has_no_romfile_and_the_graphics_sockets_count_for_length() {
        let mut plain = guarded();
        plain.option_rom = None;
        let device = qemu_args(&plain).into_iter().find(|arg| arg.starts_with("pvg-fwd")).unwrap();
        assert_eq!(device, "pvg-fwd,id=pvg,socket=/s/Run/win/host.sock");
        let mut long = guarded();
        long.host_control = PathBuf::from("/x".repeat(60));
        assert!(long.problem().unwrap().contains("too long"));
        // On the QEMU path that socket is not used, so its length does not matter.
        long.graphics = Graphics::Qemu;
        assert!(long.problem().unwrap().contains("is not there"));
    }

    /// What run.sh passes for `WIN_PVG=qemu WIN_RAMFB=no WIN_RMHOST=guesthouse.win
    /// WIN_MODES=1024x768@60 WIN_ROM=/m/win/pvgfb.rom` with `-m 6144 -smp 4`, read off its lines
    /// in order, with its relative names (qmp.sock, serial.log, rmhost-qmp.sock) made absolute
    /// as above. The trace options it adds for debugging (`-trace 'apple_gfx*' -D trace.log`)
    /// are left out on purpose. The app's Windows machine has the clipboard's port after these.
    fn expected_like_run_sh() -> Vec<&'static str> {
        vec![
            "-M",
            "virt",
            "-accel",
            "hvf",
            "-cpu",
            "host",
            "-m",
            "6144",
            "-smp",
            "4",
            "-drive",
            "if=pflash,format=raw,readonly=on,file=/m/win/code.fd",
            "-drive",
            "if=pflash,format=raw,file=/m/win/vars.fd",
            "-display",
            "none",
            "-qmp",
            "unix:/s/Run/win/qmp.sock,server,nowait",
            "-serial",
            "file:/s/Run/win/serial.log",
            "-netdev",
            "user,id=net,host-loopback=off",
            "-device",
            "virtio-net-pci,netdev=net,romfile=",
            "-rtc",
            "base=localtime",
            "-device",
            "qemu-xhci,id=xhci",
            "-device",
            "usb-kbd",
            "-device",
            "usb-tablet",
            "-device",
            "usb-mouse",
            "-drive",
            "if=none,id=hd,format=raw,file=/m/win/win.img,discard=unmap",
            "-device",
            "nvme,drive=hd,serial=win0,bootindex=1",
            "-qmp",
            "unix:/s/Run/win/input.sock,server,nowait",
            "-qmp",
            "unix:/s/Run/win/remote.sock,server,nowait",
            "-device",
            r#"{"driver":"apple-gfx-pci","id":"pvg","display-modes":["1024x768@60"],"romfile":"/m/win/pvgfb.rom","frame-export":"guesthouse.win"}"#,
        ]
    }

    #[test]
    fn matches_run_sh_argument_by_argument() {
        let got = qemu_args(&launch());
        let want = with_clipboard_port(&expected_like_run_sh());
        for (index, (got, want)) in got.iter().zip(&want).enumerate() {
            assert_eq!(got, want, "argument {index}");
        }
        assert_eq!(got.len(), want.len());
    }

    /// A Linux machine's line is the Windows one with the clock in UTC and the scale file after
    /// `-rtc`, and the sound card after the mouse, on either path; both get the user-mode network,
    /// `virtio-net-pci` and the clipboard's port at the end.
    #[test]
    fn a_linux_machine_gets_a_network_its_scale_and_sound_and_nothing_else_changes() {
        for (graphics, windows) in
            [(Graphics::Qemu, qemu_args(&launch())), (Graphics::Guarded, qemu_args(&guarded()))]
        {
            let linux = Launch { graphics, kind: LINUX.into(), scale: 1, ..launch() };
            let got = qemu_args(&linux);
            let mut want = windows.clone();
            let rtc = want.iter().position(|arg| arg == "-rtc").unwrap();
            assert_eq!(want[rtc + 1], "base=localtime");
            want[rtc + 1] = "base=utc".into();
            let scale = ["-fw_cfg", "name=opt/com.ruxn.guesthouse/scale,string=1"];
            want.splice(rtc + 2..rtc + 2, scale.map(String::from));
            let mouse = want.iter().position(|arg| arg == "usb-mouse").unwrap();
            let more = [
                "-audiodev",
                "none,id=silent",
                "-device",
                "ich9-intel-hda",
                "-device",
                "hda-output,audiodev=silent",
            ];
            want.splice(mouse + 1..mouse + 1, more.map(String::from));
            for (index, (got, want)) in got.iter().zip(&want).enumerate() {
                assert_eq!(got, want, "argument {index}");
            }
            assert_eq!(got.len(), want.len());
        }
    }

    /// The port comes after every device a Windows machine had before it, on either path, so
    /// that each keeps its slot; a machine of a kind the app did not make gets none, and its
    /// socket's length is then not a reason it cannot start.
    #[test]
    fn a_windows_machine_gets_the_clipboard_port_last_and_other_kinds_none() {
        for windows in [launch(), guarded()] {
            let args = qemu_args(&windows);
            assert!(args.ends_with(&CLIPBOARD_PORT_ARGS.map(String::from)), "{args:?}");
            let graphics =
                args.iter().position(|arg| arg.contains("apple-gfx") || arg.starts_with("pvg-fwd"));
            assert_eq!(graphics, Some(args.len() - CLIPBOARD_PORT_ARGS.len() - 1));
            let other = Launch { kind: "other".into(), ..windows.clone() };
            assert!(
                !qemu_args(&other)
                    .iter()
                    .any(|arg| arg.contains("virtio-serial") || arg.contains("clipboard"))
            );
        }
        let long_socket = PathBuf::from("/x".repeat(60));
        let windows = Launch { clipboard_socket: long_socket.clone(), ..launch() };
        assert!(windows.problem().unwrap().contains("too long"));
        let other = Launch { kind: "other".into(), clipboard_socket: long_socket, ..launch() };
        assert!(other.problem().unwrap().contains("is not there"));
    }

    #[test]
    fn a_linux_machine_is_told_the_mac_s_keyboard_after_its_scale_and_other_kinds_are_not() {
        let linux = Launch { kind: LINUX.into(), keyboard: Some("ch fr".into()), ..guarded() };
        let args = qemu_args(&linux);
        let scale = args.iter().position(|arg| arg.contains("guesthouse/scale")).unwrap();
        assert_eq!(args[scale + 1], "-fw_cfg");
        assert_eq!(args[scale + 2], "name=opt/com.ruxn.guesthouse/keyboard,string=ch fr");
        let windows = Launch { keyboard: Some("de".into()), ..guarded() };
        assert!(!qemu_args(&windows).iter().any(|arg| arg.contains("keyboard")));
    }

    #[test]
    fn sound_plays_on_the_mac_only_through_a_qemu_that_can_and_only_a_linux_machine_has_it() {
        let after = |args: &[String], option: &str| {
            args.iter().position(|arg| arg == option).map(|at| args[at + 1].clone())
        };
        let silent = qemu_args(&Launch { kind: LINUX.into(), ..guarded() });
        assert_eq!(after(&silent, "-audiodev").as_deref(), Some("none,id=silent"));
        assert!(silent.contains(&"hda-output,audiodev=silent".to_string()));
        let playing = qemu_args(&Launch { kind: LINUX.into(), sound: true, ..guarded() });
        assert_eq!(after(&playing, "-audiodev").as_deref(), Some("coreaudio,id=sound"));
        assert!(playing.contains(&"hda-output,audiodev=sound".to_string()));
        // No input on the card: nothing of the machine's asks for the microphone.
        assert!(!playing.iter().any(|arg| arg.contains("hda-duplex") || arg.contains("hda-micro")));
        let windows = qemu_args(&Launch { sound: true, ..guarded() });
        assert!(!windows.iter().any(|arg| arg == "-audiodev" || arg.contains("hda")));
    }

    #[test]
    fn a_sharp_linux_machine_is_told_2_and_other_kinds_are_told_nothing() {
        let linux = Launch { kind: LINUX.into(), ..guarded() };
        assert!(qemu_args(&linux).contains(&"name=opt/com.ruxn.guesthouse/scale,string=2".to_string()));
        for kind in ["windows", "Linux", "other"] {
            let other = Launch { kind: kind.into(), scale: 1, ..guarded() };
            let args = qemu_args(&other);
            assert!(!args.iter().any(|arg| arg == "-fw_cfg"), "{kind}");
            assert!(args.windows(2).any(|pair| pair == ["-netdev", NETWORK]), "{kind}");
            assert!(args.windows(2).any(|pair| pair == ["-device", NETWORK_DEVICE]), "{kind}");
        }
    }

    /// A Linux machine that asks runs every processor in x86's ordering and is told so after its
    /// keyboard; without the key, and for any other kind, the line is as before.
    #[test]
    fn a_linux_machine_that_asks_for_x86_ordering_gets_it_and_is_told_and_no_other_machine_is() {
        let linux = Launch { kind: LINUX.into(), keyboard: Some("de".into()), ..guarded() };
        let plain = qemu_args(&linux);
        let ordered = qemu_args(&Launch { tso: true, ..linux.clone() });
        let accel = |args: &[String]| args.windows(2).find(|pair| pair[0] == "-accel").unwrap()[1].clone();
        assert_eq!(accel(&plain), "hvf");
        assert_eq!(accel(&ordered), "hvf,tso=on");
        assert!(!plain.iter().any(|arg| arg.contains("tso")));
        let keyboard = ordered.iter().position(|arg| arg.contains("guesthouse/keyboard")).unwrap();
        assert_eq!(
            ordered[keyboard + 1..keyboard + 3],
            ["-fw_cfg", "name=opt/com.ruxn.guesthouse/tso,string=1"]
        );
        // Nothing else moves.
        let mut want = plain.clone();
        let hvf = want.iter().position(|arg| arg == "hvf").unwrap();
        want[hvf] = "hvf,tso=on".into();
        want.splice(
            keyboard + 1..keyboard + 1,
            ["-fw_cfg", "name=opt/com.ruxn.guesthouse/tso,string=1"].map(String::from),
        );
        assert_eq!(ordered, want);
        for kind in ["windows", "Linux", "other"] {
            let other = qemu_args(&Launch { kind: kind.into(), tso: true, ..guarded() });
            assert!(!other.iter().any(|arg| arg.contains("tso")), "{kind}");
        }
    }

    /// A Linux machine that names its way to the GPU is told it last of its firmware files, and
    /// nothing else moves; without one, or for any other kind, the line is as before. A value the
    /// guest does not take is never passed, and stops the start.
    #[test]
    fn a_linux_machine_is_told_its_way_to_the_gpu_last_and_a_wrong_one_is_refused() {
        let linux = Launch { kind: LINUX.into(), tso: true, ..guarded() };
        let plain = qemu_args(&linux);
        assert!(!plain.iter().any(|arg| arg.contains("guesthouse/graphics")));
        for way in ["pvg", "kosm"] {
            let told = Launch { guest_graphics: Some(way.into()), ..linux.clone() };
            assert!(!told.problem().is_some_and(|problem| problem.contains("GPU")), "{way}");
            let got = qemu_args(&told);
            let mut want = plain.clone();
            let tso = want.iter().position(|arg| arg.contains("guesthouse/tso")).unwrap();
            let file = format!("name=opt/com.ruxn.guesthouse/graphics,string={way}");
            want.splice(tso + 1..tso + 1, ["-fw_cfg".to_string(), file]);
            assert_eq!(got, want, "{way}");
        }
        for wrong in ["", "Kosm", "zink", "kosm,file=/etc/passwd"] {
            let told = Launch { guest_graphics: Some(wrong.into()), ..linux.clone() };
            assert!(told.problem().unwrap().contains("pvg or kosm"), "{wrong:?}");
            assert_eq!(qemu_args(&told), plain, "{wrong:?}");
        }
        for kind in ["windows", "Linux", "other"] {
            let other = Launch { kind: kind.into(), guest_graphics: Some("kosm".into()), ..guarded() };
            assert!(!qemu_args(&other).iter().any(|arg| arg.contains("graphics,string")), "{kind}");
        }
    }

    #[test]
    fn modes_at_refresh_updates_rate_and_clamps_bounds() {
        let base = vec!["1280x800@60".into(), "1920x1080@120".into(), "plain".into()];
        assert_eq!(modes_at_refresh(&base, 240), vec!["1280x800@240", "1920x1080@240", "plain"]);
        assert_eq!(modes_at_refresh(&base, 0), vec!["1280x800@60", "1920x1080@60", "plain"]);
        assert_eq!(modes_at_refresh(&base, 500), vec!["1280x800@240", "1920x1080@240", "plain"]);
    }

    #[test]
    fn a_stick_comes_after_the_disk_and_before_the_input_socket() {
        let mut with_stick = launch();
        with_stick.stick = Some("/m/win/stick.img".into());
        let got = qemu_args(&with_stick);
        let mut want = expected_like_run_sh();
        let at = want.iter().position(|arg| arg.starts_with("unix:/s/Run/win/input")).unwrap() - 1;
        want.splice(
            at..at,
            [
                "-drive",
                "if=none,id=stick,format=raw,file=/m/win/stick.img",
                "-device",
                "usb-storage,drive=stick,removable=on",
            ],
        );
        assert_eq!(got, with_clipboard_port(&want));
    }

    /// Every path in one of QEMU's `key=value,...` options has its commas doubled, so that a
    /// file's name stays one value. The serial file's path is QEMU's as written.
    #[test]
    fn a_comma_in_a_path_stays_part_of_the_path() {
        let folder = PathBuf::from("/m/a,b");
        let at = |name: &str| folder.join(name);
        let mut launch = Launch {
            kind: LINUX.into(),
            keyboard: Some("ch,fr".into()),
            disk: at("win.img"),
            firmware_code: at("code.fd"),
            firmware_vars: at("vars.fd"),
            stick: Some(at("stick.img")),
            installer: Some(at("Windows 11, ARM.iso")),
            answer_disc: Some(at("answers.iso")),
            option_rom: Some(at("pvgfb.rom")),
            run_dir: at("run"),
            control_socket: at("qmp.sock"),
            input_socket: at("input.sock"),
            remote_socket: at("remote.sock"),
            clipboard_socket: at("clip.sock"),
            host_socket: at("host.sock"),
            ..guarded()
        };
        let args = qemu_args(&launch);
        let doubled = "/m/a,,b";
        for (option, start) in [
            ("-drive", "if=pflash,format=raw,readonly=on,file="),
            ("-drive", "if=pflash,format=raw,file="),
            ("-drive", "if=none,id=hd,format=raw,file="),
            ("-drive", "if=none,id=answers,format=raw,media=cdrom,readonly=on,file="),
            ("-drive", "if=none,id=stick,format=raw,file="),
            ("-qmp", "unix:"),
            ("-chardev", "socket,id=clipboard,path="),
            ("-device", "pvg-fwd,id=pvg,socket="),
        ] {
            let found = args.windows(2).filter(|pair| pair[0] == option && pair[1].starts_with(start));
            for pair in found {
                assert!(pair[1].starts_with(&format!("{start}{doubled}/")), "{pair:?}");
            }
        }
        let cd = "if=none,id=cd,format=raw,media=cdrom,readonly=on,file=/m/a,,b/Windows 11,, ARM.iso";
        assert!(args.iter().any(|arg| arg == cd), "{args:?}");
        assert!(args.iter().any(|arg| arg.ends_with(",romfile=/m/a,,b/pvgfb.rom")), "{args:?}");
        assert!(
            args.iter().any(|arg| arg == "name=opt/com.ruxn.guesthouse/keyboard,string=ch,,fr"),
            "{args:?}"
        );
        assert!(args.iter().any(|arg| arg == "file:/m/a,b/run/serial.log"), "{args:?}");
        // With QEMU's own device the ROM goes in JSON, which takes a comma as it is.
        launch.graphics = Graphics::Qemu;
        let device =
            qemu_args(&launch).into_iter().find(|arg| arg.contains("apple-gfx-pci")).unwrap_or_default();
        assert!(device.contains(r#""romfile":"/m/a,b/pvgfb.rom""#), "{device}");
    }

    /// run.sh's WIN_ISO then WIN_STICK, after the disk: the installer boots first, and the answers
    /// are a disc of their own.
    #[test]
    fn an_installer_and_its_answers_come_after_the_disk_and_before_the_stick() {
        let mut installing = launch();
        installing.installer = Some("/m/win/Win11.iso".into());
        installing.answer_disc = Some("/m/win/answers.iso".into());
        installing.stick = Some("/m/win/stick.img".into());
        let got = qemu_args(&installing);
        let mut want: Vec<String> = expected_like_run_sh().iter().map(|a| a.to_string()).collect();
        let at = want.iter().position(|arg| arg.starts_with("unix:/s/Run/win/input")).unwrap() - 1;
        let extra = [
            "-drive",
            "if=none,id=cd,format=raw,media=cdrom,readonly=on,file=/m/win/Win11.iso",
            "-device",
            "usb-storage,drive=cd,bootindex=0",
            "-drive",
            "if=none,id=cd-sata,format=raw,media=cdrom,readonly=on,file=/m/win/Win11.iso",
            "-device",
            "ich9-ahci,id=sata",
            "-device",
            "ide-cd,drive=cd-sata,bus=sata.0",
            "-drive",
            "if=none,id=answers,format=raw,media=cdrom,readonly=on,file=/m/win/answers.iso",
            "-device",
            "usb-storage,drive=answers",
            "-drive",
            "if=none,id=stick,format=raw,file=/m/win/stick.img",
            "-device",
            "usb-storage,drive=stick,removable=on",
        ];
        want.splice(at..at, extra.iter().map(|a| a.to_string()));
        assert_eq!(got, with_clipboard_port(&want));
    }

    /// Ubuntu's installer: its disc and answers as Windows', then its kernel, initrd and kernel
    /// line for the firmware, and nothing else changed.
    #[test]
    fn an_installer_kernel_comes_right_after_the_installer_disc() {
        let mut installing = launch();
        installing.kind = LINUX.into();
        installing.installer = Some("/m/u/ubuntu.iso".into());
        installing.answer_disc = Some("/m/u/answers.iso".into());
        installing.installer_boot = Some(InstallerBoot {
            kernel: "/m/u/installer-boot/casper/vmlinuz".into(),
            initrd: "/m/u/installer-boot/casper/initrd".into(),
            command_line: "autoinstall ds=nocloud ---".into(),
        });
        let got = qemu_args(&installing);
        let mut without = installing.clone();
        without.installer_boot = None;
        let mut want = qemu_args(&without);
        // The answers tell cloud-init by the firmware that they are its seed.
        let answers = want.iter().position(|arg| arg == "usb-storage,drive=answers").unwrap();
        assert_eq!(want[answers + 1..answers + 3], ["-smbios", NOCLOUD_SMBIOS]);
        let at = want.iter().position(|arg| arg == "usb-storage,drive=cd,bootindex=0").unwrap() + 1;
        let extra = [
            "-kernel",
            "/m/u/installer-boot/casper/vmlinuz",
            "-initrd",
            "/m/u/installer-boot/casper/initrd",
            "-append",
            "autoinstall ds=nocloud ---",
        ];
        want.splice(at..at, extra.iter().map(|a| a.to_string()));
        assert_eq!(got, want);
        assert!(!qemu_args(&launch()).contains(&"-kernel".to_string()));
        // Ubuntu's installer reads its disc fast enough over USB: no second copy on SATA.
        assert!(!got.iter().any(|arg| arg.contains("cd-sata")));
        // Neither without the answers nor for Windows.
        let mut after = installing.clone();
        after.answer_disc = None;
        assert!(!qemu_args(&after).contains(&"-smbios".to_string()));
    }

    #[test]
    fn no_option_rom_leaves_romfile_out_and_several_modes_are_listed_in_order() {
        let mut plain = launch();
        plain.option_rom = None;
        plain.modes = DEFAULT_MODES.iter().map(|mode| mode.to_string()).collect();
        let device = qemu_args(&plain).into_iter().find(|arg| arg.contains("apple-gfx-pci")).unwrap();
        assert_eq!(
            device,
            r#"{"driver":"apple-gfx-pci","id":"pvg","display-modes":["640x480@60","1024x768@60","1280x800@60","1920x1080@60"],"frame-export":"guesthouse.win"}"#
        );
        let parsed: serde_json::Value = serde_json::from_str(&device).unwrap();
        assert_eq!(parsed["display-modes"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn paths_with_quotes_or_spaces_stay_valid_json_and_one_argument() {
        let mut odd = launch();
        odd.option_rom = Some("/m/my \"rom\".rom".into());
        odd.disk = "/m/My Disk.img".into();
        let args = qemu_args(&odd);
        let device = args.iter().find(|arg| arg.contains("apple-gfx-pci")).unwrap();
        let device: serde_json::Value = serde_json::from_str(device).unwrap();
        assert_eq!(device["romfile"], "/m/my \"rom\".rom");
        assert!(args.contains(&"if=none,id=hd,format=raw,file=/m/My Disk.img,discard=unmap".to_string()));
    }

    #[test]
    fn long_socket_paths_and_missing_files_are_reported_before_starting() {
        let mut long = launch();
        long.input_socket = PathBuf::from("/x".repeat(60));
        assert!(long.problem().unwrap().contains("too long"));
        // The files in the fixture do not exist.
        assert!(launch().problem().unwrap().contains("is not there"));
    }
}
