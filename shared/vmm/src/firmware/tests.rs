// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use super::*;
use crate::os::test_link;

thread_local! {
    pub(super) static STOP_AFTER_CHUNK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static DURING_SYNC: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// Runs what a test wants to happen while the disk is busy with a flush.
pub(super) fn during_sync() {
    let hook = DURING_SYNC.take();
    if let Some(hook) = hook {
        hook();
    }
}

#[test]
fn a_short_flash_resumes_filling_at_the_last_written_byte_after_an_interruption() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let original = PFLASH1_SIZE - 3 * UNIFORM_IO_CHUNK as u64;
    file.as_file().set_len(original).unwrap();
    STOP_AFTER_CHUNK.set(true);
    assert!(PFlashNvram::open(file.path()).is_err());
    assert_eq!(file.as_file().metadata().unwrap().len(), original + UNIFORM_IO_CHUNK as u64);
    let flash = PFlashNvram::open(file.path()).unwrap();
    flash.sync().unwrap();
    let mut tail = vec![0; 3 * UNIFORM_IO_CHUNK + 1];
    file.as_file().read_exact_at(&mut tail, original - 1).unwrap();
    assert_eq!(tail[0], 0);
    assert!(tail[1..].iter().all(|&b| b == 0xff));
}

#[test]
fn clearing_flash_status_cannot_hide_a_failed_program_or_erase_from_sync() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let size = 2 * PFLASH_SECTOR_SIZE;
    file.as_file().set_len(size as u64).unwrap();
    let open =
        || PFlashNvram::new_with_backing(size, PFLASH_SECTOR_SIZE, Some(file.reopen().unwrap())).unwrap();
    let flash = open();
    let good = flash.inner.lock().unwrap().file.replace(File::open(file.path()).unwrap());
    flash.write(0, 4, 0x40);
    flash.write(0, 4, 0x1234);
    assert_ne!(flash.read(0, 1) & u64::from(STATUS_PROG_ERR), 0);
    flash.write(0, 4, 0x50);
    let sector = PFLASH_SECTOR_SIZE as u64;
    flash.write(sector, 4, 0x20);
    flash.write(sector, 4, 0xd0);
    flash.reset();
    flash.sync().unwrap_err();
    flash.inner.lock().unwrap().file = good;
    flash.sync().unwrap();
    drop(flash);
    let saved = open();
    assert_eq!(saved.read(0, 4), 0x1234);
    assert_eq!(saved.read(sector, 4), 0xffff_ffff);
    assert_eq!(saved.read(size as u64 - 4, 4), 0xffff_ffff);
}

/// A flash of two sectors on `file`.
fn small_flash(file: File) -> std::sync::Arc<PFlashNvram> {
    PFlashNvram::new_with_backing(2 * PFLASH_SECTOR_SIZE, PFLASH_SECTOR_SIZE, Some(file)).unwrap().into()
}

fn program(flash: &PFlashNvram, offset: u64, value: u64) {
    flash.write(offset, 4, 0x40);
    flash.write(offset, 4, value);
}

#[test]
fn the_guest_can_use_the_flash_during_a_flush() {
    let backing = tempfile::NamedTempFile::new().unwrap();
    let flash = small_flash(backing.reopen().unwrap());
    let guest = std::sync::Arc::clone(&flash);
    let read_only = File::open(backing.path()).unwrap();
    DURING_SYNC.set(Some(Box::new(move || {
        assert!(guest.inner.try_lock().is_ok(), "a flush must not hold the flash");
        program(&guest, 0, 0x1234);
        // This one doesn't reach the file. The flush under way knows nothing of it.
        let good = guest.inner.lock().unwrap().file.replace(read_only).unwrap();
        program(&guest, 8, 0x5678);
        guest.inner.lock().unwrap().file = Some(good);
    })));
    flash.sync().unwrap();
    let stored = |offset| {
        let mut word = [0; 4];
        backing.as_file().read_exact_at(&mut word, offset).unwrap();
        u32::from_le_bytes(word)
    };
    assert_eq!((stored(0), stored(8)), (0x1234, 0xffff_ffff));
    assert_eq!(flash.inner.lock().unwrap().retry, Some(8..12));
    flash.sync().unwrap();
    assert_eq!(stored(8), 0x5678);
    assert_eq!(flash.inner.lock().unwrap().retry, None);
}

