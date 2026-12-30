// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The Mac's USB devices that a machine has, so that they come back when its guest restarts.
//!
//! `guesthouse-vmm` ends when the guest restarts, and the next one has none of them. The app and
//! `guesthouse-vm` attach and detach, and the agent starts the machine again, so the list is a file in the
//! machine's run folder. It goes when the machine is off.

use crate::vmm::native::NativeControl;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

const FILE: &str = "usb-devices.json";
/// What is locked. It stays, as a lock on a file that was replaced holds nobody off.
const LOCK_FILE: &str = "usb-devices.lock";
/// More than the VMM has ports for.
const MOST: usize = 16;
const MOST_BYTES: u64 = 64 * 1024;
/// How long a device is tried that can't be opened. macOS may still have it from the VMM before.
pub(crate) const PATIENCE: Duration = Duration::from_secs(15);
const PAUSE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Kept {
    pub(crate) id: String,
    pub(crate) vendor_id: u16,
    pub(crate) product_id: u16,
}

fn lock(run_dir: &Path) -> io::Result<File> {
    let lock = OpenOptions::new().create(true).append(true).open(run_dir.join(LOCK_FILE))?;
    lock.lock()?;
    Ok(lock)
}

/// The devices to give back. A file that can't be read names none.
pub(crate) fn read(run_dir: &Path) -> Vec<Kept> {
    let mut text = String::new();
    let whole =
        File::open(run_dir.join(FILE)).and_then(|file| file.take(MOST_BYTES).read_to_string(&mut text));
    let mut devices: Vec<Kept> =
        whole.ok().and_then(|_| serde_json::from_str(&text).ok()).unwrap_or_default();
    devices.retain(|device| super::valid_device_id(&device.id));
    devices.truncate(MOST);
    devices
}

fn write(run_dir: &Path, devices: Vec<Kept>) -> io::Result<()> {
    if devices.is_empty() {
        clear(run_dir);
        return Ok(());
    }
    guesthouse_basics::json_file::write_json(&run_dir.join(FILE), &devices)
}

pub(super) fn add(run_dir: &Path, device: Kept) -> io::Result<()> {
    let _lock = lock(run_dir)?;
    let mut devices = read(run_dir);
    devices.retain(|known| known.id != device.id);
    devices.push(device);
    write(run_dir, devices)
}

pub(super) fn remove(run_dir: &Path, id: &str) -> io::Result<()> {
    if !run_dir.is_dir() {
        return Ok(());
    }
    let _lock = lock(run_dir)?;
    let mut devices = read(run_dir);
    devices.retain(|known| known.id != id);
    write(run_dir, devices)
}

pub(crate) fn clear(run_dir: &Path) {
    let _ = fs::remove_file(run_dir.join(FILE));
}

/// Gives the VMM at `control` the devices that the one before it had, as long as the machine `goes_on`. One
/// that can't be opened within `patience` is left out from then on, with why in the agent's log.
///
/// Returns every device ID seen in the kept list during this pass so saved auto-connect rules do
/// not attach or retry the same device a second time.
pub(crate) fn give_back(
    control: &NativeControl,
    run_dir: &Path,
    patience: Duration,
    goes_on: impl Fn() -> bool,
) -> HashSet<String> {
    let until = Instant::now() + patience;
    let mut handled: HashSet<String> = read(run_dir).into_iter().map(|device| device.id).collect();
    loop {
        let has = control.usb_list().unwrap_or_default();
        let kept = read(run_dir);
        for device in &kept {
            handled.insert(device.id.clone());
        }
        let missing: Vec<Kept> = kept.into_iter().filter(|device| !has.contains(&device.id)).collect();
        let last_try = Instant::now() >= until;
        let mut left = false;
        for device in missing {
            if !goes_on() {
                return handled;
            }
            let Err(error) = give(control, run_dir, &device) else { continue };
            if last_try {
                // Another caller may have attached the device right before this final attempt.
                if control.usb_list().unwrap_or_default().contains(&device.id) {
                    continue;
                }
                eprintln!("guesthouse-agent: USB device {} did not come back: {error}", device.id);
                let _ = remove(run_dir, &device.id);
            }
            left = true;
        }
        if !left || last_try {
            return handled;
        }
        thread::sleep(PAUSE);
    }
}

