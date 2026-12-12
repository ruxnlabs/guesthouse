//! What the screens and the GPU say beyond the device list: each screen's exact refresh rate and
//! advanced colour (HDR) from the display configuration, and the hardware video encoders, NVIDIA's
//! own and Media Foundation's, which don't change while Windows runs and are read once.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::{size_of, transmute, zeroed};
use std::ptr::null_mut;
use std::sync::OnceLock;

use windows_sys::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes,
    QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
use windows_sys::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::core::GUID;

use super::handles::Owned;
use super::wide;
use crate::facts::{Encoders, Hdr};
use crate::parse;

/// A screen's refresh rate as a fraction, and its HDR, by its GDI name in upper case (`\\.\DISPLAY1`).
pub type Modes = HashMap<String, (Option<(u32, u32)>, Option<Hdr>)>;

pub fn modes() -> Modes {
    let mut out = Modes::new();
    let Some((paths, _)) = active_paths() else { return out };
    for path in paths {
        // SAFETY: plain structs; the header says which and how big.
        let mut source: DISPLAYCONFIG_SOURCE_DEVICE_NAME = unsafe { zeroed() };
        source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        source.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        source.header.adapterId = path.sourceInfo.adapterId;
        source.header.id = path.sourceInfo.id;
        // SAFETY: as above.
        if unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } != 0 {
            continue;
        }
        let rate = path.targetInfo.refreshRate;
        let refresh = (rate.Denominator > 0).then_some((rate.Numerator, rate.Denominator));
        // SAFETY: as above.
        let mut colour: DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO = unsafe { zeroed() };
        colour.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO;
        colour.header.size = size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32;
        colour.header.adapterId = path.targetInfo.adapterId;
        colour.header.id = path.targetInfo.id;
        // SAFETY: as above. Bit 0 says it can, bit 1 that it is on.
        let hdr = (unsafe { DisplayConfigGetDeviceInfo(&mut colour.header) } == 0).then(|| {
            let value = unsafe { colour.Anonymous.value };
            match (value & 1 != 0, value & 2 != 0) {
                (false, _) => Hdr::Unsupported,
                (true, false) => Hdr::Off,
                (true, true) => Hdr::On,
            }
        });
        out.insert(parse::wide_text(&source.viewGdiDeviceName).to_uppercase(), (refresh, hdr));
    }
    out
}

fn active_paths() -> Option<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
    for _ in 0..3 {
        let (mut path_count, mut mode_count) = (0u32, 0u32);
        // SAFETY: both counts are written by the call.
        if unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count) }
            != 0
        {
            return None;
        }
        // SAFETY: plain structs, filled by the call.
        let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> = vec![unsafe { zeroed() }; path_count as usize];
        let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> = vec![unsafe { zeroed() }; mode_count as usize];
        // SAFETY: the arrays hold as many as the counts say.
        let error = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                null_mut(),
            )
        };
        // A screen came between the two calls.
        if error == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if error != 0 {
            return None;
        }
        paths.truncate(path_count as usize);
        modes.truncate(mode_count as usize);
        return Some((paths, modes));
    }
    None
}

/// The encoders, looked for once.
pub fn encoders() -> Encoders {
    static ONCE: OnceLock<Encoders> = OnceLock::new();
    // On a thread of its own that ends after: COM's and Media Foundation's state for it, and any
    // worker threads they start, go with it rather than staying in the tray's process all day.
    *ONCE.get_or_init(|| {
        let asked = std::thread::Builder::new().name("encoders".into()).spawn(|| Encoders {
            nvenc: loads("nvEncodeAPI64.dll"),
            h264: hardware_encoders(&H264),
            hevc: hardware_encoders(&HEVC),
        });
        asked.ok().and_then(|thread| thread.join().ok()).unwrap_or(Encoders {
            nvenc: false,
            h264: None,
            hevc: None,
        })
    })
}

/// Whether a DLL in System32 loads, as NVIDIA's driver puts nvEncodeAPI64.dll there.
fn loads(name: &str) -> bool {
    let name = wide(name);
    // SAFETY: the name ends with a nul; only System32 is searched; freed straight away.
    Owned::library(unsafe { LoadLibraryExW(name.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) })
        .is_some()
}

// Media Foundation isn't in windows-sys: its few functions are looked up in mfplat.dll, and its
// GUIDs are mfapi.h's and mftransform.h's.
const VIDEO_ENCODER: GUID = GUID::from_u128(0xf79eac7d_e545_4387_bdee_d647d7bde42a);
const VIDEO: GUID = GUID::from_u128(0x73646976_0000_0010_8000_00aa00389b71);
const H264: GUID = GUID::from_u128(0x34363248_0000_0010_8000_00aa00389b71);
const HEVC: GUID = GUID::from_u128(0x43564548_0000_0010_8000_00aa00389b71);
const MF_VERSION: u32 = 0x0002_0070;
const MFSTARTUP_LITE: u32 = 1;
const MFT_ENUM_FLAG_HARDWARE: u32 = 0x4;
const MFT_ENUM_FLAG_SORTANDFILTER: u32 = 0x40;

#[repr(C)]
struct TypeInfo {
    major: GUID,
    sub: GUID,
}

type Startup = unsafe extern "system" fn(u32, u32) -> i32;
type Shutdown = unsafe extern "system" fn() -> i32;
type EnumEx = unsafe extern "system" fn(
    GUID,
    u32,
    *const TypeInfo,
    *const TypeInfo,
    *mut *mut *mut c_void,
    *mut u32,
) -> i32;