#[cfg(unix)]
#[test]
fn after_a_failed_flush_everything_is_written_again() {
    let backing = tempfile::NamedTempFile::new().unwrap();
    let flash = small_flash(backing.reopen().unwrap());
    program(&flash, 0, 0x1234);
    // A pipe can't be flushed.
    let (_read, write) = std::io::pipe().unwrap();
    let pipe = File::from(std::os::fd::OwnedFd::from(write));
    let good = flash.inner.lock().unwrap().file.replace(pipe);
    flash.sync().unwrap_err();
    assert_eq!(flash.inner.lock().unwrap().retry, Some(0..2 * PFLASH_SECTOR_SIZE));
    // The bytes got lost on their way to the disk.
    backing.as_file().write_all_at(&[0; 4], 0).unwrap();
    flash.inner.lock().unwrap().file = good;
    flash.sync().unwrap();
    let mut word = [0; 4];
    backing.as_file().read_exact_at(&mut word, 0).unwrap();
    assert_eq!(u32::from_le_bytes(word), 0x1234);
}

#[test]
fn pflash1_cfi_query_devid_erase_single_and_buffered_program_persist() {
    let dir = tempfile::tempdir().unwrap();
    let vars_path = dir.path().join("vars.fd");
    let file =
        OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&vars_path).unwrap();

    // Use 2 sectors (512 KiB) for fast unit testing with full 256 KiB sector geometry.
    let bank_size = 2 * PFLASH_SECTOR_SIZE;
    let flash = PFlashNvram::new_with_backing(bank_size, PFLASH_SECTOR_SIZE, Some(file)).unwrap();

    // 1. CFI Query: Q / R / Y replicated across 2 x 16-bit interleaved chips.
    flash.write(0, 4, 0x0098_0098);
    assert_eq!(flash.read(0x10 * 4, 4), 0x0051_0051); // 'Q'
    assert_eq!(flash.read(0x11 * 4, 4), 0x0052_0052); // 'R'
    assert_eq!(flash.read(0x12 * 4, 4), 0x0059_0059); // 'Y'
    assert_eq!(flash.read(0x13 * 4, 4), 0x0001_0001); // Intel command set
    assert_eq!(flash.read(0x2A * 4, 4), 0x000B_000B); // write buffer shift
    flash.write(0, 4, 0x00FF_00FF); // Back to Read Array

    // 2. Device ID Query (0x90): 0x89 / 0x18.
    flash.write(0, 4, 0x0090_0090);
    assert_eq!(flash.read(0, 4), 0x0089_0089);
    assert_eq!(flash.read(4, 4), 0x0018_0018);
    flash.write(0, 4, 0x00FF_00FF);

    // 3. Single Word Program (0x40) + Status Register read.
    flash.write(0x100, 4, 0x0040_0040);
    flash.write(0x100, 4, 0xdead_beef);
    assert_eq!(flash.read(0, 4), 0x0080_0080); // Ready
    flash.write(0, 4, 0x00FF_00FF);
    assert_eq!(flash.read(0x100, 4), 0xdead_beef);

    // 4. Buffered Program (0xE8) of 4 words (count = 3) + confirm (0xD0).
    let base = 0x2000u64;
    flash.write(base, 4, 0x00E8_00E8);
    assert_eq!(flash.read(base, 4), 0x0080_0080);
    flash.write(base, 4, 0x0003_0003); // 3 + 1 = 4 words
    for i in 0..4u64 {
        flash.write(base + i * 4, 4, 0x1111_0000 + i);
    }
    flash.write(base, 4, 0x00D0_00D0); // Confirm
    assert_eq!(flash.read(base, 4), 0x0080_0080);
    flash.write(0, 4, 0x00FF_00FF);
    for i in 0..4u64 {
        assert_eq!(flash.read(base + i * 4, 4), 0x1111_0000 + i);
    }

    // 5. Sector Erase (0x20 + 0xD0) clears sector 0 back to 0xFF, leaves sector 1 intact.
    flash.write(PFLASH_SECTOR_SIZE as u64 + 0x10, 4, 0x0040_0040);
    flash.write(PFLASH_SECTOR_SIZE as u64 + 0x10, 4, 0xcafe_babe);
    flash.write(0, 4, 0x00FF_00FF);

    flash.write(0x100, 4, 0x0020_0020);
    flash.write(0x100, 4, 0x00D0_00D0);
    assert_eq!(flash.read(0, 4), 0x0080_0080);
    flash.write(0, 4, 0x00FF_00FF);
    assert_eq!(flash.read(0x100, 4), 0xffff_ffff);
    assert_eq!(flash.read(base, 4), 0xffff_ffff);
    assert_eq!(flash.read(PFLASH_SECTOR_SIZE as u64 + 0x10, 4), 0xcafe_babe);

    // 6. Verify persistence by reopening vars.fd.
    flash.sync().unwrap();
    drop(flash);
    let reopened = OpenOptions::new().read(true).write(true).open(&vars_path).unwrap();
    let flash2 = PFlashNvram::new_with_backing(bank_size, PFLASH_SECTOR_SIZE, Some(reopened)).unwrap();
    assert_eq!(flash2.read(0x100, 4), 0xffff_ffff);
    assert_eq!(flash2.read(PFLASH_SECTOR_SIZE as u64 + 0x10, 4), 0xcafe_babe);
}

