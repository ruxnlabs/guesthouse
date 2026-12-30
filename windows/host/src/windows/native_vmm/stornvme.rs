//! Offline enabler for Windows' built-in NVMe boot driver (`stornvme`) when moving a stopped
//! Hyper-V Windows guest to Guesthouse's own VMM.
//!
//! Uses Windows' built-in Offline Registry Library (`offreg.dll`, loaded from `System32` only) on a
//! private host copy of `Windows\System32\config\SYSTEM` read through [`GuestVolume`] so no guest
//! symlink or reparse point is ever followed and the host's live registry is never touched. Sets
//! `ControlSetXXX\Services\stornvme\Start` to `0` (boot-start), removes `StartOverride` if present,
//! saves the hive in format 1.5, and writes it back through [`GuestVolume`].

use crate::windows::{open_machine_disk, volumes};
use guesthouse_hcs::guest_volume::GuestVolume;
use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::Registry::REG_DWORD;

const SYSTEM_HIVE: &str = r"Windows\System32\config\SYSTEM";
const SYSTEM_LOGS: [&str; 2] =
    [r"Windows\System32\config\SYSTEM.LOG1", r"Windows\System32\config\SYSTEM.LOG2"];
/// Largest offline `SYSTEM` hive copied for editing (256 MiB).
const MOST_HIVE_BYTES: u64 = 256 << 20;
const SERVICE_BOOT_START: u32 = 0;
/// `ORSaveHive` target OS version (5.1) writes hive format 1.5, matching Windows 10/11 system hives.
const HIVE_TARGET_MAJOR: u32 = 5;
const HIVE_TARGET_MINOR: u32 = 1;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

type OrHandle = *mut c_void;
type OrOpenHiveFn = unsafe extern "system" fn(*const u16, *mut OrHandle) -> u32;
type OrCloseHiveFn = unsafe extern "system" fn(OrHandle) -> u32;
type OrOpenKeyFn = unsafe extern "system" fn(OrHandle, *const u16, *mut OrHandle) -> u32;
type OrCloseKeyFn = unsafe extern "system" fn(OrHandle) -> u32;
type OrGetValueFn =
    unsafe extern "system" fn(OrHandle, *const u16, *const u16, *mut u32, *mut c_void, *mut u32) -> u32;
type OrSetValueFn = unsafe extern "system" fn(OrHandle, *const u16, u32, *const c_void, u32) -> u32;
type OrDeleteKeyFn = unsafe extern "system" fn(OrHandle, *const u16) -> u32;
type OrSaveHiveFn = unsafe extern "system" fn(OrHandle, *const u16, u32, u32) -> u32;
#[cfg(test)]
type OrCreateHiveFn = unsafe extern "system" fn(*mut OrHandle) -> u32;
#[cfg(test)]
type OrCreateKeyFn = unsafe extern "system" fn(
    OrHandle,
    *const u16,
    *const u16,
    u32,
    *const c_void,
    *mut OrHandle,
    *mut u32,
) -> u32;

struct OffReg {
    open_hive: OrOpenHiveFn,
    close_hive: OrCloseHiveFn,
    open_key: OrOpenKeyFn,
    close_key: OrCloseKeyFn,
    get_value: OrGetValueFn,
    set_value: OrSetValueFn,
    delete_key: OrDeleteKeyFn,
    save_hive: OrSaveHiveFn,
    #[cfg(test)]
    create_hive: OrCreateHiveFn,
    #[cfg(test)]
    create_key: OrCreateKeyFn,
}

// Function pointers loaded once from System32\offreg.dll live for the process lifetime.
unsafe impl Send for OffReg {}
unsafe impl Sync for OffReg {}

unsafe fn proc_addr<T: Copy>(module: HMODULE, name: &[u8]) -> Result<T, String> {
    // SAFETY: `module` is a live handle to `offreg.dll` and `name` is NUL-terminated ASCII.
    let addr = unsafe { GetProcAddress(module, name.as_ptr()) }
        .ok_or_else(|| format!("offreg.dll is missing {}", String::from_utf8_lossy(name)))?;
    // SAFETY: caller specifies the exact `extern "system"` signature documented by Microsoft for `offreg.dll`.
    Ok(unsafe { std::mem::transmute_copy::<_, T>(&addr) })
}

