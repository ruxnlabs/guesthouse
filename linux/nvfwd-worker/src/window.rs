// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The VMM owns the window. Serialize map transactions because MAP_REPLY
//! has no request id. Only recycle offsets after the VMM has restored them.
use crate::{
    maps::{Map, Maps},
    proto::*,
    runs::PAGE,
    server::Proxy,
};
use std::os::fd::RawFd;

pub struct Window {
    pub maps: Maps,
    size: u64,
}
impl Window {
    pub fn new(size: u64, max: u32, max_uvm: u64) -> Self {
        Self { maps: Maps::new(size, max, max_uvm), size }
    }
    pub fn validate(&self, r: &NvfwdReq, uvm: bool) -> Result<(), i32> {
        if r.a0 == 0
            || r.a0 > self.size
            || !r.a0.is_multiple_of(PAGE)
            || (r.a3 != 0) != uvm
            || r.a1 == 0
            || r.a1 & !((libc::PROT_READ | libc::PROT_WRITE) as u64) != 0
        {
            return Err(-libc::EINVAL);
        }
        Ok(())
    }
    pub fn map(
        &mut self,
        proxy: &Proxy,
        r: &mut NvfwdReq,
        fd: RawFd,
        cache: u64,
        sensor: bool,
    ) -> Result<(), i32> {
        let len = r.a0;
        let address = if r.a3 != 0 {
            const END: u64 = 0x7fff_ffff_f000;
            let address = r.a2.checked_mul(PAGE).ok_or(-libc::EINVAL)?;
            if !(4 << 30..END).contains(&address) || len > END - address {
                return Err(-libc::EINVAL);
            }
            Some(address)
        } else {
            if !sensor && r.a2 != 0 {
                return Err(-libc::EINVAL);
            }
            if sensor && (len != PAGE || r.a1 & libc::PROT_WRITE as u64 != 0) {
                return Err(-libc::EPERM);
            }
            None
        };
        let m = self.maps.claim(len, address).ok_or(-libc::ENOMEM)?;
        let offset = m.offset;
        let result = if let Some(address) = address {
            proxy.rpc(PROXY_OP_UVM_MAP, &NvfwdUvmMapReq { offset, len, address }.encode(), Some(fd))
        } else {
            // KVM's BAR 4 slot is writable. Let stale guest writes land in
            // the private shadow while keeping the guest request read-only.
            // A driver maps its doorbell for writing alone, and KVM brings a
            // guest to no page that this process couldn't read as well.
            let write = r.a1 & libc::PROT_WRITE as u64 != 0;
            let prot = libc::PROT_READ | if sensor || write { libc::PROT_WRITE } else { 0 };
            let req = NvfwdWindowMapReq { offset, len, prot: prot as u32, pgoff: 0 };
            proxy.rpc(PROXY_OP_WINDOW_MAP, &req.encode(), Some(fd))
        };
        if let Err(e) = result {
            self.maps.release(m);
            return Err(e);
        }
        if address.is_none() {
            r.a2 = NVFWD_MAP_KNOWN | cache
        }
        r.a3 = offset;
        Ok(())
    }
    pub fn unmap(&mut self, proxy: &Proxy, m: Map) -> Result<(), i32> {
        if !self.maps.matches(m) {
            return Err(-libc::EINVAL);
        }
        let Map { offset, len, address } = m;
        if let Some(address) = address {
            proxy.rpc(PROXY_OP_UVM_UNMAP, &NvfwdUvmMapReq { offset, len, address }.encode(), None)?;
        } else {
            proxy.rpc(PROXY_OP_WINDOW_RESTORE, &NvfwdWindowRestoreReq { offset, len }.encode(), None)?;
        }
        self.maps.release(m);
        Ok(())
    }
    pub fn reset(&mut self, proxy: &Proxy) -> Result<(), i32> {
        while let Some(m) = self.maps.first() {
            self.unmap(proxy, m)?;
        }
        Ok(())
    }
}