#[test]
fn pflash0_rom_reads_firmware_and_handles_ro_cfi_probes() {
    let rom = PFlashRom::from_bytes(&[0x1f, 0x20, 0x03, 0xd5, 0xaa, 0xbb, 0xcc, 0xdd]).unwrap();
    assert_eq!(rom.read(0, 4), 0xd503_201f);
    let mut fetched = [0u8; 4];
    assert!(rom.read_phys(PFLASH0_BASE, &mut fetched));
    assert_eq!(fetched, [0x1f, 0x20, 0x03, 0xd5]);

    // Write CFI query then return to read array.
    rom.write(0, 4, 0x0098_0098);
    assert_eq!(rom.read(0x10 * 4, 4), 0x0051_0051);
    rom.write(0, 4, 0x00FF_00FF);
    assert_eq!(rom.read(0, 4), 0xd503_201f);

    // Program attempt sets error bit without altering ROM contents.
    rom.write(0, 4, 0x0040_0040);
    rom.write(0, 4, 0x1234_5678);
    assert_eq!(rom.read(0, 4) & 0x90, 0x90);
    rom.write(0, 4, 0x00FF_00FF);
    assert_eq!(rom.read(0, 4), 0xd503_201f);
}

#[test]
fn pflash1_sparse_64mib_allocates_only_written_blocks_and_roundtrips() {
    let dir = tempfile::tempdir().unwrap();
    let vars_path = dir.path().join("vars-sparse.fd");

    // Fresh 64 MiB NVRAM: 0 allocated blocks, reads 0xFF everywhere.
    let flash = PFlashNvram::open(&vars_path).unwrap();
    assert_eq!(flash.allocated_blocks(), 0);
    assert_eq!(flash.read(0, 4), 0xffff_ffff);
    assert_eq!(flash.read(PFLASH1_SIZE - 8, 8), u64::MAX);
    // Cross-64 KiB boundary read on unallocated flash returns all 0xFF.
    assert_eq!(flash.read(SPARSE_BLOCK_SIZE as u64 - 2, 4), 0xffff_ffff);

    // Single-word program in block 0 -> allocates exactly 1 block (64 KiB, not 64 MiB).
    flash.write(0x200, 4, 0x0040_0040);
    flash.write(0x200, 4, 0x1234_5678);
    flash.write(0, 4, 0x00FF_00FF);
    assert_eq!(flash.allocated_blocks(), 1);
    assert_eq!(flash.read(0x200, 4), 0x1234_5678);
    assert_eq!(flash.read(SPARSE_BLOCK_SIZE as u64, 4), 0xffff_ffff);

    // Buffered program in block 1 (64 KiB + 0x1000) -> allocates block 1 (2 blocks total).
    let blk1_off = SPARSE_BLOCK_SIZE as u64 + 0x1000;
    flash.write(blk1_off, 4, 0x00E8_00E8);
    flash.write(blk1_off, 4, 0x0001_0001); // 2 words
    flash.write(blk1_off, 4, 0xaabb_ccdd);
    flash.write(blk1_off + 4, 4, 0xeeff_0011);
    flash.write(blk1_off, 4, 0x00D0_00D0);
    flash.write(0, 4, 0x00FF_00FF);
    assert_eq!(flash.allocated_blocks(), 2);
    assert_eq!(flash.read(blk1_off, 4), 0xaabb_ccdd);
    assert_eq!(flash.read(blk1_off + 4, 4), 0xeeff_0011);

    // Reopen persisted 64 MiB vars.fd: still loads ONLY the 2 non-0xFF blocks!
    flash.sync().unwrap();
    drop(flash);
    let reloaded = PFlashNvram::open(&vars_path).unwrap();
    assert_eq!(reloaded.allocated_blocks(), 2);
    assert_eq!(reloaded.read(0x200, 4), 0x1234_5678);
    assert_eq!(reloaded.read(blk1_off, 4), 0xaabb_ccdd);
    assert_eq!(reloaded.read(blk1_off + 4, 4), 0xeeff_0011);
    assert_eq!(reloaded.read(32 * 1024 * 1024, 8), u64::MAX);

    // Sector erase (256 KiB sector 0 covering blocks 0..4) drops both blocks back to 0!
    reloaded.write(0, 4, 0x0020_0020);
    reloaded.write(0, 4, 0x00D0_00D0);
    reloaded.write(0, 4, 0x00FF_00FF);
    assert_eq!(reloaded.allocated_blocks(), 0);
    assert_eq!(reloaded.read(0x200, 4), 0xffff_ffff);
    assert_eq!(reloaded.read(blk1_off, 4), 0xffff_ffff);

    // Reopening after erase still allocates 0 blocks.
    reloaded.sync().unwrap();
    drop(reloaded);
    let after_erase = PFlashNvram::open(&vars_path).unwrap();
    assert_eq!(after_erase.allocated_blocks(), 0);
    assert_eq!(after_erase.read(0x200, 4), 0xffff_ffff);
}

