// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What a DMA request may ask for.

use super::*;

#[test]
fn a_dma_request_that_makes_no_sense_ends_in_an_error_and_changes_nothing() {
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 4 * host_page_size()).unwrap());
    let fw = FwCfg::new(1, mem.clone());
    fw.add_string("opt/test/file", "0123456789");
    let (desc, dst) = (RAM_BASE + 0x100, RAM_BASE + 0x2000);
    let (sel, _) = find_file_dir_entry(&fw, &mem, "opt/test/file").unwrap();
    let selected = u32::from(sel) << 16 | FW_CFG_DMA_CTL_SELECT;
    let ask = |control, len| dma_exec(&fw, &mem, desc, control, len, dst);
    let read = || {
        let mut got = [0; 2];
        mem.read_bytes(dst, &mut got).unwrap();
        got
    };
    assert_eq!(ask(selected | FW_CFG_DMA_CTL_READ, 2), 0);
    assert_eq!(&read(), b"01");
    let (r, s, w) = (FW_CFG_DMA_CTL_READ, FW_CFG_DMA_CTL_SKIP, FW_CFG_DMA_CTL_WRITE);
    let signature = u32::from(FW_CFG_SIGNATURE) << 16 | FW_CFG_DMA_CTL_SELECT;
    for wrong in [r | s, r | w, s | w, r | s | w, r | FW_CFG_DMA_CTL_ERROR, r | 0x20, r | 0x8000, 0x40] {
        for selecting in [0, signature] {
            assert_eq!(ask(selecting | wrong, 2), FW_CFG_DMA_CTL_ERROR, "{wrong:#x}");
            assert_eq!(&read(), b"01", "{wrong:#x}");
        }
    }
    // Still at the same place of the same file.
    assert_eq!(ask(r, 2), 0);
    assert_eq!(&read(), b"23");
}

#[test]
fn a_file_that_is_not_there_is_an_error_and_a_kernel_that_was_not_given_is_empty() {
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 4 * host_page_size()).unwrap());
    let fw = FwCfg::new(1, mem.clone());
    let (desc, dst) = (RAM_BASE + 0x100, RAM_BASE + 0x2000);
    let ask = |selector: u16, what| {
        let control = u32::from(selector) << 16 | FW_CFG_DMA_CTL_SELECT | what;
        dma_exec(&fw, &mem, desc, control, 4, dst)
    };
    for missing in [FW_CFG_FILE_FIRST + 100, 0x8003, u16::MAX] {
        for what in [FW_CFG_DMA_CTL_READ, FW_CFG_DMA_CTL_SKIP, FW_CFG_DMA_CTL_WRITE, 0] {
            assert_eq!(ask(missing, what), FW_CFG_DMA_CTL_ERROR, "{missing:#x} {what}");
        }
    }
    for size in [FW_CFG_KERNEL_SIZE, FW_CFG_INITRD_SIZE, FW_CFG_CMDLINE_SIZE, FW_CFG_SETUP_SIZE] {
        mem.write_bytes(dst, &[0xa5; 4]).unwrap();
        assert_eq!(ask(size, FW_CFG_DMA_CTL_READ), 0, "{size:#x}");
        assert_eq!(mem.read_u32_le(dst), Some(0), "{size:#x}");
    }
}

#[test]
fn a_dma_read_goes_only_so_far_past_the_end_of_its_file() {
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 2 * FW_CFG_MAX_DMA_PADDING).unwrap());
    let fw = FwCfg::new(1, mem.clone());
    fw.add_string("opt/test/file", "0123456789");
    let (desc, dst) = (RAM_BASE + 0x100, RAM_BASE + 0x1_0000);
    let (sel, len) = find_file_dir_entry(&fw, &mem, "opt/test/file").unwrap();
    let read = u32::from(sel) << 16 | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ;
    let most = len + FW_CFG_MAX_DMA_PADDING as u32;
    mem.write_bytes(dst, b"untouched").unwrap();
    assert_eq!(dma_exec(&fw, &mem, desc, read, most + 1, dst), FW_CFG_DMA_CTL_ERROR);
    let mut got = [0; 9];
    mem.read_bytes(dst, &mut got).unwrap();
    assert_eq!(&got, b"untouched");
    assert_eq!(dma_exec(&fw, &mem, desc, read, most, dst), 0);
    // From the end on all of it is padding.
    assert_eq!(dma_exec(&fw, &mem, desc, FW_CFG_DMA_CTL_READ, most, dst), FW_CFG_DMA_CTL_ERROR);
}
