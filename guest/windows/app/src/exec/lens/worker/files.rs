//! The files the worker reads, which are only regular ones on a fixed drive of this PC with no link on the
//! way. What an address, a dump or an image names is never followed anywhere else.

use super::super::symbols::{
    PathAttrKind, normalize_local_pe_path, resolve_local_pdb_search_dirs, resolve_local_pe_candidates,
    split_verified_local_file_path,
};
use crate::broker::windows::sys::{narrow, wide};
use std::fs::File;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use windows_sys::Win32::Foundation::{FALSE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW, GetFileAttributesW, GetFileInformationByHandle,
    INVALID_FILE_ATTRIBUTES, OPEN_EXISTING, QueryDosDeviceW,
};
use windows_sys::Win32::System::WindowsProgramming::DRIVE_FIXED;

/// Filters user PDB paths (directories or `.pdb` files) to verified local `DRIVE_FIXED`
/// directories with zero reparse points along the path or any ancestor directory.
pub fn verified_local_pdb_search_path(paths: &[String]) -> String {
    let safe = resolve_local_pdb_search_dirs(paths, is_fixed_drive, inspect_win_path_attr);
    safe.join(";")
}

pub fn is_fixed_drive(root: &str) -> bool {
    let root_w = wide(root);
    // SAFETY: `root_w` is NUL-terminated UTF-16 (`X:\`).
    unsafe { GetDriveTypeW(root_w.as_ptr()) == DRIVE_FIXED }
}

pub fn inspect_win_path_attr(path: &str) -> PathAttrKind {
    let path_w = wide(path);
    // SAFETY: `path_w` is NUL-terminated UTF-16.
    let attrs = unsafe { GetFileAttributesW(path_w.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        PathAttrKind::Missing
    } else if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        PathAttrKind::Reparse
    } else if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
        PathAttrKind::Directory
    } else if (attrs & FILE_ATTRIBUTE_DEVICE) != 0 {
        PathAttrKind::Missing
    } else {
        PathAttrKind::RegularFile
    }
}

/// Whether it is a folder on a fixed drive with no link on the way.
pub fn is_local_folder(path: &str) -> bool {
    split_verified_local_file_path(path)
        .is_some_and(|(root, parts)| is_fixed_drive(root) && are_folders(root, &parts))
}

/// Whether each of these is a folder in the one before it, and no link.
fn are_folders(root: &str, parts: &[&str]) -> bool {
    let mut current = root.to_owned();
    parts.iter().all(|part| {
        if !current.ends_with('\\') {
            current.push('\\');
        }
        current.push_str(part);
        inspect_win_path_attr(&current) == PathAttrKind::Directory
    })
}

/// Opens a verified local fixed-drive non-reparse regular file (`X:\...`), checking every
/// ancestor directory for reparse points and verifying the opened handle via
/// `GetFileInformationByHandle` (`!REPARSE && !DIRECTORY && !DEVICE`).
pub fn open_local_file(path: &str) -> Option<File> {
    let (root, parts) = split_verified_local_file_path(path)?;
    if !is_fixed_drive(root) || !are_folders(root, &parts[..parts.len() - 1]) {
        return None;
    }
    let path_w = wide(path);
    // SAFETY: `path_w` is NUL-terminated UTF-16; `FILE_FLAG_OPEN_REPARSE_POINT` refuses
    // reparse traversal so handle attributes reflect the exact opened object.
    let raw = unsafe {
        CreateFileW(
            path_w.as_ptr(),
            FILE_GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: `raw` is a unique valid file handle returned by `CreateFileW`.
    let file = unsafe { File::from_raw_handle(raw.cast()) };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` owns a live OS handle for the duration of this call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle().cast(), &mut info) } == FALSE {
        return None;
    }
    let forbidden = FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_DEVICE;
    if (info.dwFileAttributes & forbidden) != 0 {
        return None;
    }
    Some(file)
}

/// Opens the file of an image by the path a process, Windows or a dump has for it. The path that was found
/// comes with it.
pub fn open_image(image_path: &str, dos_devices: &[(String, String)]) -> Option<(File, String)> {
    let candidates = match normalize_local_pe_path(image_path) {
        Some(path) => vec![path],
        None => resolve_local_pe_candidates(image_path, dos_devices),
    };
    candidates.into_iter().find_map(|path| open_local_file(&path).map(|file| (file, path)))
}

/// The devices of the fixed drives, and each one's root.
pub fn fixed_dos_devices() -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut buf = vec![0u16; 512];
    for letter in b'A'..=b'Z' {
        let root = format!("{}:\\", letter as char);
        if !is_fixed_drive(&root) {
            continue;
        }
        let dev_name = wide(&format!("{}:", letter as char));
        // SAFETY: `dev_name` is NUL-terminated UTF-16 and `buf` holds 512 code units.
        let n = unsafe { QueryDosDeviceW(dev_name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
        if n > 0 {
            let target = narrow(&buf[..(n as usize).min(buf.len())]);
            if !target.is_empty() {
                out.push((target, root));
            }
        }
    }
    out
}