#[test]
fn pflash1_sparse_edk2_all_zero_vars_allocates_only_active_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let vars_path = dir.path().join("vars-edk2-zeros.fd");

    // Simulate real EDK2 64 MiB vars.fd:
    // - 1,012 blocks of 0x00 (sparse zero-filled file via set_len)
    // - 8 blocks of 0xFF (erased sectors at blocks 4..12)
    // - 4 active non-uniform blocks (blocks 0..4)
    {
        let f =
            OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&vars_path).unwrap();
        f.set_len(PFLASH1_SIZE).unwrap();
        for blk in 0..4usize {
            let off = (blk * SPARSE_BLOCK_SIZE) as u64;
            f.write_all_at(&[0x55, 0xAA, blk as u8, 0x11], off + 0x10).unwrap();
        }
        let ff_block = vec![0xffu8; SPARSE_BLOCK_SIZE];
        for blk in 4..12usize {
            f.write_all_at(&ff_block, (blk * SPARSE_BLOCK_SIZE) as u64).unwrap();
        }
        f.sync_data().unwrap();
    }

    let flash = PFlashNvram::open(&vars_path).unwrap();
    assert_eq!(flash.allocated_blocks(), 4);

    // Reads across data, 0xFF, and 0x00 blocks (including 64 KiB boundary).
    assert_eq!(flash.read(0x10, 4), 0x1100_aa55);
    assert_eq!(flash.read(4 * SPARSE_BLOCK_SIZE as u64, 4), 0xffff_ffff);
    assert_eq!(flash.read(12 * SPARSE_BLOCK_SIZE as u64, 8), 0);
    assert_eq!(flash.read(PFLASH1_SIZE - 8, 8), 0);
    // Boundary crossing from block 11 (0xFF) into block 12 (0x00).
    assert_eq!(flash.read(12 * SPARSE_BLOCK_SIZE as u64 - 2, 4), 0x0000_ffff);

    // Writing zero to an AllZero block stays unallocated.
    let zero_off = 16 * SPARSE_BLOCK_SIZE as u64 + 0x100;
    flash.write(zero_off, 4, 0x0040_0040);
    flash.write(zero_off, 4, 0x0000_0000);
    flash.write(0, 4, 0x00FF_00FF);
    assert_eq!(flash.allocated_blocks(), 4);

    // Writing non-zero to an AllZero block allocates only that 1 block and preserves surrounding 0x00s.
    flash.write(zero_off, 4, 0x0040_0040);
    flash.write(zero_off, 4, 0xdead_c0de);
    flash.write(0, 4, 0x00FF_00FF);
    assert_eq!(flash.allocated_blocks(), 5);
    assert_eq!(flash.read(zero_off, 4), 0xdead_c0de);
    assert_eq!(flash.read(zero_off - 4, 4), 0);
    assert_eq!(flash.read(zero_off + 4, 4), 0);

    // Writing back to zero collapses that block back to AllZero.
    flash.write(zero_off, 4, 0x0040_0040);
    flash.write(zero_off, 4, 0x0000_0000);
    flash.write(0, 4, 0x00FF_00FF);
    assert_eq!(flash.allocated_blocks(), 4);
    assert_eq!(flash.read(zero_off, 4), 0);

    // Sector erase (256 KiB) over an AllZero sector turns it cleanly into AllFf (0 heap allocs).
    let sector4 = 4 * PFLASH_SECTOR_SIZE as u64; // blocks 16..20
    flash.write(sector4, 4, 0x0020_0020);
    flash.write(sector4, 4, 0x00D0_00D0);
    flash.write(0, 4, 0x00FF_00FF);
    assert_eq!(flash.allocated_blocks(), 4);
    assert_eq!(flash.read(sector4, 8), u64::MAX);
    assert_eq!(flash.read(sector4 + PFLASH_SECTOR_SIZE as u64, 8), 0);

    // Reopen persisted file: still 4 allocated blocks, exact values preserved.
    flash.sync().unwrap();
    drop(flash);
    let reopened = PFlashNvram::open(&vars_path).unwrap();
    assert_eq!(reopened.allocated_blocks(), 4);
    assert_eq!(reopened.read(0x10, 4), 0x1100_aa55);
    assert_eq!(reopened.read(sector4, 8), u64::MAX);
    assert_eq!(reopened.read(sector4 + PFLASH_SECTOR_SIZE as u64, 8), 0);
}

