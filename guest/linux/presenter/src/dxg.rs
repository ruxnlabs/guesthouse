//! Sharing a buffer with the host through dxgkrnl, with no D3D12 library: a device on the
//! buffer's adapter, the buffer opened there from its dxg fd, and `D3DKMTShareObjectWithHost`,
//! which puts a handle to it in the host process registered as the VM's display process.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct AdapterInfo {
    handle: u32,
    luid_low: u32,
    luid_high: u32,
    sources: u32,
    present_move_regions: u32,
}

#[repr(C)]
struct EnumAdapters {
    count: u32,
    reserved: u32,
    adapters: u64,
}

#[repr(C)]
#[derive(Default)]
struct CreateDevice {
    adapter: u32,
    reserved3: u32,
    flags: u32,
    device: u32,
    command_buffer: u64,
    command_buffer_size: u32,
    reserved: u32,
    allocation_list: u64,
    allocation_list_size: u32,
    reserved1: u32,
    patch_location_list: u64,
    patch_location_list_size: u32,
    reserved2: u32,
}

#[repr(C)]
#[derive(Default)]
struct QueryResource {
    device: u32,
    reserved: u32,
    nt_handle: u64,
    runtime_data: u64,
    runtime_data_size: u32,
    total_data_size: u32,
    resource_data_size: u32,
    allocation_count: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct OpenAllocation {
    allocation: u32,
    data: u64,
    data_size: u32,
    gpu_va: u64,
    reserved: [u64; 6],
}

#[repr(C)]
#[derive(Default)]
struct OpenResource {
    device: u32,
    reserved: u32,
    nt_handle: u64,
    allocation_count: u32,
    reserved1: u32,
    open_allocations: u64,
    runtime_data_size: i32,
    reserved2: u32,
    runtime_data: u64,
    resource_data_size: u32,
    reserved3: u32,
    resource_data: u64,
    total_data_size: u32,
    total_data: u64,
    resource: u32,
    keyed_mutex: u32,
    keyed_mutex_data: u64,
    keyed_mutex_data_size: u32,
    sync_object: u32,
}

#[repr(C)]
#[derive(Default)]
struct ShareWithHost {
    device: u32,
    object: u32,
    reserved: u64,
    host_handle: u64,
}

const fn ioc(number: u64, size: usize) -> u64 {
    (3 << 30) | ((size as u64) << 16) | (0x47 << 8) | number
}
const IOCTL_CREATE_DEVICE: u64 = ioc(0x02, std::mem::size_of::<CreateDevice>());
const IOCTL_ENUM_ADAPTERS2: u64 = ioc(0x14, std::mem::size_of::<EnumAdapters>());
const IOCTL_QUERY_RESOURCE: u64 = ioc(0x41, std::mem::size_of::<QueryResource>());
const IOCTL_OPEN_RESOURCE: u64 = ioc(0x42, std::mem::size_of::<OpenResource>());
const IOCTL_SHARE_WITH_HOST: u64 = ioc(0x44, std::mem::size_of::<ShareWithHost>());
const MOST_ADAPTERS: usize = 16;

fn ioctl<T>(fd: RawFd, request: u64, argument: &mut T) -> io::Result<()> {
    // SAFETY: `argument` is the repr(C) struct this request's number was made from.
    let result = unsafe { libc::ioctl(fd, request as _, argument as *mut T) };
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// A D3DKMT device on one adapter, through which buffers are opened and shared.
pub struct Dxg {
    file: File,
    device: u32,
    pub adapter_luid: u64,
}

impl Dxg {
    /// A device on each adapter, in the order dxgkrnl lists them; the caller keeps the one a
    /// buffer opens on, so whichever card the guest has is the one used.
    pub fn devices() -> io::Result<Vec<Self>> {
        let open =
            || OpenOptions::new().read(true).write(true).custom_flags(libc::O_CLOEXEC).open("/dev/dxg");
        let file = open()?;
        let mut infos = [AdapterInfo::default(); MOST_ADAPTERS];
        let mut list =
            EnumAdapters { count: MOST_ADAPTERS as u32, reserved: 0, adapters: infos.as_mut_ptr() as u64 };
        ioctl(file.as_raw_fd(), IOCTL_ENUM_ADAPTERS2, &mut list)?;
        let mut devices = Vec::new();
        for info in &infos[..(list.count as usize).min(MOST_ADAPTERS)] {
            let file = open()?;
            let mut create = CreateDevice { adapter: info.handle, ..CreateDevice::default() };
            if ioctl(file.as_raw_fd(), IOCTL_CREATE_DEVICE, &mut create).is_ok() {
                let luid = u64::from(info.luid_low) | (u64::from(info.luid_high) << 32);
                devices.push(Self { file, device: create.device, adapter_luid: luid });
            }
        }
        Ok(devices)
    }

    /// Opens a buffer from its dxg fd on this device and shares it with the host: the handle's
    /// value in the host's registered process. Fails on a device of another adapter, and when no
    /// host process is registered for the VM.
    pub fn share(&self, resource: BorrowedFd<'_>) -> io::Result<u64> {
        let fd = self.file.as_raw_fd();
        let mut query = QueryResource {
            device: self.device,
            nt_handle: resource.as_raw_fd() as u64,
            ..Default::default()
        };
        ioctl(fd, IOCTL_QUERY_RESOURCE, &mut query)?;
        let mut allocations = vec![OpenAllocation::default(); query.allocation_count.max(1) as usize];
        let mut runtime = vec![0u8; query.runtime_data_size as usize + 1];
        let mut resource_data = vec![0u8; query.resource_data_size as usize + 1];
        let mut total = vec![0u8; query.total_data_size as usize + 1];
        let mut opened = OpenResource {
            device: self.device,
            nt_handle: resource.as_raw_fd() as u64,
            allocation_count: query.allocation_count,
            open_allocations: allocations.as_mut_ptr() as u64,
            runtime_data_size: query.runtime_data_size as i32,
            runtime_data: runtime.as_mut_ptr() as u64,
            resource_data_size: query.resource_data_size,
            resource_data: resource_data.as_mut_ptr() as u64,
            total_data_size: query.total_data_size,
            total_data: total.as_mut_ptr() as u64,
            ..OpenResource::default()
        };
        ioctl(fd, IOCTL_OPEN_RESOURCE, &mut opened)?;
        let mut share = ShareWithHost { device: self.device, object: opened.resource, ..Default::default() };
        ioctl(fd, IOCTL_SHARE_WITH_HOST, &mut share)?;
        Ok(share.host_handle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sizes and numbers the uapi header gives, measured with a C program against it in a guest.
    #[test]
    fn structs_are_the_headers_size() {
        assert_eq!(std::mem::size_of::<EnumAdapters>(), 16);
        assert_eq!(std::mem::size_of::<AdapterInfo>(), 20);
        assert_eq!(std::mem::size_of::<QueryResource>(), 40);
        assert_eq!(std::mem::size_of::<OpenAllocation>(), 80);
        assert_eq!(std::mem::size_of::<ShareWithHost>(), 24);
        assert_eq!(std::mem::size_of::<OpenResource>(), 104);
        assert_eq!(std::mem::size_of::<CreateDevice>(), 64);
        assert_eq!(IOCTL_CREATE_DEVICE, 0xc040_4702);
        assert_eq!(IOCTL_OPEN_RESOURCE, 0xc068_4742);
        assert_eq!(IOCTL_SHARE_WITH_HOST, 0xc018_4744);
    }
}