fn offreg() -> Result<&'static OffReg, String> {
    static LIB: OnceLock<Result<OffReg, String>> = OnceLock::new();
    LIB.get_or_init(|| {
        let name = wide("offreg.dll");
        // SAFETY: loads the system `offreg.dll` exclusively from `System32`.
        let module =
            unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if module.is_null() {
            return Err("Could not load offreg.dll from System32.".into());
        }
        // Intentionally never freed so function pointers stay valid for the process lifetime.
        unsafe {
            Ok(OffReg {
                open_hive: proc_addr(module, b"OROpenHive\0")?,
                close_hive: proc_addr(module, b"ORCloseHive\0")?,
                open_key: proc_addr(module, b"OROpenKey\0")?,
                close_key: proc_addr(module, b"ORCloseKey\0")?,
                get_value: proc_addr(module, b"ORGetValue\0")?,
                set_value: proc_addr(module, b"ORSetValue\0")?,
                delete_key: proc_addr(module, b"ORDeleteKey\0")?,
                save_hive: proc_addr(module, b"ORSaveHive\0")?,
                #[cfg(test)]
                create_hive: proc_addr(module, b"ORCreateHive\0")?,
                #[cfg(test)]
                create_key: proc_addr(module, b"ORCreateKey\0")?,
            })
        }
    })
    .as_ref()
    .map_err(Clone::clone)
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

