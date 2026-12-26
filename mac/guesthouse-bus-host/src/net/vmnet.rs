// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Bridged networking backend for `net-helper` backed by macOS `vmnet.framework`
//! (`VMNET_BRIDGED_MODE`) via `src/net/vmnet_bridged.c`.
//!

use super::bridged::{BridgedBackend, MIN_RX_BUF_LEN};
use crate::shm::{PipePair, drain_pipe_fd};
use std::ffi::{CString, c_char, c_int};
use std::io;
use std::os::fd::RawFd;

const VMNET_SUCCESS: u32 = 1000;
const VMNET_FAILURE: u32 = 1001;
const VMNET_MEM_FAILURE: u32 = 1002;
const VMNET_INVALID_ARGUMENT: u32 = 1003;
const VMNET_SETUP_INCOMPLETE: u32 = 1004;
const VMNET_INVALID_ACCESS: u32 = 1005;
const VMNET_PACKET_TOO_BIG: u32 = 1006;
const VMNET_BUFFER_EXHAUSTED: u32 = 1007;
const VMNET_TOO_MANY_PACKETS: u32 = 1008;
const VMNET_SHARING_SERVICE_BUSY: u32 = 1009;
const VMNET_NOT_AUTHORIZED: u32 = 1010;

const VMNET_WRITE_BATCH_CHUNK: usize = 64;

#[repr(C)]
struct GhVmnetHandle {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn gh_vmnet_open_bridged(
        ifname: *const c_char,
        wake_wr_fd: c_int,
        out_handle: *mut *mut GhVmnetHandle,
        out_mtu: *mut u32,
        out_max_pkt_size: *mut u32,
        out_status: *mut u32,
    ) -> c_int;
    fn gh_vmnet_read(handle: *mut GhVmnetHandle, buf: *mut u8, buf_len: usize, out_status: *mut u32)
    -> isize;
    fn gh_vmnet_write(handle: *mut GhVmnetHandle, buf: *const u8, len: usize, out_status: *mut u32) -> c_int;
    fn gh_vmnet_read_batch(
        handle: *mut GhVmnetHandle,
        buf: *mut u8,
        slot_len: usize,
        max_pkts: usize,
        out_lens: *mut usize,
        out_status: *mut u32,
    ) -> isize;
    fn gh_vmnet_write_batch(
        handle: *mut GhVmnetHandle,
        bufs: *const *const u8,
        lens: *const usize,
        count: usize,
        out_status: *mut u32,
    ) -> isize;
    fn gh_vmnet_close(handle: *mut GhVmnetHandle);
}

fn vmnet_error(op: &str, ifname: Option<&str>, status: u32) -> io::Error {
    let target = ifname.map(|s| format!(" on interface '{s}'")).unwrap_or_default();
    match status {
        VMNET_INVALID_ACCESS | VMNET_NOT_AUTHORIZED => io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "vmnet {op}{target} denied (status {status}): bridged networking requires the com.apple.vm.networking entitlement or root privileges"
            ),
        ),
        VMNET_INVALID_ARGUMENT => io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "vmnet {op}{target} rejected argument (status {status}): verify the host network interface name exists and supports bridging"
            ),
        ),
        VMNET_SHARING_SERVICE_BUSY => io::Error::new(
            io::ErrorKind::ResourceBusy,
            format!("vmnet {op}{target} failed (status {status}): conflicting macOS sharing service is busy"),
        ),
        VMNET_MEM_FAILURE => io::Error::new(
            io::ErrorKind::OutOfMemory,
            format!("vmnet {op}{target} failed (status {status}): memory allocation failure"),
        ),
        VMNET_SETUP_INCOMPLETE => {
            io::Error::other(format!("vmnet {op}{target} failed (status {status}): setup incomplete"))
        }
        VMNET_PACKET_TOO_BIG => io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("vmnet {op}{target} failed (status {status}): packet larger than interface MTU"),
        ),
        VMNET_BUFFER_EXHAUSTED => io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("vmnet {op}{target} failed (status {status}): kernel buffers exhausted"),
        ),
        VMNET_TOO_MANY_PACKETS => io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("vmnet {op}{target} failed (status {status}): too many packets"),
        ),
        VMNET_FAILURE => io::Error::other(format!(
            "vmnet {op}{target} failed (status {status}): check that the interface exists and the binary has com.apple.vm.networking entitlement or root privileges"
        )),
        other => io::Error::other(format!("vmnet {op}{target} failed (status {other})")),
    }
}

