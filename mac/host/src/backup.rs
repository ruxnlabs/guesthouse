// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Time Machine backup exclusion (`NSURLIsExcludedFromBackupKey` / `kCFURLIsExcludedFromBackupKey`)
//! for machine folders and disk images so multi-gigabyte VM disks do not bloat Time Machine.

use crate::store;
use std::ffi::c_void;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

type CFAllocatorRef = *const c_void;
type CFBooleanRef = *const c_void;
type CFErrorRef = *const c_void;
type CFIndex = isize;
type CFStringRef = *const c_void;
type CFTypeRef = *const c_void;
type CFURLRef = *const c_void;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFURLIsExcludedFromBackupKey: CFStringRef;
    static kCFBooleanTrue: CFBooleanRef;
    static kCFBooleanFalse: CFBooleanRef;

    fn CFURLCreateFromFileSystemRepresentation(
        allocator: CFAllocatorRef,
        buffer: *const u8,
        buf_len: CFIndex,
        is_directory: u8,
    ) -> CFURLRef;
    fn CFURLSetResourcePropertyForKey(
        url: CFURLRef,
        key: CFStringRef,
        property_value: CFTypeRef,
        error: *mut CFErrorRef,
    ) -> u8;
    #[cfg(test)]
    fn CFURLCopyResourcePropertyForKey(
        url: CFURLRef,
        key: CFStringRef,
        property_value_ptr: *mut CFTypeRef,
        error: *mut CFErrorRef,
    ) -> u8;
    #[cfg(test)]
    fn CFBooleanGetValue(boolean: CFBooleanRef) -> u8;
    fn CFRelease(cf: CFTypeRef);
}

const BACKUP_EXCLUDE_XATTR: &std::ffi::CStr = c"com.apple.metadata:com_apple_backup_excludeItem";

struct CfGuard(CFTypeRef);

impl Drop for CfGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was created or copied by CoreFoundation and is owned here.
            unsafe { CFRelease(self.0) };
        }
    }
}

fn cf_url_for(path: &Path) -> Result<CfGuard, String> {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let bytes = resolved.as_os_str().as_bytes();
    if bytes.is_empty() {
        return Err("Cannot set backup exclusion on an empty path.".into());
    }
    let is_dir = u8::from(resolved.is_dir());
    // SAFETY: `bytes` is a valid byte slice of length `bytes.len()`.
    let url = unsafe {
        CFURLCreateFromFileSystemRepresentation(
            std::ptr::null(),
            bytes.as_ptr(),
            bytes.len() as CFIndex,
            is_dir,
        )
    };
    if url.is_null() {
        return Err(format!("Cannot build CoreFoundation URL for {}", path.display()));
    }
    Ok(CfGuard(url))
}

