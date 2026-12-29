// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Says why a guest that is held to one interface has gone offline.

use super::*;

/// What a socket held to an interface gets once that has gone. Windows holds none to one.
#[cfg(target_os = "macos")]
const INTERFACE_GONE_ERRNOS: &[i32] = &[libc::ENODEV, libc::ENXIO];
#[cfg(all(unix, not(target_os = "macos")))]
const INTERFACE_GONE_ERRNOS: &[i32] = &[libc::ENODEV];
#[cfg(windows)]
const INTERFACE_GONE_ERRNOS: &[i32] = &[windows_sys::Win32::Foundation::ERROR_DEV_NOT_EXIST as i32];

impl NetEngine {
    /// Says once in the log that the interface the guest is held to has gone. The kernel refuses its
    /// sockets by itself, and without this nothing would say why the guest is offline.
    pub(super) fn note_if_cut(&mut self, err: &io::Error) {
        if self.told_cut || !err.raw_os_error().is_some_and(|e| INTERFACE_GONE_ERRNOS.contains(&e)) {
            return;
        }
        if let Some(interface) = self.reach.interface() {
            let line = format!(
                "{} went away, so this machine's network is cut until the machine is started again.\n",
                interface.name()
            );
            eprintln!("gh-net-helper: {}", line.trim_end());
            #[cfg(target_os = "linux")]
            if let Some(fd) = self.cut_fd.take() {
                write_cut_notice(&fd, line.as_bytes());
            }
            self.told_cut = true;
        }
    }
}

#[cfg(target_os = "linux")]
fn write_cut_notice(fd: &OwnedFd, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        // SAFETY: `bytes` is readable for `bytes.len()` bytes and `fd` is an open owned descriptor.
        let written = unsafe { libc::write(fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };
        if written > 0 {
            bytes = &bytes[written as usize..];
        } else if written < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        } else {
            break;
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::net::reach::{OnlyThrough, OutboundInterface};
    use crate::net::tests::{TempDir, prepare_test_engine};
    use std::fs;

    #[test]
    fn note_if_cut_writes_once_to_preopened_fd_on_enodev_only() {
        let dir = TempDir::new("cut_fd");
        let cut_path = std::env::temp_dir().join(format!("gh-cut-fd-{}.txt", std::process::id()));
        let file = fs::File::create(&cut_path).unwrap();
        let (_shm, _stats, mut engine, _arena) = prepare_test_engine(&dir, 1);

        let lo = OutboundInterface::find("lo").unwrap();
        engine.reach =
            Reach::OnlyThrough(OnlyThrough { interface: lo, ipv6: false, dns: [10, 64, 0, 1].into() });
        engine.cut_fd = Some(Arc::new(OwnedFd::from(file)));

        // Non-ENODEV errors leave the cut file empty.
        engine.note_if_cut(&io::Error::from_raw_os_error(libc::ECONNREFUSED));
        assert_eq!(fs::read_to_string(&cut_path).unwrap(), "");

        // ENODEV writes the one-line cut notice once and drops the descriptor.
        engine.note_if_cut(&io::Error::from_raw_os_error(libc::ENODEV));
        let first = fs::read_to_string(&cut_path).unwrap();
        assert!(first.contains("lo went away") && first.ends_with('\n'), "{first:?}");
        assert!(engine.cut_fd.is_none());

        // Subsequent ENODEV errors do not append again.
        engine.note_if_cut(&io::Error::from_raw_os_error(libc::ENODEV));
        assert_eq!(fs::read_to_string(&cut_path).unwrap(), first);
        let _ = fs::remove_file(&cut_path);
    }
}