/// Real macOS `vmnet.framework` bridged interface handle.
pub(crate) struct VmnetBridgedBackend {
    handle: *mut GhVmnetHandle,
    wake_pipe: PipePair,
    mtu: u32,
    max_packet_size: usize,
}

// SAFETY: `GhVmnetHandle` is exclusively accessed via `&mut self` (read/write) or `Drop`
// (close), and its internal dispatch queue only writes a single wake byte to `wake_pipe`'s
// write fd, which stays open until after `gh_vmnet_close` returns in `Drop`.
unsafe impl Send for VmnetBridgedBackend {}

impl VmnetBridgedBackend {
    pub(crate) fn open(ifname: &str) -> io::Result<Self> {
        let trimmed = ifname.trim();
        if trimmed.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "vmnet bridged interface name must not be empty",
            ));
        }
        let c_ifname = CString::new(trimmed).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "vmnet bridged interface name must not contain NUL bytes",
            )
        })?;
        let wake_pipe = PipePair::new()?;
        let mut handle: *mut GhVmnetHandle = std::ptr::null_mut();
        let mut mtu: u32 = 0;
        let mut max_pkt_size: u32 = 0;
        let mut status: u32 = VMNET_FAILURE;

        // SAFETY: `c_ifname` is a valid NUL-terminated string, `wake_pipe.write_fd()` is valid
        // for the lifetime of the handle (closed after `gh_vmnet_close`), and all out-pointers
        // are valid aligned stack locals.
        let rc = unsafe {
            gh_vmnet_open_bridged(
                c_ifname.as_ptr(),
                wake_pipe.write_fd(),
                &mut handle,
                &mut mtu,
                &mut max_pkt_size,
                &mut status,
            )
        };
        if rc != 0 || handle.is_null() {
            return Err(vmnet_error("start", Some(trimmed), status));
        }
        let max_packet_size = (max_pkt_size as usize).max(MIN_RX_BUF_LEN);
        Ok(Self { handle, wake_pipe, mtu: mtu.max(576), max_packet_size })
    }
}

impl BridgedBackend for VmnetBridgedBackend {
    #[inline]
    fn wake_fd(&self) -> RawFd {
        self.wake_pipe.read_fd()
    }

    #[inline]
    fn drain_wake(&self) {
        let _ = drain_pipe_fd(self.wake_pipe.read_fd());
    }

    fn read_packet(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        let mut status: u32 = VMNET_SUCCESS;
        // SAFETY: `self.handle` is a live handle returned by `gh_vmnet_open_bridged`, and
        // `buf` is valid writable memory of length `buf.len()`.
        let n = unsafe { gh_vmnet_read(self.handle, buf.as_mut_ptr(), buf.len(), &mut status) };
        if n < 0 {
            return Err(vmnet_error("read", None, status));
        }
        if n == 0 { Ok(None) } else { Ok(Some(n as usize)) }
    }

    fn write_packet(&mut self, frame: &[u8]) -> io::Result<()> {
        let mut status: u32 = VMNET_SUCCESS;
        // SAFETY: `self.handle` is a live handle returned by `gh_vmnet_open_bridged`, and
        // `frame` is valid readable memory of length `frame.len()`.
        let rc = unsafe { gh_vmnet_write(self.handle, frame.as_ptr(), frame.len(), &mut status) };
        if rc != 0 {
            return Err(vmnet_error("write", None, status));
        }
        Ok(())
    }

