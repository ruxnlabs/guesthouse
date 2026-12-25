// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Atomic BAR-4 FS descriptor and FUSE output header read/write helpers.

use super::super::shm::FuseOutHeader;
use crate::shm::{shm_read_bytes, shm_write_bytes};
use guesthouse_kosm_bus_proto::{KosmFsNotifyDesc, KosmFsRepDesc, KosmFsReqDesc};
use std::mem::{offset_of, size_of};

const _: () = {
    assert!(size_of::<KosmFsReqDesc>() == 32);
    assert!(offset_of!(KosmFsReqDesc, token) == 0);
    assert!(offset_of!(KosmFsReqDesc, len) == 8);
    assert!(offset_of!(KosmFsReqDesc, aux) == 12);
    assert!(offset_of!(KosmFsReqDesc, slot) == 16);
    assert!(offset_of!(KosmFsReqDesc, flags) == 18);
    assert!(offset_of!(KosmFsReqDesc, _pad) == 20);
    assert!(offset_of!(KosmFsReqDesc, _reserved) == 24);

    assert!(size_of::<KosmFsRepDesc>() == 32);
    assert!(offset_of!(KosmFsRepDesc, token) == 0);
    assert!(offset_of!(KosmFsRepDesc, len) == 8);
    assert!(offset_of!(KosmFsRepDesc, error) == 12);
    assert!(offset_of!(KosmFsRepDesc, slot) == 16);
    assert!(offset_of!(KosmFsRepDesc, flags) == 18);
    assert!(offset_of!(KosmFsRepDesc, _pad) == 20);
    assert!(offset_of!(KosmFsRepDesc, _reserved) == 24);

    assert!(size_of::<KosmFsNotifyDesc>() == 32);
    assert!(offset_of!(KosmFsNotifyDesc, seq) == 0);
    assert!(offset_of!(KosmFsNotifyDesc, len) == 8);
    assert!(offset_of!(KosmFsNotifyDesc, notify_code) == 12);
    assert!(offset_of!(KosmFsNotifyDesc, slot) == 16);
    assert!(offset_of!(KosmFsNotifyDesc, flags) == 18);
    assert!(offset_of!(KosmFsNotifyDesc, _pad) == 20);
    assert!(offset_of!(KosmFsNotifyDesc, _reserved) == 24);

    assert!(size_of::<FuseOutHeader>() == 16);
    assert!(offset_of!(FuseOutHeader, len) == 0);
    assert!(offset_of!(FuseOutHeader, error) == 4);
    assert!(offset_of!(FuseOutHeader, unique) == 8);
};

/// Atomically snapshots one 32-byte `KosmFsReqDesc` from guest-writable BAR-4 SHM.
///
/// # Safety
/// `ptr` must point to 32 readable bytes inside a live mapped SHM region.
#[inline]
pub(super) unsafe fn read_req_desc_atomic(ptr: *const KosmFsReqDesc) -> KosmFsReqDesc {
    let mut raw = [0u8; 32];
    // SAFETY: Caller guarantees `ptr` covers 32 readable bytes inside mapped SHM.
    unsafe { shm_read_bytes(ptr.cast::<u8>(), &mut raw) };
    KosmFsReqDesc {
        token: u64::from_ne_bytes(raw[0..8].try_into().unwrap()),
        len: u32::from_ne_bytes(raw[8..12].try_into().unwrap()),
        aux: u32::from_ne_bytes(raw[12..16].try_into().unwrap()),
        slot: u16::from_ne_bytes(raw[16..18].try_into().unwrap()),
        flags: u16::from_ne_bytes(raw[18..20].try_into().unwrap()),
        _pad: u32::from_ne_bytes(raw[20..24].try_into().unwrap()),
        _reserved: u64::from_ne_bytes(raw[24..32].try_into().unwrap()),
    }
}

/// Atomically writes one 32-byte `KosmFsRepDesc` into guest-writable BAR-4 SHM.
///
/// # Safety
/// `ptr` must point to 32 writable bytes inside a live mapped SHM region.
#[inline]
pub(super) unsafe fn write_rep_desc_atomic(ptr: *mut KosmFsRepDesc, desc: KosmFsRepDesc) {
    let mut raw = [0u8; 32];
    raw[0..8].copy_from_slice(&desc.token.to_ne_bytes());
    raw[8..12].copy_from_slice(&desc.len.to_ne_bytes());
    raw[12..16].copy_from_slice(&desc.error.to_ne_bytes());
    raw[16..18].copy_from_slice(&desc.slot.to_ne_bytes());
    raw[18..20].copy_from_slice(&desc.flags.to_ne_bytes());
    raw[20..24].copy_from_slice(&desc._pad.to_ne_bytes());
    raw[24..32].copy_from_slice(&desc._reserved.to_ne_bytes());
    // SAFETY: Caller guarantees `ptr` covers 32 writable bytes inside mapped SHM.
    unsafe { shm_write_bytes(ptr.cast::<u8>(), &raw) };
}

/// Atomically writes one 32-byte `KosmFsNotifyDesc` into guest-writable BAR-4 SHM.
///
/// # Safety
/// `ptr` must point to 32 writable bytes inside a live mapped SHM region.
#[inline]
pub(super) unsafe fn write_notify_desc_atomic(ptr: *mut KosmFsNotifyDesc, desc: KosmFsNotifyDesc) {
    let mut raw = [0u8; 32];
    raw[0..8].copy_from_slice(&desc.seq.to_ne_bytes());
    raw[8..12].copy_from_slice(&desc.len.to_ne_bytes());
    raw[12..16].copy_from_slice(&desc.notify_code.to_ne_bytes());
    raw[16..18].copy_from_slice(&desc.slot.to_ne_bytes());
    raw[18..20].copy_from_slice(&desc.flags.to_ne_bytes());
    raw[20..24].copy_from_slice(&desc._pad.to_ne_bytes());
    raw[24..32].copy_from_slice(&desc._reserved.to_ne_bytes());
    // SAFETY: Caller guarantees `ptr` covers 32 writable bytes inside mapped SHM.
    unsafe { shm_write_bytes(ptr.cast::<u8>(), &raw) };
}

/// Atomically writes one 16-byte `FuseOutHeader` into a guest-writable BAR-4 slot.
///
/// # Safety
/// `ptr` must point to 16 writable bytes inside a live mapped SHM region.
#[inline]
pub(super) unsafe fn write_fuse_out_header_atomic(ptr: *mut u8, hdr: FuseOutHeader) {
    let mut raw = [0u8; 16];
    raw[0..4].copy_from_slice(&hdr.len.to_ne_bytes());
    raw[4..8].copy_from_slice(&hdr.error.to_ne_bytes());
    raw[8..16].copy_from_slice(&hdr.unique.to_ne_bytes());
    // SAFETY: Caller guarantees `ptr` covers 16 writable bytes inside mapped SHM.
    unsafe { shm_write_bytes(ptr, &raw) };
}