/// Sets or clears `NSURLIsExcludedFromBackupKey` (`kCFURLIsExcludedFromBackupKey`) on `path`.
pub fn set_excluded_from_backup(path: &Path, excluded: bool) -> Result<(), String> {
    let url = cf_url_for(path)?;
    let mut err: CFErrorRef = std::ptr::null();
    // SAFETY: `url.0`, `kCFURLIsExcludedFromBackupKey`, and `kCFBoolean{True,False}` are valid CF refs.
    let ok = unsafe {
        let value = if excluded { kCFBooleanTrue } else { kCFBooleanFalse };
        CFURLSetResourcePropertyForKey(url.0, kCFURLIsExcludedFromBackupKey, value, &mut err)
    };
    let _err_guard = CfGuard(err);
    if ok == 0 {
        return Err(format!("Cannot update Time Machine exclusion on {}", path.display()));
    }
    // CoreServices can flush the backup-exclusion xattr asynchronously after returning success.
    // Wait briefly so immediate readers observe the updated on-disk attribute deterministically.
    for _ in 0..250 {
        if is_excluded_from_backup(path).ok() == Some(excluded) {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    Ok(())
}

/// Reads whether `NSURLIsExcludedFromBackupKey` (`com.apple.metadata:com_apple_backup_excludeItem`)
/// is set on `path`. Reading the kernel xattr directly avoids stale per-process CoreServices cache
/// entries right after toggling exclusion.
pub fn is_excluded_from_backup(path: &Path) -> Result<bool, String> {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let cpath = std::ffi::CString::new(resolved.as_os_str().as_bytes())
        .map_err(|_| format!("Invalid path for Time Machine check: {}", path.display()))?;
    // SAFETY: `cpath` and `BACKUP_EXCLUDE_XATTR` are valid nul-terminated C strings.
    let rc = unsafe {
        libc::getxattr(cpath.as_ptr(), BACKUP_EXCLUDE_XATTR.as_ptr(), std::ptr::null_mut(), 0, 0, 0)
    };
    if rc >= 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ENOATTR) {
        return Ok(false);
    }
    Err(format!("Cannot read Time Machine exclusion for {}: {err}", path.display()))
}

/// Best-effort Time Machine exclusion on a newly created machine folder and an optional custom disk
/// file placed outside that folder. Never excludes a user-selected parent `disk_folder` itself.
pub fn exclude_machine_paths(machine_folder: &Path, custom_disk: Option<&Path>) {
    let _ = set_excluded_from_backup(machine_folder, true);
    if let Some(disk) = custom_disk
        && disk.exists()
    {
        let _ = set_excluded_from_backup(disk, true);
    }
}

/// Returns whether a machine's folder is currently excluded from Time Machine backups.
pub fn machine_excluded(machine: &store::Machine) -> bool {
    is_excluded_from_backup(Path::new(&machine.folder)).unwrap_or(false)
}

/// Applies Time Machine backup exclusion to a machine's folder and any disk images it owns outside
/// that folder.
pub fn set_machine_excluded(machines: &Path, id: &str, excluded: bool) -> Result<(), String> {
    let machine = store::find(machines, id)?;
    let folder = PathBuf::from(&machine.folder);
    set_excluded_from_backup(&folder, excluded)?;
    let folder_real = folder.canonicalize().unwrap_or_else(|_| folder.clone());

    let mut external_disks = Vec::new();
    let main_disk = PathBuf::from(&machine.disk);
    if main_disk.is_file() {
        let real = main_disk.canonicalize().unwrap_or_else(|_| main_disk.clone());
        if !real.starts_with(&folder_real) {
            external_disks.push(main_disk);
        }
    }
    if let Some(custom_dir) = machine.disk_folder.as_deref() {
        let custom_real = Path::new(custom_dir).canonicalize().unwrap_or_else(|_| PathBuf::from(custom_dir));
        for extra in &machine.extra_disks {
            let p = PathBuf::from(&extra.path);
            if p.is_file() {
                let real = p.canonicalize().unwrap_or_else(|_| p.clone());
                if !real.starts_with(&folder_real) && real.parent() == Some(custom_real.as_path()) {
                    external_disks.push(p);
                }
            }
        }
    }
    for disk in external_disks {
        set_excluded_from_backup(&disk, excluded)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::create::{self, NewMachine};
    use crate::install::machine::create_machine;
    use crate::install::plan::Guest;
    use std::fs;

    #[test]
    fn backup_exclusion_round_trips_on_directories_and_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("vm-dir");
        fs::create_dir(&dir).unwrap();
        let file = tmp.path().join("disk.img");
        fs::write(&file, b"raw").unwrap();

        let cf_excluded = |path: &Path| -> bool {
            let url = cf_url_for(path).unwrap();
            let mut value: CFTypeRef = std::ptr::null();
            let mut err: CFErrorRef = std::ptr::null();
            let ok = unsafe {
                CFURLCopyResourcePropertyForKey(url.0, kCFURLIsExcludedFromBackupKey, &mut value, &mut err)
            };
            let _err_guard = CfGuard(err);
            let _val_guard = CfGuard(value);
            ok != 0 && !value.is_null() && unsafe { CFBooleanGetValue(value) } != 0
        };

        assert!(!is_excluded_from_backup(&dir).unwrap());
        set_excluded_from_backup(&dir, true).unwrap();
        assert!(is_excluded_from_backup(&dir).unwrap());
        assert!(cf_excluded(&dir), "CoreFoundation sees NSURLIsExcludedFromBackupKey=true");
        set_excluded_from_backup(&dir, false).unwrap();
        assert!(!is_excluded_from_backup(&dir).unwrap());

        set_excluded_from_backup(&file, true).unwrap();
        assert!(is_excluded_from_backup(&file).unwrap());
        set_excluded_from_backup(&file, false).unwrap();
        assert!(!is_excluded_from_backup(&file).unwrap());
    }

    #[test]
    fn newly_created_and_duplicated_machines_are_excluded_from_time_machine() {
        let tmp = tempfile::tempdir().unwrap();
        let machines = tmp.path().join("Machines");
        let custom_disks = tmp.path().join("ExternalDisks");
        fs::create_dir_all(&machines).unwrap();
        fs::create_dir_all(&custom_disks).unwrap();

        let src = |name: &str| {
            let p = tmp.path().join(name);
            fs::write(&p, name).unwrap();
            p
        };

        // 1. Direct machine creation with a custom disk folder.
        let id = create::create(
            &machines,
            &NewMachine {
                name: "Work".into(),
                cores: 2,
                memory_mb: 4096,
                disk: src("disk.img"),
                firmware_code: src("code.fd"),
                firmware_vars: src("vars.fd"),
                disk_folder: Some(custom_disks.clone()),
                host_memory_mb: 16384,
                host_cores: 8,
            },
        )
        .unwrap();
        let vm_dir = machines.join(&id);
        let custom_img = custom_disks.join(format!("{id}.img"));
        assert!(is_excluded_from_backup(&vm_dir).unwrap(), "machine folder excluded");
        assert!(is_excluded_from_backup(&custom_img).unwrap(), "custom disk file excluded");
        assert!(
            !is_excluded_from_backup(&custom_disks).unwrap(),
            "parent custom disk folder itself must not be excluded"
        );

        // 2. Toggle off and back on via set_machine_excluded.
        set_machine_excluded(&machines, &id, false).unwrap();
        assert!(!is_excluded_from_backup(&vm_dir).unwrap());
        assert!(!is_excluded_from_backup(&custom_img).unwrap());
        set_machine_excluded(&machines, &id, true).unwrap();
        assert!(is_excluded_from_backup(&vm_dir).unwrap());
        assert!(is_excluded_from_backup(&custom_img).unwrap());

        // 3. Install-created machine is excluded from the start.
        let win_id = create_machine(&machines, "Windows 11", Guest::Windows, 4, 8192).unwrap();
        assert!(is_excluded_from_backup(&machines.join(&win_id)).unwrap());

        // 4. Duplicated machine is also excluded.
        let copy_id = crate::duplicate::duplicate(&machines, &id, "Work Copy", false).unwrap();
        assert!(is_excluded_from_backup(&machines.join(&copy_id)).unwrap());
    }
}
