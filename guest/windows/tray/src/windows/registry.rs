//! Small registry reads and writes, each key closed when its owner drops.

use std::ffi::c_void;
use std::ptr::{null, null_mut};

use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ,
    RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegCreateKeyExW, RegEnumValueW, RegGetValueW, RegOpenKeyExW,
    RegSetValueExW,
};

use super::handles::Owned;
use super::wide;
use crate::parse;

/// The app's own settings: whether its icon was promoted, and its welcome seen.
pub const APP_KEY: &str = r"Software\Guesthouse\GuestApp";

/// Sets a DWORD in the app's own key, making it if need be.
pub fn set_app_dword(name: &str, value: u32) -> bool {
    let key = wide(APP_KEY);
    let mut handle: HKEY = null_mut();
    // SAFETY: the name ends with a nul; the key is closed when dropped.
    let error = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            0,
            null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            null(),
            &mut handle,
            null_mut(),
        )
    };
    error == 0 && Owned::key(handle).is_some_and(|key| set_dword(key.raw(), name, value))
}

pub fn app_dword(name: &str) -> Option<u32> {
    read_dword(HKEY_CURRENT_USER, APP_KEY, name)
}

/// The text values of a key, by name, as (name, data); none for a key that isn't there.
pub fn text_values(root: HKEY, path: &str) -> Vec<(String, String)> {
    let Some(key) = open(root, path, KEY_READ) else { return Vec::new() };
    let mut out = Vec::new();
    for index in 0.. {
        let mut name = vec![0u16; 1024];
        let mut name_length = name.len() as u32;
        let mut data = vec![0u16; 1024];
        let mut data_bytes = (data.len() * 2) as u32;
        let mut kind = 0u32;
        // SAFETY: both buffers hold what their lengths say.
        let error = unsafe {
            RegEnumValueW(
                key.raw(),
                index,
                name.as_mut_ptr(),
                &mut name_length,
                null(),
                &mut kind,
                data.as_mut_ptr().cast::<u8>(),
                &mut data_bytes,
            )
        };
        if error == 259 {
            // ERROR_NO_MORE_ITEMS
            break;
        }
        if error != 0 {
            continue;
        }
        if kind == REG_SZ {
            out.push((String::from_utf16_lossy(&name[..name_length as usize]), parse::wide_text(&data)));
        }
    }
    out
}

/// How many values a key holds; None when it can't be opened, as for a key only administrators read.
pub fn value_count(root: HKEY, path: &str) -> Option<u32> {
    let key = open(root, path, KEY_READ)?;
    let mut count = 0u32;
    // SAFETY: only the value count is asked for.
    let error = unsafe {
        windows_sys::Win32::System::Registry::RegQueryInfoKeyW(
            key.raw(),
            null_mut(),
            null_mut(),
            null(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut count,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
        )
    };
    (error == 0).then_some(count)
}

pub fn open(root: HKEY, path: &str, access: u32) -> Option<Owned> {
    let path = wide(path);
    let mut handle: HKEY = null_mut();
    // SAFETY: the name ends with a nul; the key is closed when dropped.
    let error = unsafe { RegOpenKeyExW(root, path.as_ptr(), 0, access, &mut handle) };
    if error != 0 { None } else { Owned::key(handle) }
}

pub fn set_dword(key: HKEY, name: &str, value: u32) -> bool {
    let name = wide(name);
    let bytes = value.to_le_bytes();
    // SAFETY: the key is open for setting; four bytes of data.
    unsafe { RegSetValueExW(key, name.as_ptr(), 0, REG_DWORD, bytes.as_ptr(), 4) == 0 }
}

pub fn read_dword(root: HKEY, path: &str, name: &str) -> Option<u32> {
    let (path, name) = (wide(path), wide(name));
    let mut value = 0u32;
    let mut size = 4u32;
    // SAFETY: four bytes at value.
    let error = unsafe {
        RegGetValueW(
            root,
            path.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut value as *mut u32).cast::<c_void>(),
            &mut size,
        )
    };
    (error == 0).then_some(value)
}

pub fn read_text(root: HKEY, path: &str, name: &str) -> Option<String> {
    let (path, name) = (wide(path), wide(name));
    let mut buffer = [0u16; 1024];
    let mut size = (buffer.len() * 2) as u32;
    // SAFETY: the buffer holds `size` bytes.
    let error = unsafe {
        RegGetValueW(
            root,
            path.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buffer.as_mut_ptr().cast::<c_void>(),
            &mut size,
        )
    };
    (error == 0).then(|| parse::wide_text(&buffer))
}
