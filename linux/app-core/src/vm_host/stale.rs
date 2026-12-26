//! What an earlier run leaves in the run folder and the notes folder that a start clears first.

use crate::input::INPUT_SOCKET;
use crate::monitor::{MAIN_SOCKET, WATCH_SOCKET};
use crate::native_vmm::serial_ports;
use crate::native_vmm::{
    AUDIO_HELPER_SOCKET, BOOT_FRAME_SOCKET, BRIDGE_HELPER_SOCKET, BUS_AUDIO_PID_FILE, BUS_BRIDGE_LOG,
    BUS_BRIDGE_PID_FILE, BUS_FS_PID_FILE, BUS_NET_PID_FILE, BUS_SWTPM_LOG, BUS_SWTPM_PID_FILE,
    BUS_USB_PID_FILE, FRAME_SOCKET, FS_HELPER_SOCKET, LEGACY_KOSM_AUDIO_PID_FILE,
    LEGACY_KOSM_BRIDGE_PID_FILE, LEGACY_KOSM_FS_PID_FILE, LEGACY_KOSM_NET_PID_FILE, LEGACY_KOSM_SWTPM_LOG,
    LEGACY_KOSM_SWTPM_PID_FILE, LEGACY_KOSM_USB_PID_FILE, LEGACY_NET_HELPER_SOCKET, NATIVE_FORWARDS_FILE,
    NET_HELPER_SOCKET, NVFWD_CALLS_LOG, NVFWD_PID_FILE, NVFWD_SHOW_DISPLAY, NVFWD_SHOW_SOCKET,
    NVFWD_WORKER_LOG, NVFWD_WORKER_SOCKET, SERIAL_SOCKET, SWTPM_LOG, USB_HELPER_SOCKET, VIRGL_PID_FILE,
    VIRGL_STATS_SOCKET, VIRGL_WORKER_LOG, VIRGL_WORKER_SOCKET, VMM_NOTE_FILE, VMM_PID_FILE,
};
use crate::vm_args::{PASST_PID_FILE, REMOTE_VIEW_PORT_FILE, VmPlan};
use crate::vmm_control::VMM_CONTROL_SOCKET;
use std::os::unix::fs::FileTypeExt;

pub(super) const TPM_SOCKET: &str = "tpm.sock";
/// These can only be left by an earlier run, and a stale socket would pass for a ready daemon.
/// The daemon writes the desktop note again at each start, but the app reads it before then.
pub(super) const STALE_FILES: [&str; 6] = [
    "vgpu.sock",
    "global.sock",
    "screen.sock",
    PASST_PID_FILE,
    guesthouse_daemon::desktop_note::NOTE_FILE,
    VMM_CONTROL_SOCKET,
];
/// Sockets, bus IPC rings/wakes, logs, forward table, and pidfiles belonging to a native
/// `guesthouse-vmm` run that must be cleared before launch (including legacy `kosm-*` artifacts
/// from earlier versions).
const STALE_NATIVE_FILES: [&str; 66] = [
    INPUT_SOCKET,
    MAIN_SOCKET,
    WATCH_SOCKET,
    VMM_CONTROL_SOCKET,
    VMM_PID_FILE,
    FRAME_SOCKET,
    BOOT_FRAME_SOCKET,
    SERIAL_SOCKET,
    TPM_SOCKET,
    "guesthouse-input.shm",
    "guesthouse-input.wake",
    "guesthouse-stream.shm",
    "guesthouse-stream.wake",
    "guesthouse-drop-space.wake",
    "kosm-input.shm",
    "kosm-input.wake",
    "kosm-stream.shm",
    "kosm-stream.wake",
    "kosm-drop-space.wake",
    NET_HELPER_SOCKET,
    BRIDGE_HELPER_SOCKET,
    AUDIO_HELPER_SOCKET,
    FS_HELPER_SOCKET,
    USB_HELPER_SOCKET,
    LEGACY_NET_HELPER_SOCKET,
    "kosm-bridge.sock",
    "kosm-audio.sock",
    "kosm-fs.sock",
    "kosm-usb.sock",
    NVFWD_WORKER_SOCKET,
    VIRGL_WORKER_SOCKET,
    VIRGL_STATS_SOCKET,
    NATIVE_FORWARDS_FILE,
    "bus-net.log",
    BUS_BRIDGE_LOG,
    "bus-audio.log",
    "bus-fs.log",
    "bus-usb.log",
    "kosm-net.log",
    "kosm-bridge.log",
    "kosm-audio.log",
    "kosm-fs.log",
    "kosm-usb.log",
    NVFWD_WORKER_LOG,
    VIRGL_WORKER_LOG,
    NVFWD_CALLS_LOG,
    NVFWD_SHOW_SOCKET,
    NVFWD_SHOW_DISPLAY,
    BUS_SWTPM_LOG,
    LEGACY_KOSM_SWTPM_LOG,
    SWTPM_LOG,
    BUS_NET_PID_FILE,
    BUS_BRIDGE_PID_FILE,
    BUS_AUDIO_PID_FILE,
    BUS_FS_PID_FILE,
    BUS_USB_PID_FILE,
    BUS_SWTPM_PID_FILE,
    LEGACY_KOSM_NET_PID_FILE,
    LEGACY_KOSM_BRIDGE_PID_FILE,
    LEGACY_KOSM_AUDIO_PID_FILE,
    LEGACY_KOSM_FS_PID_FILE,
    LEGACY_KOSM_USB_PID_FILE,
    LEGACY_KOSM_SWTPM_PID_FILE,
    NVFWD_PID_FILE,
    VIRGL_PID_FILE,
    // Where passt had the remote view of a QEMU in this slot, which would be asked before our own.
    REMOTE_VIEW_PORT_FILE,
];
/// App-owned `(pid, start_time)` notes inside `<notes>` belonging to a native `guesthouse-vmm` run
/// (including legacy `kosm-*.pid` notes).
pub(super) const STALE_NATIVE_NOTES: [&str; 16] = [
    BUS_NET_PID_FILE,
    BUS_BRIDGE_PID_FILE,
    BUS_AUDIO_PID_FILE,
    BUS_FS_PID_FILE,
    BUS_USB_PID_FILE,
    BUS_SWTPM_PID_FILE,
    LEGACY_KOSM_NET_PID_FILE,
    LEGACY_KOSM_BRIDGE_PID_FILE,
    LEGACY_KOSM_AUDIO_PID_FILE,
    LEGACY_KOSM_FS_PID_FILE,
    LEGACY_KOSM_USB_PID_FILE,
    LEGACY_KOSM_SWTPM_PID_FILE,
    NVFWD_PID_FILE,
    VIRGL_PID_FILE,
    VMM_NOTE_FILE,
    guesthouse_jail::launch::CUT_FILE,
];

