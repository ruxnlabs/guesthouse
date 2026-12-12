//! Readiness's readings (src/readiness.rs judges them): a handful of registry values, the active
//! power plan, the screens' mode lists and C:'s free space. Read once each time it is asked for.

use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Graphics::Gdi::{DEVMODEW, EnumDisplaySettingsW};
use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows_sys::Win32::System::Power::{PowerGetActiveScheme, PowerReadFriendlyName};
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
use windows_sys::core::GUID;

use super::registry::{read_dword, value_count};
use super::wide;
use crate::facts::{Facts, Hdr};
use crate::readiness::{Inputs, Screen};

pub fn read(facts: Option<&Facts>) -> Inputs {
    let device_guard = r"SYSTEM\CurrentControlSet\Control\DeviceGuard";
    let defender = r"SOFTWARE\Microsoft\Windows Defender";
    Inputs {
        memory_integrity: Some(
            read_dword(
                HKEY_LOCAL_MACHINE,
                &format!(r"{device_guard}\Scenarios\HypervisorEnforcedCodeIntegrity"),
                "Enabled",
            ) == Some(1),
        ),
        vbs: Some(
            read_dword(HKEY_LOCAL_MACHINE, device_guard, "EnableVirtualizationBasedSecurity") == Some(1),
        ),
        power_plan: power_plan(),
        // Missing means on: Windows' default.
        game_mode: Some(
            read_dword(HKEY_CURRENT_USER, r"Software\Microsoft\GameBar", "AutoGameModeEnabled") != Some(0),
        ),
        screens: facts
            .and_then(|f| f.monitors.as_ref())
            .map(|list| list.iter().map(screen).collect())
            .unwrap_or_default(),
        c_drive: c_drive(),
        defender_realtime: Some(
            read_dword(
                HKEY_LOCAL_MACHINE,
                &format!(r"{defender}\Real-Time Protection"),
                "DisableRealtimeMonitoring",
            ) != Some(1),
        ),
        defender_exclusions: value_count(HKEY_LOCAL_MACHINE, &format!(r"{defender}\Exclusions\Paths")),
    }
}

fn screen(monitor: &crate::facts::Monitor) -> Screen {
    let device = wide(&monitor.device);
    let mut most = monitor.hertz;
    for index in 0.. {
        // SAFETY: a plain struct whose size the call checks; the name ends with a nul.
        let mut mode: DEVMODEW = unsafe { zeroed() };
        mode.dmSize = size_of::<DEVMODEW>() as u16;
        if unsafe { EnumDisplaySettingsW(device.as_ptr(), index, &mut mode) } == 0 {
            break;
        }
        if mode.dmPelsWidth == monitor.width && mode.dmPelsHeight == monitor.height {
            most = most.max(mode.dmDisplayFrequency);
        }
    }
    Screen {
        name: monitor.name.clone().unwrap_or_else(|| monitor.device.trim_start_matches(r"\\.\").to_owned()),
        hertz: monitor.hertz,
        most,
        hdr_on: match monitor.hdr {
            Some(Hdr::On) => Some(true),
            Some(Hdr::Off) => Some(false),
            _ => None,
        },
    }
}

fn guid_text(guid: &GUID) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{}",
        guid.data1,
        guid.data2,
        guid.data3,
        guid.data4[0],
        guid.data4[1],
        guid.data4[2..].iter().map(|b| format!("{b:02x}")).collect::<String>()
    )
}

fn power_plan() -> Option<(String, String)> {
    let mut active: *mut GUID = null_mut();
    // SAFETY: Windows allocates the GUID, freed below.
    if unsafe { PowerGetActiveScheme(null_mut(), &mut active) } != 0 || active.is_null() {
        return None;
    }
    // SAFETY: as above.
    let guid = unsafe { *active };
    unsafe { LocalFree(active.cast()) };
    let mut buffer = [0u16; 256];
    let mut size = (buffer.len() * 2) as u32;
    // SAFETY: the buffer holds `size` bytes.
    let named = unsafe {
        PowerReadFriendlyName(null_mut(), &guid, null(), null(), buffer.as_mut_ptr().cast::<u8>(), &mut size)
    } == 0;
    let name = if named { crate::parse::wide_text(&buffer) } else { "Unnamed plan".to_owned() };
    Some((guid_text(&guid), name))
}

fn c_drive() -> Option<(u64, u64)> {
    let root = wide(r"C:\");
    let (mut free, mut total, mut all_free) = (0u64, 0u64, 0u64);
    // SAFETY: the root ends with a nul; the sizes are written by the call.
    (unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut free, &mut total, &mut all_free) } != 0)
        .then_some((free, total))
}
