//! A shortcut's target as the C# read it, through WScript.Shell's IDispatch: CreateShortcut, then
//! TargetPath. Called on a thread of its own, which joins COM's multithreaded apartment as a .NET
//! pool thread is in.

use super::native::wide;
use std::ffi::c_void;
use windows_sys::Win32::Foundation::{SysAllocString, SysFreeString};
use windows_sys::Win32::System::Com::{
    CLSCTX_SERVER, CLSIDFromProgID, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows_sys::core::GUID;

const IID_IDISPATCH: GUID = GUID::from_u128(0x0002_0400_0000_0000_c000_0000_0000_0046);
const IID_NULL: GUID = GUID::from_u128(0);
const LOCALE_USER_DEFAULT: u32 = 0x0400;
const DISPATCH_METHOD: u16 = 1;
const DISPATCH_PROPERTYGET: u16 = 2;
const VT_BSTR: u16 = 8;
const VT_DISPATCH: u16 = 9;

/// A VARIANT as COM lays it out: its type, three reserved words, and two pointers' worth of value.
#[repr(C)]
struct Variant {
    vt: u16,
    reserved: [u16; 3],
    value: usize,
    extra: usize,
}

#[repr(C)]
struct DispParams {
    args: *mut Variant,
    named: *mut i32,
    count: u32,
    named_count: u32,
}

#[repr(C)]
struct DispatchCalls {
    query_interface: usize,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_type_info_count: usize,
    get_type_info: usize,
    get_ids_of_names:
        unsafe extern "system" fn(*mut c_void, *const GUID, *const *const u16, u32, u32, *mut i32) -> i32,
    invoke: unsafe extern "system" fn(
        *mut c_void,
        i32,
        *const GUID,
        u32,
        u16,
        *mut DispParams,
        *mut Variant,
        *mut c_void,
        *mut u32,
    ) -> i32,
}

#[link(name = "oleaut32")]
unsafe extern "system" {
    fn VariantClear(variant: *mut Variant) -> i32;
}

/// An IDispatch, released when dropped.
struct Dispatch(*mut c_void);

impl Drop for Dispatch {
    fn drop(&mut self) {
        // SAFETY: a reference this program holds.
        unsafe { (self.calls().release)(self.0) };
    }
}

impl Dispatch {
    fn calls(&self) -> &DispatchCalls {
        // SAFETY: a COM object starts with its table of methods.
        unsafe { &**(self.0 as *mut *const DispatchCalls) }
    }

    /// Calls a member by name with string arguments; its result, to be cleared by the caller.
    fn call(&self, name: &str, flags: u16, args: &[&str]) -> Option<Variant> {
        let name = wide(name);
        let names = [name.as_ptr()];
        let mut id = 0i32;
        // SAFETY: the names, arguments and result live through the calls; the strings made are freed here.
        unsafe {
            if (self.calls().get_ids_of_names)(
                self.0,
                &IID_NULL,
                names.as_ptr(),
                1,
                LOCALE_USER_DEFAULT,
                &mut id,
            ) != 0
            {
                return None;
            }
            // Arguments go in reverse order.
            let mut variants: Vec<Variant> = args
                .iter()
                .rev()
                .map(|arg| Variant {
                    vt: VT_BSTR,
                    reserved: [0; 3],
                    value: SysAllocString(wide(arg).as_ptr()) as usize,
                    extra: 0,
                })
                .collect();
            let mut params = DispParams {
                args: variants.as_mut_ptr(),
                named: std::ptr::null_mut(),
                count: variants.len() as u32,
                named_count: 0,
            };
            let mut result = Variant { vt: 0, reserved: [0; 3], value: 0, extra: 0 };
            let status = (self.calls().invoke)(
                self.0,
                id,
                &IID_NULL,
                LOCALE_USER_DEFAULT,
                flags,
                &mut params,
                &mut result,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            for variant in &variants {
                SysFreeString(variant.value as *const u16);
            }
            if status < 0 {
                return None;
            }
            Some(result)
        }
    }
}

/// Runs the work in COM's multithreaded apartment, as a .NET pool thread is in.
pub fn in_apartment<T>(work: impl FnOnce() -> T) -> T {
    // SAFETY: joined and left on this thread.
    let joined = unsafe { CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) } >= 0;
    let result = work();
    if joined {
        // SAFETY: as above.
        unsafe { CoUninitialize() };
    }
    result
}

/// The shortcut's target path, "" when it cannot be read. Called in an apartment (in_apartment).
pub fn target_of(shortcut: &str) -> String {
    // SAFETY: COM objects are released by Dispatch, variants cleared.
    unsafe {
        let mut clsid = GUID::from_u128(0);
        if CLSIDFromProgID(wide("WScript.Shell").as_ptr(), &mut clsid) < 0 {
            return String::new();
        }
        let mut object = std::ptr::null_mut();
        if CoCreateInstance(&clsid, std::ptr::null_mut(), CLSCTX_SERVER, &IID_IDISPATCH, &mut object) < 0
            || object.is_null()
        {
            return String::new();
        }
        let shell = Dispatch(object);
        let Some(mut link) = shell.call("CreateShortcut", DISPATCH_METHOD, &[shortcut]) else {
            return String::new();
        };
        if link.vt != VT_DISPATCH || link.value == 0 {
            VariantClear(&mut link);
            return String::new();
        }
        // The shortcut object is the variant's: it gets a reference of its own here.
        let shortcut_object = link.value as *mut c_void;
        ((**(shortcut_object as *mut *const DispatchCalls)).add_ref)(shortcut_object);
        VariantClear(&mut link);
        let shortcut_object = Dispatch(shortcut_object);
        let Some(mut target) = shortcut_object.call("TargetPath", DISPATCH_PROPERTYGET, &[]) else {
            return String::new();
        };
        let text = if target.vt == VT_BSTR && target.value != 0 {
            let start = target.value as *const u16;
            let mut length = 0;
            while *start.add(length) != 0 {
                length += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(start, length))
        } else {
            String::new()
        };
        VariantClear(&mut target);
        text
    }
}