struct HiveGuard(&'static OffReg, OrHandle);

impl Drop for HiveGuard {
    fn drop(&mut self) {
        // SAFETY: `self.1` was opened by `OROpenHive` or `ORCreateHive` and is closed once.
        unsafe { (self.0.close_hive)(self.1) };
    }
}

struct KeyGuard(&'static OffReg, OrHandle);

impl Drop for KeyGuard {
    fn drop(&mut self) {
        // SAFETY: `self.1` was opened by `OROpenKey` or `ORCreateKey` and is closed once.
        unsafe { (self.0.close_key)(self.1) };
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Result<Self, String> {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        #[allow(clippy::disallowed_methods)] // private host temp directory
        fs::create_dir_all(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        #[allow(clippy::disallowed_methods)] // private host temp directory
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Opens the offline `SYSTEM` hive at `hive_path` via `offreg.dll`, sets `stornvme\Start = 0`,
/// removes `stornvme\StartOverride` if present, saves to a sibling temp file, and replaces
/// `hive_path`.
pub(crate) fn enable_stornvme_in_hive(hive_path: &Path) -> Result<(), String> {
    let api = offreg()?;
    let text = hive_path.to_str().ok_or_else(|| format!("{} isn't Unicode", hive_path.display()))?;
    let hive_wide = wide(text);
    let saved_path = hive_path.with_extension("stornvme.new");
    let saved_text = saved_path.to_str().ok_or_else(|| format!("{} isn't Unicode", saved_path.display()))?;
    let saved_wide = wide(saved_text);
    #[allow(clippy::disallowed_methods)] // private host temp file
    let _ = fs::remove_file(&saved_path);

    let mut root_raw: OrHandle = std::ptr::null_mut();
    // SAFETY: opens an offline hive file in memory without mounting it into the host registry.
    let opened = unsafe { (api.open_hive)(hive_wide.as_ptr(), &mut root_raw) };
    if opened != ERROR_SUCCESS {
        return Err(format!("OROpenHive failed for {} with error {opened}", hive_path.display()));
    }
    let root = HiveGuard(api, root_raw);
    let current = read_dword(api, root.1, Some("Select"), "Current").unwrap_or(1);
    let service_path = format!(r"ControlSet{current:03}\Services\stornvme");
    let service = open_subkey(api, root.1, &service_path)?;
    write_dword(api, service.1, "Start", SERVICE_BOOT_START)?;
    delete_subkey_if_present(api, service.1, "StartOverride")?;
    drop(service);

    // SAFETY: writes the modified offline hive to a new sibling file in format 1.5.
    let saved = unsafe { (api.save_hive)(root.1, saved_wide.as_ptr(), HIVE_TARGET_MAJOR, HIVE_TARGET_MINOR) };
    if saved != ERROR_SUCCESS {
        #[allow(clippy::disallowed_methods)] // clean up partial output file
        let _ = fs::remove_file(&saved_path);
        return Err(format!("ORSaveHive failed for {} with error {saved}", saved_path.display()));
    }
    drop(root);

    #[allow(clippy::disallowed_methods)] // replace private host temp hive file
    if let Err(error) = fs::remove_file(hive_path).and_then(|()| fs::rename(&saved_path, hive_path)) {
        let _ = fs::remove_file(&saved_path);
        return Err(format!("replacing {}: {error}", hive_path.display()));
    }
    Ok(())
}

/// Attaches a stopped Windows guest `disk`, updates `Windows\System32\config\SYSTEM` offline so
/// `stornvme` starts at boot, and writes the hive back through [`GuestVolume`].
pub(super) fn enable_stornvme_on_disk(disk: &Path) -> Result<(), String> {
    let mut attached = open_machine_disk(disk)?;
    attached.attach(false).map_err(|error| error.to_string())?;
    let windows = volumes(&attached)?
        .into_iter()
        .filter_map(|volume| GuestVolume::open(&volume.root).ok())
        .find(|volume| volume.is_dir(r"Windows\System32"))
        .ok_or_else(|| format!("no Windows volume was found on {}", disk.display()))?;
    let bytes = windows
        .read(SYSTEM_HIVE, MOST_HIVE_BYTES)
        .map_err(|error| format!("reading {SYSTEM_HIVE}: {error}"))?;
    if bytes.len() as u64 == MOST_HIVE_BYTES {
        return Err(format!("{SYSTEM_HIVE} is larger than {MOST_HIVE_BYTES} bytes"));
    }
    let temp = TempDir::new("gh-stornvme")?;
    let hive_path = temp.path().join("SYSTEM");
    #[allow(clippy::disallowed_methods)] // private host temp file
    fs::write(&hive_path, &bytes).map_err(|error| format!("{}: {error}", hive_path.display()))?;
    enable_stornvme_in_hive(&hive_path)?;
    #[allow(clippy::disallowed_methods)] // private host temp file
    let updated = fs::read(&hive_path).map_err(|error| format!("{}: {error}", hive_path.display()))?;
    windows.write(SYSTEM_HIVE, &updated).map_err(|error| format!("writing {SYSTEM_HIVE}: {error}"))?;
    for log_rel in SYSTEM_LOGS {
        if let Err(error) = windows.remove_file(log_rel)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(format!("removing {log_rel}: {error}"));
        }
    }
    Ok(())
}

fn open_subkey(api: &'static OffReg, parent: OrHandle, subkey: &str) -> Result<KeyGuard, String> {
    let subkey_wide = wide(subkey);
    let mut handle: OrHandle = std::ptr::null_mut();
    // SAFETY: opens a subkey under an open offline registry handle.
    let status = unsafe { (api.open_key)(parent, subkey_wide.as_ptr(), &mut handle) };
    if status != ERROR_SUCCESS {
        return Err(format!("OROpenKey({subkey}) failed with error {status}"));
    }
    Ok(KeyGuard(api, handle))
}

fn read_dword(api: &'static OffReg, key: OrHandle, subkey: Option<&str>, name: &str) -> Result<u32, String> {
    let subkey_wide = subkey.map(wide);
    let subkey_ptr = subkey_wide.as_ref().map_or(std::ptr::null(), Vec::as_ptr);
    let name_wide = wide(name);
    let mut kind = 0u32;
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: reads up to 4 bytes into `value` from an open offline registry handle.
    let status = unsafe {
        (api.get_value)(key, subkey_ptr, name_wide.as_ptr(), &mut kind, (&raw mut value).cast(), &mut size)
    };
    if status != ERROR_SUCCESS || kind != REG_DWORD || size != size_of::<u32>() as u32 {
        let where_text = subkey.unwrap_or(".");
        return Err(format!("ORGetValue({where_text}\\{name}) failed: status={status} kind={kind}"));
    }
    Ok(value)
}

fn write_dword(api: &'static OffReg, key: OrHandle, name: &str, value: u32) -> Result<(), String> {
    let name_wide = wide(name);
    // SAFETY: writes 4 bytes from `value` as REG_DWORD into an open offline registry handle.
    let status = unsafe {
        (api.set_value)(
            key,
            name_wide.as_ptr(),
            REG_DWORD,
            (&raw const value).cast(),
            size_of::<u32>() as u32,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!("ORSetValue({name}) failed with error {status}"));
    }
    Ok(())
}

fn delete_subkey_if_present(api: &'static OffReg, key: OrHandle, subkey: &str) -> Result<(), String> {
    let subkey_wide = wide(subkey);
    // SAFETY: removes an optional direct subkey under an open offline registry handle.
    let status = unsafe { (api.delete_key)(key, subkey_wide.as_ptr()) };
    if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        return Ok(());
    }
    Err(format!("ORDeleteKey({subkey}) failed with error {status}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_subkey(api: &'static OffReg, parent: OrHandle, name: &str) -> KeyGuard {
        let name_w = wide(name);
        let mut handle: OrHandle = std::ptr::null_mut();
        let status = unsafe {
            (api.create_key)(
                parent,
                name_w.as_ptr(),
                std::ptr::null(),
                0,
                std::ptr::null(),
                &mut handle,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(status, ERROR_SUCCESS, "ORCreateKey({name})");
        KeyGuard(api, handle)
    }

    fn verify_stornvme_enabled(hive: &Path) {
        let api = offreg().unwrap();
        let hive_w = wide(hive.to_str().unwrap());
        let mut check_raw: OrHandle = std::ptr::null_mut();
        assert_eq!(unsafe { (api.open_hive)(hive_w.as_ptr(), &mut check_raw) }, ERROR_SUCCESS);
        let check = HiveGuard(api, check_raw);
        let current = read_dword(api, check.1, Some("Select"), "Current").unwrap_or(1);
        let service_path = format!(r"ControlSet{current:03}\Services\stornvme");
        let svc = open_subkey(api, check.1, &service_path).unwrap();
        assert_eq!(read_dword(api, svc.1, None, "Start").unwrap(), SERVICE_BOOT_START);
        let ov_w = wide("StartOverride");
        let mut ov_raw: OrHandle = std::ptr::null_mut();
        let ov_status = unsafe { (api.open_key)(svc.1, ov_w.as_ptr(), &mut ov_raw) };
        assert_eq!(ov_status, ERROR_FILE_NOT_FOUND);
    }

    #[test]
    fn enable_stornvme_sets_boot_start_and_clears_override() {
        let api = offreg().unwrap();
        let dir = TempDir::new("gh-stornvme-test").unwrap();
        let hive = dir.path().join("SYSTEM");
        let mut root_raw: OrHandle = std::ptr::null_mut();
        assert_eq!(unsafe { (api.create_hive)(&mut root_raw) }, ERROR_SUCCESS);
        let root = HiveGuard(api, root_raw);

        let sel = create_subkey(api, root.1, "Select");
        write_dword(api, sel.1, "Current", 1).unwrap();
        let cs = create_subkey(api, root.1, "ControlSet001");
        let services = create_subkey(api, cs.1, "Services");
        let svc = create_subkey(api, services.1, "stornvme");
        write_dword(api, svc.1, "Start", 3).unwrap();
        let ov = create_subkey(api, svc.1, "StartOverride");
        write_dword(api, ov.1, "0", 3).unwrap();
        drop((ov, svc, services, cs, sel));

        let hive_w = wide(hive.to_str().unwrap());
        assert_eq!(
            unsafe { (api.save_hive)(root.1, hive_w.as_ptr(), HIVE_TARGET_MAJOR, HIVE_TARGET_MINOR) },
            ERROR_SUCCESS
        );
        drop(root);

        enable_stornvme_in_hive(&hive).unwrap();
        verify_stornvme_enabled(&hive);
        // Running a second time when StartOverride is already gone must still succeed.
        enable_stornvme_in_hive(&hive).unwrap();
        verify_stornvme_enabled(&hive);
    }

    #[test]
    fn enable_stornvme_updates_external_hive_when_given() {
        let Some(src) = std::env::var_os("GUESTHOUSE_TEST_SYSTEM_HIVE") else {
            return;
        };
        let dir = TempDir::new("gh-stornvme-ext").unwrap();
        let copy = dir.path().join("SYSTEM");
        #[allow(clippy::disallowed_methods)] // private host temp copy of the caller-supplied test hive
        fs::copy(&src, &copy).unwrap();
        enable_stornvme_in_hive(&copy).unwrap();
        verify_stornvme_enabled(&copy);
    }
}