/// Buffered program of `words` from `offset` on, up to and with the confirmation.
fn program_buffer(flash: &PFlashNvram, offset: u64, words: &[(u64, u32)]) {
    flash.write(offset, 4, 0x00e8_00e8);
    flash.write(offset, 4, words.len() as u64 - 1);
    for &(at, word) in words {
        flash.write(at, 4, u64::from(word));
    }
    flash.write(offset, 4, 0x00d0_00d0);
}

const READ_ARRAY: u64 = 0x00ff_00ff;

#[test]
fn any_command_ends_a_cfi_query() {
    let rom = PFlashRom::from_bytes(&[0x1f, 0x20, 0x03, 0xd5]).unwrap();
    let nvram = PFlashNvram::new_with_backing(PFLASH_SECTOR_SIZE, PFLASH_SECTOR_SIZE, None).unwrap();
    let banks: [(&dyn MmioDevice, u64); 2] = [(&rom, 0xd503_201f), (&nvram, 0xffff_ffff)];
    for (bank, array) in banks {
        for reset in [0x00f0_00f0, READ_ARRAY, 0] {
            bank.write(0, 4, 0x0098_0098);
            assert_eq!(bank.read(0x10 * 4, 4), 0x0051_0051);
            bank.write(0, 4, reset);
            assert_eq!(bank.read(0, 4), array, "{} after {reset:#x}", bank.name());
        }
        bank.write(0, 4, 0x0098_0098);
        bank.write(0, 4, 0x0090_0090);
        assert_eq!(bank.read(0, 4), 0x0089_0089, "{}", bank.name());
        bank.write(0, 4, READ_ARRAY);
    }
}

#[test]
fn a_reset_ends_whatever_the_guest_was_doing_with_either_bank() {
    let rom = PFlashRom::from_bytes(&[0x1f, 0x20, 0x03, 0xd5]).unwrap();
    let nvram = PFlashNvram::new_with_backing(PFLASH_SECTOR_SIZE, PFLASH_SECTOR_SIZE, None).unwrap();
    program(&nvram, 0, 0x1234);
    let banks: [(&dyn MmioDevice, u64); 2] = [(&rom, 0xd503_201f), (&nvram, 0x1234)];
    for (bank, array) in banks {
        // Halfway into an erase, with an error in the status.
        bank.write(0, 4, 0x0040_0040);
        bank.write(PFLASH1_SIZE, 4, 0);
        bank.write(0, 4, 0x0020_0020);
        bank.reset();
        assert_eq!(bank.read(0, 4), array, "{}", bank.name());
        bank.write(0, 4, 0x0070_0070);
        assert_eq!(bank.read(0, 4), 0x0080_0080, "{}", bank.name());
    }
}

