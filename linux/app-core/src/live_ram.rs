//! Windows preview. The daemon translates guest addresses to offsets in one sealed RAM file.
//! A second anonymous backend would give GPU-PV a different view of the added pages.

use crate::host::GIB;
use guesthouse_daemon::guest_memory::{ram_offset, window_base};
use std::path::Path;

const ALIGN_GIB: u64 = 32;
const PCI_HOLE_GIB: u64 = 2;
pub(crate) const DEVICE: &str = "hv-balloon,id=ghram,status-report=on";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    initial: u32,
    ceiling: u32,
    address: u64,
    offset: u64,
}

impl Layout {
    pub(crate) fn new(initial: u32, ceiling: u32) -> Option<Self> {
        if initial == 0 || ceiling < initial {
            return None;
        }
        let address = (u64::from(initial) + PCI_HOLE_GIB).next_multiple_of(ALIGN_GIB).checked_mul(GIB)?;
        let offset = ram_offset(address)?;
        if offset < u64::from(initial) * GIB || address > window_base() {
            return None;
        }
        // Keep the GPU window intact even on a CPU with a small physical address width.
        let room = u32::try_from((window_base() - address) / GIB).ok()?;
        let ceiling = ceiling.min(initial.checked_add(room)?);
        Some(Self { initial, ceiling, address, offset })
    }

    pub(crate) fn file_bytes(self) -> u64 {
        if self.initial == self.ceiling {
            return u64::from(self.initial) * GIB;
        }
        self.offset + u64::from(self.ceiling - self.initial) * GIB
    }

    pub(crate) fn add_device(self, args: &mut Vec<String>, path: &Path) {
        // A guest reset otherwise retakes pages without admission. This preview deliberately
        // turns a reboot into a stop. A fresh start has to pass the normal launch guards.
        args.push("-no-reboot".to_owned());
        if self.initial == self.ceiling {
            args.extend(["-device".to_owned(), DEVICE.to_owned()]);
            return;
        }
        let index = args.iter().position(|word| word == "-m").expect("GPU plan has RAM");
        args[index + 1] = format!("{}G,slots=32,maxmem={}G", self.initial, self.ceiling);
        args.extend([
            "-global".to_owned(),
            "ICH9-LPC.disable_s4=1".to_owned(),
            "-object".to_owned(),
            format!(
                "memory-backend-file,id=more,size={}G,mem-path={},offset={},share=on,align=2M",
                self.ceiling - self.initial,
                path.display(),
                self.offset
            ),
            "-device".to_owned(),
            format!("{DEVICE},memdev=more,addr={}", self.address),
        ]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growth_uses_the_same_sealed_file_with_the_gpu_offset_and_stops_on_guest_reset() {
        assert_eq!(Layout::new(8, 16).unwrap().file_bytes(), 38 * GIB);
        assert_eq!(Layout::new(12, 24).unwrap().file_bytes(), 42 * GIB);
        let layout = Layout::new(12, 16).unwrap();
        assert_eq!(layout.file_bytes(), 34 * GIB);
        let mut args = vec!["-m".to_owned(), "12G".to_owned()];
        layout.add_device(&mut args, Path::new("/proc/self/fd/42"));
        assert_eq!(args[1], "12G,slots=32,maxmem=16G");
        assert!(args.iter().any(|a| a == "-no-reboot"));
        assert!(args.iter().any(|a| a.contains("mem-path=/proc/self/fd/42,offset=32212254720,")));
        assert!(args.iter().any(|a| a.contains("memdev=more,addr=34359738368")));
        assert!(Layout::new(16, 12).is_none());
        let capped = Layout::new(16, u32::MAX).unwrap();
        assert_eq!(capped.address + u64::from(capped.ceiling - 16) * GIB, window_base());
        assert!(Layout::new(u32::MAX, u32::MAX).is_none());
    }

    #[test]
    fn no_extension_needs_neither_a_hole_nor_a_hibernation_change() {
        let layout = Layout::new(8, 8).unwrap();
        let mut args = vec!["-m".to_owned(), "8G".to_owned()];
        layout.add_device(&mut args, Path::new("unused"));
        assert_eq!(layout.file_bytes(), 8 * GIB);
        assert_eq!(args, ["-m", "8G", "-no-reboot", "-device", DEVICE]);
    }
}