    fn read_packets_batch(
        &mut self,
        buf: &mut [u8],
        slot_len: usize,
        lengths: &mut [usize],
    ) -> io::Result<usize> {
        if lengths.is_empty() {
            return Ok(0);
        }
        if slot_len == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "vmnet batch slot_len must be non-zero"));
        }
        let max_pkts = lengths.len().min(buf.len() / slot_len);
        if max_pkts == 0 {
            return Ok(0);
        }
        let mut status: u32 = VMNET_SUCCESS;
        // SAFETY: `self.handle` is a live handle returned by `gh_vmnet_open_bridged`, `buf`
        // holds at least `max_pkts * slot_len` writable bytes, and `lengths` holds at least
        // `max_pkts` writable `usize` entries.
        let n = unsafe {
            gh_vmnet_read_batch(
                self.handle,
                buf.as_mut_ptr(),
                slot_len,
                max_pkts,
                lengths.as_mut_ptr(),
                &mut status,
            )
        };
        if n < 0 {
            return Err(vmnet_error("read_batch", None, status));
        }
        Ok((n as usize).min(max_pkts))
    }

    fn write_packets_batch(&mut self, frames: &[&[u8]]) -> io::Result<usize> {
        if frames.is_empty() {
            return Ok(0);
        }
        let mut total = 0usize;
        let mut ptrs = [std::ptr::null::<u8>(); VMNET_WRITE_BATCH_CHUNK];
        let mut lens = [0usize; VMNET_WRITE_BATCH_CHUNK];

        for chunk in frames.chunks(VMNET_WRITE_BATCH_CHUNK) {
            for (i, frame) in chunk.iter().enumerate() {
                ptrs[i] = frame.as_ptr();
                lens[i] = frame.len();
            }
            let mut status: u32 = VMNET_SUCCESS;
            // SAFETY: `self.handle` is a live handle returned by `gh_vmnet_open_bridged`,
            // and `ptrs[..chunk.len()]` / `lens[..chunk.len()]` point to valid frame slices.
            let n = unsafe {
                gh_vmnet_write_batch(self.handle, ptrs.as_ptr(), lens.as_ptr(), chunk.len(), &mut status)
            };
            if n < 0 {
                if total > 0 {
                    return Ok(total);
                }
                return Err(vmnet_error("write_batch", None, status));
            }
            let wrote = (n as usize).min(chunk.len());
            total += wrote;
            if wrote < chunk.len() {
                break;
            }
        }
        Ok(total)
    }

    #[inline]
    fn max_packet_size(&self) -> usize {
        self.max_packet_size
    }

    #[inline]
    fn mtu(&self) -> u32 {
        self.mtu
    }
}

impl Drop for VmnetBridgedBackend {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `self.handle` is owned exclusively and `self.wake_pipe` is still alive
            // until after `gh_vmnet_close` returns (stopping callbacks and draining the queue).
            unsafe {
                gh_vmnet_close(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_vmnet_shim_rejects_nonexistent_interface_cleanly() {
        let err = match VmnetBridgedBackend::open("nonexistent_if_99") {
            Ok(_) => panic!("nonexistent interface must fail"),
            Err(e) => e,
        };
        let msg = err.to_string();
        assert!(msg.contains("vmnet"), "expected descriptive vmnet error, got: {msg}");
    }

    #[test]
    fn batch_shims_validate_zero_counts_null_handles_and_overflow() {
        let mut status = 0u32;
        let mut buf = [0u8; 64];
        let mut lens = [0usize; 2];

        // Zero-count batches succeed immediately without dereferencing handle.
        // SAFETY: zero counts return before dereferencing any pointer.
        let r0 = unsafe {
            gh_vmnet_read_batch(std::ptr::null_mut(), buf.as_mut_ptr(), 32, 0, lens.as_mut_ptr(), &mut status)
        };
        assert_eq!(r0, 0);
        assert_eq!(status, VMNET_SUCCESS);

        // SAFETY: zero counts return before dereferencing any pointer.
        let w0 = unsafe {
            gh_vmnet_write_batch(std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), 0, &mut status)
        };
        assert_eq!(w0, 0);
        assert_eq!(status, VMNET_SUCCESS);

        // Non-zero batches reject null handles and slot_len*max_pkts overflow cleanly.
        // SAFETY: null handle triggers immediate argument rejection.
        let r_null = unsafe {
            gh_vmnet_read_batch(std::ptr::null_mut(), buf.as_mut_ptr(), 32, 2, lens.as_mut_ptr(), &mut status)
        };
        assert_eq!(r_null, -1);
        assert_eq!(status, VMNET_INVALID_ARGUMENT);

        // SAFETY: null handle triggers immediate argument rejection.
        let r_ovf = unsafe {
            gh_vmnet_read_batch(
                std::ptr::null_mut(),
                buf.as_mut_ptr(),
                usize::MAX / 2 + 1,
                2,
                lens.as_mut_ptr(),
                &mut status,
            )
        };
        assert_eq!(r_ovf, -1);
        assert_eq!(status, VMNET_INVALID_ARGUMENT);

        let ptrs = [buf.as_ptr()];
        let wlens = [buf.len()];
        // SAFETY: null handle triggers immediate argument rejection.
        let w_null = unsafe {
            gh_vmnet_write_batch(std::ptr::null_mut(), ptrs.as_ptr(), wlens.as_ptr(), 1, &mut status)
        };
        assert_eq!(w_null, -1);
        assert_eq!(status, VMNET_INVALID_ARGUMENT);
    }
}