#[test]
fn a_buffered_write_fails_for_its_own_errors_alone() {
    let flash = PFlashNvram::new_with_backing(PFLASH_SECTOR_SIZE, PFLASH_SECTOR_SIZE, None).unwrap();
    let base = 0x2000;
    // A word outside its buffer: none of it is programmed, and the guest finds out.
    program_buffer(&flash, base, &[(base, 1), (base + WRITEBLOCK_SIZE as u64, 2)]);
    assert_ne!(flash.read(base, 1) & u64::from(STATUS_PROG_ERR), 0);
    flash.write(0, 4, READ_ARRAY);
    assert_eq!(flash.read(base, 4), 0xffff_ffff);
    // The error stays in the status, as nobody cleared it, and the next write goes through all the same.
    program_buffer(&flash, base, &[(base, 3), (base + 4, 4)]);
    assert_ne!(flash.read(base, 1) & u64::from(STATUS_PROG_ERR), 0);
    flash.write(0, 4, READ_ARRAY);
    assert_eq!((flash.read(base, 4), flash.read(base + 4, 4)), (3, 4));
    // One that is broken off says nothing of the next.
    flash.write(base, 4, 0x00e8_00e8);
    flash.write(base, 4, 0);
    flash.write(base, 4, 5);
    flash.write(base, 4, READ_ARRAY);
    assert_eq!(flash.read(base, 4), 3);
}

#[test]
fn an_operation_is_on_the_disk_before_the_next_and_words_in_a_row_go_together() {
    let flash = small_flash(tempfile::tempfile().unwrap());
    let synced = |what: &dyn Fn()| {
        let seen = std::rc::Rc::new(std::cell::Cell::new(false));
        let hook = std::rc::Rc::clone(&seen);
        let guest = std::sync::Arc::clone(&flash);
        DURING_SYNC.set(Some(Box::new(move || {
            assert!(guest.inner.try_lock().is_ok(), "the other vCPUs must not wait for the disk");
            hook.set(true);
        })));
        what();
        DURING_SYNC.set(None);
        seen.get()
    };
    assert!(!synced(&|| flash.write(0, 4, READ_ARRAY)), "nothing has changed");
    let words = || {
        for word in 0..3 {
            program(&flash, word * 4, word);
            flash.write(0, 4, 0x0070_0070);
        }
    };
    assert!(!synced(&words));
    assert!(synced(&|| flash.write(0, 4, READ_ARRAY)));
    assert!(!synced(&|| flash.write(0, 4, READ_ARRAY)));
    assert!(synced(&|| program_buffer(&flash, 0x1000, &[(0x1000, 7)])));
    let erase = || {
        flash.write(0, 4, 0x0020_0020);
        flash.write(0, 4, 0x00d0_00d0);
    };
    assert!(synced(&erase));
}

#[cfg(unix)]
#[test]
fn a_barrier_that_fails_is_in_the_status_and_everything_is_written_again() {
    for (what, error) in [("erase", STATUS_ERASE_ERR), ("program", STATUS_PROG_ERR)] {
        let backing = tempfile::NamedTempFile::new().unwrap();
        let flash = small_flash(backing.reopen().unwrap());
        // It takes the bytes, and can't be flushed.
        let (_read, write) = std::os::unix::net::UnixStream::pair().unwrap();
        let socket = File::from(std::os::fd::OwnedFd::from(write));
        let good = flash.inner.lock().unwrap().file.replace(socket);
        // As if they had arrived: only the barrier is what fails here.
        flash.inner.lock().unwrap().unsynced = true;
        let commit = flash.inner.lock().unwrap().commit(error).unwrap();
        flash.commit(commit);
        flash.write(0, 4, 0x0070_0070);
        assert_ne!(flash.read(0, 1) & u64::from(error), 0, "{what}");
        assert_eq!(flash.inner.lock().unwrap().retry, Some(0..2 * PFLASH_SECTOR_SIZE), "{what}");
        flash.inner.lock().unwrap().file = good;
        flash.sync().unwrap();
        assert_eq!(flash.inner.lock().unwrap().retry, None);
    }
}

#[cfg(unix)]
#[test]
fn the_variables_are_one_vms_and_one_accounts() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let (old, new) = (dir.path().join("old.fd"), dir.path().join("new.fd"));
    std::fs::write(&old, [0xff; 4096]).unwrap();
    std::fs::set_permissions(&old, PermissionsExt::from_mode(0o644)).unwrap();
    for path in [old, new] {
        let flash = PFlashNvram::open(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let refused = PFlashNvram::open(&path).err().unwrap();
        assert_eq!(refused.kind(), io::ErrorKind::ResourceBusy, "{refused}");
        drop(flash);
        PFlashNvram::open(&path).unwrap();
    }
}