/// Hyper-V sockets created by `guesthouse-vmm` when Hyper-V is active; only unlinked if socket.
const HV_SOCKETS: [&str; 4] = ["hv-agent.sock", "hv-clipboard.sock", "hv-session.sock", "hv-share.sock"];

/// Clears the run folder of the plan's machine of [`STALE_NATIVE_FILES`] and of what is
/// in the place of its serial ports' sockets, before `guesthouse-vmm` starts there.
pub(super) fn remove_native_files(plan: &VmPlan) {
    remove_native_files_in(&plan.run_folder, serial_ports::sockets(plan));
    // A previous VMM may have run with Hyper-V sockets and no unlink
    // rights. Preserve other files even when this launch opts out.
    for name in HV_SOCKETS {
        let path = plan.run_folder.join(name);
        if path.symlink_metadata().is_ok_and(|m| m.file_type().is_socket()) {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn remove_native_files_in(run_folder: &std::path::Path, extra: impl IntoIterator<Item = String>) {
    for name in STALE_NATIVE_FILES.into_iter().map(str::to_owned).chain(extra) {
        let _ = std::fs::remove_file(run_folder.join(name));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn remove_native_files_clears_new_and_legacy_bus_ipc_artifacts() {
        let dir = std::env::temp_dir().join(format!("gh-stale-native-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let seeded = [
            "guesthouse-input.shm",
            "guesthouse-input.wake",
            "guesthouse-stream.shm",
            "guesthouse-stream.wake",
            "guesthouse-drop-space.wake",
            "kosm-input.shm",
            "kosm-input.wake",
            "kosm-stream.shm",
            "kosm-stream.wake",
            "kosm-drop-space.wake",
            "bus-net.sock",
            "kosm-net.sock",
            "bus-net.pid",
            "kosm-net.pid",
        ];
        for name in seeded {
            fs::write(dir.join(name), b"stale").unwrap();
        }
        fs::write(dir.join("keep.txt"), b"keep").unwrap();

        remove_native_files_in(&dir, std::iter::empty());

        for name in seeded {
            assert!(!dir.join(name).exists(), "{name} must be removed");
        }
        assert!(dir.join("keep.txt").exists(), "unrelated files must be kept");
        let _ = fs::remove_dir_all(&dir);
    }
}