/// How many hardware encoders Media Foundation lists for a codec; None when it couldn't be asked.
fn hardware_encoders(codec: &GUID) -> Option<u32> {
    let name = wide("mfplat.dll");
    // SAFETY: as in `loads`; freed when dropped, after the functions' last use below.
    let library =
        Owned::library(unsafe { LoadLibraryExW(name.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) })?;
    let module = library.raw();
    // SAFETY: the names end with a nul; the types are mfapi.h's for these functions.
    let found = unsafe {
        (
            GetProcAddress(module, c"MFStartup".as_ptr().cast()),
            GetProcAddress(module, c"MFShutdown".as_ptr().cast()),
            GetProcAddress(module, c"MFTEnumEx".as_ptr().cast()),
        )
    };
    let answer = match found {
        (Some(startup), Some(shutdown), Some(enum_ex)) => {
            // SAFETY: as above.
            type Found = unsafe extern "system" fn() -> isize;
            let (startup, shutdown, enum_ex) = unsafe {
                (
                    transmute::<Found, Startup>(startup),
                    transmute::<Found, Shutdown>(shutdown),
                    transmute::<Found, EnumEx>(enum_ex),
                )
            };
            count(codec, startup, shutdown, enum_ex)
        }
        _ => None,
    };
    drop(library);
    answer
}

fn count(codec: &GUID, startup: Startup, shutdown: Shutdown, enum_ex: EnumEx) -> Option<u32> {
    // SAFETY: COM for this short thread, ended below.
    let com = unsafe { CoInitializeEx(null_mut(), COINIT_MULTITHREADED as u32) } >= 0;
    let answer = enumerate(codec, startup, shutdown, enum_ex);
    if com {
        // SAFETY: matches the call above.
        unsafe { CoUninitialize() };
    }
    answer
}

fn enumerate(codec: &GUID, startup: Startup, shutdown: Shutdown, enum_ex: EnumEx) -> Option<u32> {
    // SAFETY: plain calls; shut down below.
    if unsafe { startup(MF_VERSION, MFSTARTUP_LITE) } < 0 {
        return None;
    }
    let output = TypeInfo { major: VIDEO, sub: *codec };
    let mut list: *mut *mut c_void = null_mut();
    let mut found = 0u32;
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
    // SAFETY: the list and count are written by the call; the list is freed below.
    let result = unsafe { enum_ex(VIDEO_ENCODER, flags, std::ptr::null(), &output, &mut list, &mut found) };
    if result >= 0 && !list.is_null() {
        for index in 0..found as usize {
            // SAFETY: each is an IMFActivate; Release is the third entry of every COM object's table.
            unsafe {
                let object = *list.add(index);
                if !object.is_null() {
                    let table = *(object as *const *const usize);
                    let release: unsafe extern "system" fn(*mut c_void) -> u32 = transmute(*table.add(2));
                    release(object);
                }
            }
        }
        // SAFETY: the array Media Foundation allocated.
        unsafe { CoTaskMemFree(list.cast()) };
    }
    // SAFETY: started above.
    unsafe { shutdown() };
    (result >= 0).then_some(found)
}

/// NVIDIA's own driver version, as `566.94`, from its kernel driver's file version. Under GPU-PV
/// the host's driver is copied into HostDriverStore and the adapter shows Microsoft's numbering;
/// on a real card it is in DriverStore. Read once: a new driver comes with a restart.
pub fn nvidia_driver() -> Option<String> {
    static FOUND: OnceLock<Option<String>> = OnceLock::new();
    FOUND
        .get_or_init(|| {
            let windows = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());
            let mut best: Option<(u64, String)> = None;
            for store in ["HostDriverStore", "DriverStore"] {
                let folder =
                    std::path::Path::new(&windows).join("System32").join(store).join("FileRepository");
                let Ok(entries) = std::fs::read_dir(&folder) else { continue };
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                    if !name.starts_with("nv") {
                        continue;
                    }
                    let file = entry.path().join("nvlddmkm.sys");
                    if let Some((number, text)) = file_version(&file)
                        && best.as_ref().is_none_or(|(most, _)| number > *most)
                    {
                        best = Some((number, text));
                    }
                }
                // The host's driver, where there is one, is the one in use.
                if best.is_some() {
                    break;
                }
            }
            best.and_then(|(_, text)| parse::nvidia_version(&text))
        })
        .clone()
}

/// A file's version, as a number to compare and as `32.0.15.6694`.
fn file_version(path: &std::path::Path) -> Option<(u64, String)> {
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
    };
    let name = wide(&path.to_string_lossy());
    // SAFETY: the name ends with a nul; the buffer is as big as asked, and VerQueryValueW points into it.
    let size = unsafe { GetFileVersionInfoSizeW(name.as_ptr(), null_mut()) };
    if size == 0 {
        return None;
    }
    let mut data = vec![0u64; (size as usize).div_ceil(8)];
    if unsafe { GetFileVersionInfoW(name.as_ptr(), 0, size, data.as_mut_ptr().cast::<c_void>()) } == 0 {
        return None;
    }
    let root = wide("\\");
    let mut info: *mut c_void = null_mut();
    let mut length = 0u32;
    if unsafe { VerQueryValueW(data.as_ptr().cast::<c_void>(), root.as_ptr(), &mut info, &mut length) } == 0
        || info.is_null()
        || (length as usize) < size_of::<VS_FIXEDFILEINFO>()
    {
        return None;
    }
    // SAFETY: a VS_FIXEDFILEINFO inside `data`, which lives to here.
    let fixed = unsafe { &*info.cast::<VS_FIXEDFILEINFO>() };
    let (high, low) = (fixed.dwFileVersionMS, fixed.dwFileVersionLS);
    let text = format!("{}.{}.{}.{}", high >> 16, high & 0xffff, low >> 16, low & 0xffff);
    Some(((u64::from(high) << 32) | u64::from(low), text))
}