#[test]
fn pflash_open_rejects_symlinks_and_directories() {
    let dir = tempfile::tempdir().unwrap();
    let code = dir.path().join("code.fd");
    let vars = dir.path().join("vars.fd");
    std::fs::write(&code, [0xaa_u8; 4096]).unwrap();
    std::fs::write(&vars, [0xff_u8; 4096]).unwrap();

    let code_link = dir.path().join("code-link.fd");
    let vars_link = dir.path().join("vars-link.fd");
    if test_link(&code, &code_link) && test_link(&vars, &vars_link) {
        assert!(PFlashRom::from_file(&code_link).is_err(), "symlink pflash0 must fail");
        assert!(PFlashNvram::open(&vars_link).is_err(), "symlink pflash1 must fail");
    }
    assert!(PFlashRom::from_file(dir.path()).is_err(), "directory pflash0 must fail");
    assert!(PFlashRom::from_file(&code).is_ok());

    assert!(PFlashNvram::open(dir.path()).is_err(), "directory pflash1 must fail");
    assert!(PFlashNvram::open(&vars).is_ok());
}

#[cfg(unix)]
#[test]
fn pflash0_host_mapping_is_mprotected_read_only() {
    let rom = PFlashRom::from_bytes(&[0x1f, 0x20, 0x03, 0xd5]).unwrap();
    let ptr = rom.host_ptr();
    // SAFETY: child performs only a `prctl`, one volatile store into `ptr` and `_exit(0)` with no locks/alloc.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        // SAFETY: testing that writing to `PROT_READ` ROM triggers SIGBUS/SIGSEGV.
        unsafe {
            // The child has a copy of every file the other tests have open, with its lock, until its core
            // is dumped, which can take seconds. So it leaves none.
            #[cfg(target_os = "linux")]
            libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
            core::ptr::write_volatile(ptr, 0x99);
            libc::_exit(0);
        }
    }
    let mut status: libc::c_int = 0;
    // SAFETY: waiting for our direct child `pid`.
    let waited = unsafe { libc::waitpid(pid, &raw mut status, 0) };
    assert_eq!(waited, pid);
    assert!(libc::WIFSIGNALED(status), "expected write to PROT_READ pflash0 to fault, status={status}");
    let sig = libc::WTERMSIG(status);
    assert!(sig == libc::SIGBUS || sig == libc::SIGSEGV, "unexpected fault signal {sig}");
}

#[test]
fn concurrent_vcpu_write_waits_for_erase_barrier_while_status_read_observes_busy() {
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    let backing = tempfile::NamedTempFile::new().unwrap();
    let flash = small_flash(backing.reopen().unwrap());
    program(&flash, 0, 0x1122_3344);
    flash.write(0, 4, 0xff); // commit single-word run before testing erase barrier

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let eraser = Arc::clone(&flash);
    let t_erase = std::thread::spawn(move || {
        DURING_SYNC.set(Some(Box::new(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        })));
        eraser.write(0, 4, 0x20);
        eraser.write(0, 4, 0xd0);
    });

    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // Independent read on another vCPU must not block and must see STATUS_READY clear while barrier runs.
    let status_during_barrier = flash.read(0, 1) as u8;
    assert_eq!(status_during_barrier & STATUS_READY, 0, "STATUS_READY must stay clear during barrier");

    // A second vCPU attempting to program must wait until the erase barrier finishes.
    let (prog_done_tx, prog_done_rx) = mpsc::channel();
    let programmer = Arc::clone(&flash);
    let t_prog = std::thread::spawn(move || {
        program(&programmer, 0, 0xdead_beef);
        let _ = prog_done_tx.send(());
    });
    assert!(
        prog_done_rx.recv_timeout(Duration::from_millis(50)).is_err(),
        "concurrent write must not overtake an in-flight erase barrier"
    );

    release_tx.send(()).unwrap();
    t_erase.join().unwrap();
    prog_done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    t_prog.join().unwrap();

    flash.write(0, 4, 0xff);
    assert_eq!(flash.read(0, 4), 0xdead_beef);
}
