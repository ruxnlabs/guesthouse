//! How long work has run on an engine, as amdgpu counts it.
//!
//! amdgpu keeps, for each open file of the card, the time its work has run on each kind of engine,
//! and shows it in the file's `fdinfo`. Each guest process's address space is an open file of its
//! own here, so a space's file says how long that process's work ran. A guest's statistics queries
//! about a node's running time are answered from it. An engine a file never ran on has no line,
//! and counts as none.

use crate::info::{HW_IP_COMPUTE, HW_IP_DMA, HW_IP_GFX, HW_IP_VCN_ENC};
use std::fs;
use std::os::fd::AsRawFd;

/// The names amdgpu gives the engines of an IP type in `fdinfo`. From VCN 4 the encode ring
/// decodes as well, and before it decoding has a name of its own.
fn names(ip_type: u32) -> &'static [&'static str] {
    match ip_type {
        HW_IP_GFX => &["gfx"],
        HW_IP_COMPUTE => &["compute"],
        HW_IP_DMA => &["dma"],
        HW_IP_VCN_ENC => &["enc", "dec"],
        _ => &[],
    }
}

/// The nanoseconds work sent through these files has run on engines of `ip_type`, together. `None`
/// when a file's count can't be read, as a sum with a part missing would go backwards later.
pub fn of_files<'a>(ip_type: u32, files: impl Iterator<Item = &'a (impl AsRawFd + 'a)>) -> Option<u64> {
    let mut all = 0u64;
    for file in files {
        let text = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd())).ok()?;
        all = all.saturating_add(in_text(&text, ip_type));
    }
    Some(all)
}

/// The same from one file's `fdinfo`: its `drm-engine-NAME: N ns` lines for the type's names.
fn in_text(text: &str, ip_type: u32) -> u64 {
    let wanted = names(ip_type);
    let times = text.lines().filter_map(|line| {
        let (name, value) = line.strip_prefix("drm-engine-")?.split_once(':')?;
        let nanoseconds = value.trim().strip_suffix("ns")?.trim().parse::<u64>().ok()?;
        wanted.contains(&name).then_some(nanoseconds)
    });
    times.fold(0, u64::saturating_add)
}

#[cfg(test)]
mod tests {
    use super::*;

    // As amdgpu writes it for a file that drew and computed.
    const SEEN: &str = "pos:\t0\nflags:\t02100002\ndrm-driver:\tamdgpu\ndrm-client-id:\t42\npasid:\t32770\n\
        drm-memory-vram:\t1024 KiB\ndrm-engine-gfx:\t1500000000 ns\ndrm-engine-compute:\t250 ns\n\
        drm-engine-enc:\t40 ns\ndrm-engine-dec:\t2 ns\n";

    #[test]
    fn an_engine_s_time_is_read_from_its_line() {
        assert_eq!(in_text(SEEN, HW_IP_GFX), 1_500_000_000);
        assert_eq!(in_text(SEEN, HW_IP_COMPUTE), 250);
        // Both of the video names count for the video engine.
        assert_eq!(in_text(SEEN, HW_IP_VCN_ENC), 42);
    }

    #[test]
    fn an_engine_with_no_line_has_run_nothing() {
        assert_eq!(in_text(SEEN, HW_IP_DMA), 0);
        assert_eq!(in_text("drm-engine-gfx:\tlots ns\ndrm-engine-gfx 7 ns\n", HW_IP_GFX), 0);
        assert_eq!(in_text(SEEN, 99), 0);
    }

    #[test]
    fn with_no_file_open_nothing_has_run() {
        let none: [std::fs::File; 0] = [];
        assert_eq!(of_files(HW_IP_GFX, none.iter()), Some(0));
    }
}
