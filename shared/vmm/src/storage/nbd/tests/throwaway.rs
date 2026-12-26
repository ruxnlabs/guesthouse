// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! A writable guest disk over a strictly read-only NBD image.

use super::*;
use crate::machine::{DiskCowMode, DiskSpec, MachineConfig};
use crate::storage::{BlockFlushMode, COW_CLUSTER_SIZE, open_machine_disk};
use std::fs::File;
use std::os::fd::IntoRawFd;

fn open(stream: UnixStream, delta: &File) -> Result<Arc<dyn BlockBackend>, String> {
    let spec = DiskSpec {
        nbd_image_fd: Some(stream.into_raw_fd()),
        scratch_fd: Some(delta.try_clone().unwrap().into_raw_fd()),
        cow: Some(DiskCowMode::Overlay),
        flush: Some(BlockFlushMode::None),
        ..DiskSpec::from_path(Default::default())
    };
    open_machine_disk(&MachineConfig::default(), &spec, "system".into())
}

#[test]
fn only_the_same_runs_delta_remembers_writes_and_zeroes_across_vmm_restarts() {
    const SIZE: usize = 3 * COW_CLUSTER_SIZE + 512;
    let export =
        MockExport { size: SIZE as u64, flags: FLAG_HAS_FLAGS | FLAG_READ_ONLY, ..Default::default() };
    let initial = vec![0x11; SIZE];
    let mut changed = initial.clone();
    let at = COW_CLUSTER_SIZE - 512;
    let data = [0x22; 1024];
    changed[at..at + data.len()].copy_from_slice(&data);
    changed[2 * COW_CLUSTER_SIZE..3 * COW_CLUSTER_SIZE].fill(0);
    let delta = tempfile::tempfile().unwrap();
    let next = tempfile::tempfile().unwrap();
    for (run, file) in [&delta, &delta, &next].into_iter().enumerate() {
        let (socket, stats, server) = start_mock_image_server(export.clone(), initial.clone());
        let disk = open(socket, file).unwrap();
        assert!(!disk.read_only() && !disk.writeback());
        assert_eq!(disk.serial(), "system");
        assert_eq!(disk.capacity_bytes(), export.size);
        assert_eq!((disk.logical_block_size(), disk.physical_block_size()), (512, 4096));
        if run == 0 {
            // SAFETY: data remains readable across the two partial cluster writes.
            unsafe { disk.writev(at as u64, &[(data.as_ptr(), data.len())]) }.unwrap();
            disk.write_zeroes((2 * COW_CLUSTER_SIZE) as u64, COW_CLUSTER_SIZE as u64, true).unwrap();
            disk.flush().unwrap();
        }
        let mut read = vec![0; SIZE];
        // SAFETY: the entire buffer is writable for this read.
        unsafe { disk.readv(0, &mut [(read.as_mut_ptr(), SIZE)]) }.unwrap();
        assert!(&read == if run == 2 { &initial } else { &changed });
        drop(disk);
        assert!(server.join().unwrap() == initial);
        let requests = stats.requests.lock().unwrap();
        assert!(!requests.is_empty() && requests.iter().all(|&(op, ..)| op == CMD_READ));
    }
}

#[test]
fn a_throwaway_refuses_a_writable_or_oversized_export_before_touching_the_delta() {
    let huge =
        MockExport { size: u64::MAX - 511, flags: FLAG_HAS_FLAGS | FLAG_READ_ONLY, ..Default::default() };
    for (export, why) in [(MockExport::default(), "writable export"), (huge, "16 TiB")] {
        let (socket, _, server) = start_mock_image_server(export, vec![]);
        let file = tempfile::tempfile().unwrap();
        let error = open(socket, &file).err().unwrap();
        assert!(error.contains(why), "{error}");
        assert_eq!(file.metadata().unwrap().len(), 0);
        server.join().unwrap();
    }
}