/// Under the lock, so that a device the user detaches meanwhile isn't attached after that.
fn give(control: &NativeControl, run_dir: &Path, device: &Kept) -> io::Result<()> {
    let _lock = lock(run_dir)?;
    if !read(run_dir).contains(device) {
        return Ok(());
    }
    control.usb_attach(&device.id, device.vendor_id, device.product_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use guesthouse_basics::capped_line::read_capped_line;
    use serde_json::{Value, json};
    use std::io::{BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};

    fn device(id: &str) -> Kept {
        Kept { id: id.to_owned(), vendor_id: 0x0781, product_id: 0x5581 }
    }

    /// A VMM that has no devices and refuses each of them.
    fn refuses(run_dir: &Path) -> (NativeControl, Arc<Mutex<Vec<String>>>) {
        let sock = run_dir.join("vmm.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&asked);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut asked = BufReader::new(stream.try_clone().unwrap());
                let Some(line) = read_capped_line(&mut asked, 4096).ok().flatten() else { continue };
                let request: Value = serde_json::from_str(&line).unwrap();
                let reply = if request["op"] == "usb_list" {
                    json!({"ok": true, "devices": []})
                } else {
                    log.lock().unwrap().push(request["device_id"].as_str().unwrap().to_owned());
                    json!({"ok": false, "error": "busy"})
                };
                let _ = writeln!(stream, "{reply}");
            }
        });
        (NativeControl::new(sock), asked)
    }

    #[test]
    fn the_list_has_each_device_once_and_goes_with_the_last() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(dir.path()), []);
        for id in ["usb-1-2-0x1", "usb-1-2-0x2", "usb-1-2-0x1"] {
            add(dir.path(), device(id)).unwrap();
        }
        assert_eq!(read(dir.path()), [device("usb-1-2-0x2"), device("usb-1-2-0x1")]);
        remove(dir.path(), "usb-1-2-0x2").unwrap();
        remove(dir.path(), "usb-1-2-0x1").unwrap();
        assert!(!dir.path().join(FILE).exists());
        // Missing run directory is a no-op so detach surfaces the VMM socket error instead.
        remove(&dir.path().join("absent"), "usb-1-2-0x1").unwrap();
    }

    #[test]
    fn a_broken_list_or_a_wrong_name_gives_nothing_back() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        fs::write(&file, "[{").unwrap();
        assert_eq!(read(dir.path()), []);
        fs::write(&file, serde_json::to_string(&[device("../x"), device("usb-1-2-0x1")]).unwrap()).unwrap();
        assert_eq!(read(dir.path()), [device("usb-1-2-0x1")]);
    }

    #[test]
    fn a_device_that_does_not_come_back_is_tried_for_a_while_and_then_left_out() {
        let dir = tempfile::tempdir().unwrap();
        add(dir.path(), device("usb-1-2-0x1")).unwrap();
        let (control, asked) = refuses(dir.path());
        let handled = give_back(&control, dir.path(), Duration::from_millis(600), || true);
        assert!(asked.lock().unwrap().len() >= 2);
        assert_eq!(read(dir.path()), []);
        assert!(handled.contains("usb-1-2-0x1"));
    }

    #[test]
    fn nothing_is_attached_once_the_machine_is_off_or_the_user_has_detached_it() {
        let dir = tempfile::tempdir().unwrap();
        add(dir.path(), device("usb-1-2-0x1")).unwrap();
        let (control, asked) = refuses(dir.path());
        let handled = give_back(&control, dir.path(), Duration::ZERO, || false);
        assert!(handled.contains("usb-1-2-0x1"));
        remove(dir.path(), "usb-1-2-0x1").unwrap();
        give(&control, dir.path(), &device("usb-1-2-0x1")).unwrap();
        assert!(asked.lock().unwrap().is_empty());
    }

    #[test]
    fn a_device_attached_concurrently_before_last_try_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        add(dir.path(), device("usb-1-2-0x1")).unwrap();
        let sock = dir.path().join("vmm.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let list_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = Arc::clone(&list_calls);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let Some(line) = read_capped_line(&mut reader, 4096).ok().flatten() else { continue };
                let request: Value = serde_json::from_str(&line).unwrap();
                let reply = if request["op"] == "usb_list" {
                    // First list sees it missing; second list after concurrent attach sees it present.
                    if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        json!({"ok": true, "devices": []})
                    } else {
                        json!({"ok": true, "devices": ["usb-1-2-0x1"]})
                    }
                } else {
                    json!({"ok": false, "error": "USB device usb-1-2-0x1 is already attached."})
                };
                let _ = writeln!(stream, "{reply}");
            }
        });
        let control = NativeControl::new(sock);
        let handled = give_back(&control, dir.path(), Duration::ZERO, || true);
        assert!(handled.contains("usb-1-2-0x1"));
        assert_eq!(read(dir.path()), [device("usb-1-2-0x1")]);
    }
}
