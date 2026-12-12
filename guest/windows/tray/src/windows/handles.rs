//! Windows' handles, each closed when its owner goes, on every path: the app runs all day in the
//! tray, and a handle lost on one look would be lost on every one.

use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{HDEVINFO, SetupDiDestroyDeviceInfoList};
use windows_sys::Win32::Foundation::{CloseHandle, FreeLibrary, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Graphics::Gdi::DeleteObject;
use windows_sys::Win32::System::Registry::RegCloseKey;
use windows_sys::Win32::System::Services::CloseServiceHandle;
use windows_sys::Win32::UI::WindowsAndMessaging::DestroyIcon;

/// How many handles of these wrappers are held now, for `--soak`.
pub static HELD: AtomicIsize = AtomicIsize::new(0);

/// A handle, and how it is given back.
pub struct Owned {
    raw: *mut c_void,
    close: unsafe fn(*mut c_void),
}

// SAFETY: these handles may be closed from any thread; none is used from two at once.
unsafe impl Send for Owned {}

unsafe fn close_handle(raw: *mut c_void) {
    // SAFETY: the owner's own, as below for each kind.
    unsafe { CloseHandle(raw) };
}
unsafe fn close_key(raw: *mut c_void) {
    unsafe { RegCloseKey(raw) };
}
unsafe fn close_service(raw: *mut c_void) {
    unsafe { CloseServiceHandle(raw) };
}
unsafe fn free_library(raw: *mut c_void) {
    unsafe { FreeLibrary(raw) };
}
unsafe fn destroy_icon(raw: *mut c_void) {
    unsafe { DestroyIcon(raw) };
}
unsafe fn close_query(raw: *mut c_void) {
    unsafe { windows_sys::Win32::System::Performance::PdhCloseQuery(raw) };
}
unsafe fn delete_object(raw: *mut c_void) {
    unsafe { DeleteObject(raw) };
}

impl Owned {
    fn new(raw: *mut c_void, close: unsafe fn(*mut c_void)) -> Option<Owned> {
        let owned = (!raw.is_null() && raw != INVALID_HANDLE_VALUE).then(|| Owned { raw, close });
        if owned.is_some() {
            HELD.fetch_add(1, Ordering::Relaxed);
        }
        owned
    }

    /// A kernel handle (process, snapshot, file); None for null or INVALID_HANDLE_VALUE.
    pub fn handle(raw: *mut c_void) -> Option<Owned> {
        Owned::new(raw, close_handle)
    }

    pub fn key(raw: *mut c_void) -> Option<Owned> {
        Owned::new(raw, close_key)
    }

    pub fn service(raw: *mut c_void) -> Option<Owned> {
        Owned::new(raw, close_service)
    }

    pub fn library(raw: *mut c_void) -> Option<Owned> {
        Owned::new(raw, free_library)
    }

    pub fn icon(raw: *mut c_void) -> Option<Owned> {
        Owned::new(raw, destroy_icon)
    }

    /// A performance counters' query.
    pub fn query(raw: *mut c_void) -> Option<Owned> {
        Owned::new(raw, close_query)
    }

    /// A GDI object: a bitmap, say.
    pub fn gdi(raw: *mut c_void) -> Option<Owned> {
        Owned::new(raw, delete_object)
    }

    pub fn raw(&self) -> *mut c_void {
        self.raw
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: made by the constructor for this kind, only for a real handle (built lazily, as
        // an eager `then_some` would build and drop one for null), and given back once.
        unsafe { (self.close)(self.raw) };
        HELD.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A SetupAPI device list.
pub struct DeviceList(pub HDEVINFO);

impl DeviceList {
    pub fn new(raw: HDEVINFO) -> Option<DeviceList> {
        let list = (raw != INVALID_HANDLE_VALUE as HDEVINFO && raw != 0).then(|| DeviceList(raw));
        if list.is_some() {
            HELD.fetch_add(1, Ordering::Relaxed);
        }
        list
    }
}

impl Drop for DeviceList {
    fn drop(&mut self) {
        // SAFETY: made by SetupDiGetClassDevsW, given back once.
        unsafe { SetupDiDestroyDeviceInfoList(self.0) };
        HELD.fetch_sub(1, Ordering::Relaxed);
    }
}

/// An event log query, subscription or event.
pub struct EventHandle(pub windows_sys::Win32::System::EventLog::EVT_HANDLE);

// SAFETY: event log handles may be closed from any thread.
unsafe impl Send for EventHandle {}

impl EventHandle {
    pub fn new(raw: windows_sys::Win32::System::EventLog::EVT_HANDLE) -> Option<EventHandle> {
        let handle = (raw != 0).then(|| EventHandle(raw));
        if handle.is_some() {
            HELD.fetch_add(1, Ordering::Relaxed);
        }
        handle
    }
}

impl Drop for EventHandle {
    fn drop(&mut self) {
        // SAFETY: made by wevtapi, given back once.
        unsafe { windows_sys::Win32::System::EventLog::EvtClose(self.0) };
        HELD.fetch_sub(1, Ordering::Relaxed);
    }
}
