//! The display driver's monitor in this session: where it is on the desktop, and its mode, sized to
//! the viewer's window. The same steps as the window size's helper of Guesthouse's program
//! (`guest/windows/app`, remoteman's viewer): the monitor is the one whose ID is the driver's EDID
//! (GHS0001), not its adapter's name, which remoteman's display shares; a size the driver doesn't list is added to its list through its
//! control device (`SETMODES`, `vdd_control_ioctl.h`), and Windows switched to it once listed.

use std::time::{Duration, Instant};

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_Get_Device_Interface_List_SizeW, CM_Get_Device_Interface_ListW,
    CR_SUCCESS,
};
use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Graphics::Gdi::{
    CDS_NORESET, CDS_SET_PRIMARY, CDS_UPDATEREGISTRY, ChangeDisplaySettingsExW, DEVMODEW,
    DISP_CHANGE_SUCCESSFUL, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_PRIMARY_DEVICE,
    DISPLAY_DEVICEW, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, DM_POSITION, ENUM_CURRENT_SETTINGS,
    EnumDisplayDevicesW, EnumDisplaySettingsW,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};
use windows_sys::core::GUID;

use crate::place::{Rect, hertz};

/// The driver's monitor, from its EDID.
const OUR_MONITOR: &str = r"MONITOR\GHS0001\";
/// The driver's control device and its one command (`vdd_control_ioctl.h`).
const CONTROL: GUID = GUID::from_u128(0xDA9F8C2B_7E4F_49A1_9D4E_6F2B0E1A0C4D);
const COMMAND: u32 = 0x0022_A000;
/// How long a new mode may take to show in Windows' list once the driver has it.
const LIST_PATIENCE: Duration = Duration::from_secs(4);

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn text(units: &[u16]) -> String {
    let end = units.iter().position(|&unit| unit == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

fn device() -> DISPLAY_DEVICEW {
    // SAFETY: a plain struct, zeroed, with its size set as Windows wants.
    let mut device: DISPLAY_DEVICEW = unsafe { std::mem::zeroed() };
    device.cb = size_of::<DISPLAY_DEVICEW>() as u32;
    device
}

fn mode() -> DEVMODEW {
    // SAFETY: as above.
    let mut mode: DEVMODEW = unsafe { std::mem::zeroed() };
    mode.dmSize = size_of::<DEVMODEW>() as u16;
    mode
}

/// The GDI name (`\\.\DISPLAY5`) of the adapter output showing the driver's monitor.
fn our_display() -> Option<Vec<u16>> {
    for index in 0.. {
        let mut adapter = device();
        // SAFETY: fills the struct given.
        if unsafe { EnumDisplayDevicesW(std::ptr::null(), index, &mut adapter, 0) } == 0 {
            return None;
        }
        if adapter.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP == 0 {
            continue;
        }
        for monitor_index in 0.. {
            let mut monitor = device();
            // SAFETY: as above, with the adapter's own name.
            if unsafe { EnumDisplayDevicesW(adapter.DeviceName.as_ptr(), monitor_index, &mut monitor, 0) }
                == 0
            {
                break;
            }
            if text(&monitor.DeviceID).to_ascii_uppercase().starts_with(OUR_MONITOR) {
                return Some(adapter.DeviceName.to_vec());
            }
        }
    }
    None
}

fn current(display: &[u16]) -> Option<DEVMODEW> {
    let mut found = mode();
    // SAFETY: fills the struct given.
    (unsafe { EnumDisplaySettingsW(display.as_ptr(), ENUM_CURRENT_SETTINGS, &mut found) } != 0)
        .then_some(found)
}

/// The driver's monitor on the desktop, and the whole virtual desktop.
pub fn our_monitor() -> Option<(Rect, Rect)> {
    let display = our_display()?;
    let now = current(&display)?;
    // SAFETY: the position is the display member of the union, as EnumDisplaySettings fills it.
    let position = unsafe { now.Anonymous1.Anonymous2.dmPosition };
    let monitor = Rect {
        left: position.x,
        top: position.y,
        width: now.dmPelsWidth as i32,
        height: now.dmPelsHeight as i32,
    };
    // SAFETY: plain queries.
    let desktop = unsafe {
        Rect {
            left: GetSystemMetrics(SM_XVIRTUALSCREEN),
            top: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN),
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    };
    Some((monitor, desktop))
}

/// Makes the driver's monitor the desktop's main display when another one is: on a Windows host
/// the guest also has Hyper-V's basic screen, which starts as the main one, so windows opened
/// where the viewer doesn't show. The others stay on the desktop, to the right of ours, each where
/// the one before it ends. Windows keeps the arrangement for this set of monitors, so it's done
/// once. Says what it did, or `None` when ours is the main display already or isn't there.
pub fn make_main() -> Option<String> {
    let ours = our_display()?;
    let mut others = Vec::new();
    for index in 0.. {
        let mut adapter = device();
        // SAFETY: fills the struct given.
        if unsafe { EnumDisplayDevicesW(std::ptr::null(), index, &mut adapter, 0) } == 0 {
            break;
        }
        if adapter.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP == 0 {
            continue;
        }
        if adapter.DeviceName == ours[..] {
            if adapter.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE != 0 {
                return None;
            }
        } else {
            others.push(adapter);
        }
    }
    let change = |display: &[u16], mode: &DEVMODEW, flags| {
        // SAFETY: a display's own name and a mode that outlives the call; nothing is applied yet.
        unsafe {
            ChangeDisplaySettingsExW(display.as_ptr(), mode, std::ptr::null_mut(), flags, std::ptr::null())
        }
    };
    // The main display is the one at the desktop's origin. Its size goes with its place, as a
    // place alone leaves ours at its smallest mode.
    let mut next = current(&ours)?;
    next.dmFields = DM_POSITION | DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
    next.Anonymous1.Anonymous2.dmPosition.x = 0;
    next.Anonymous1.Anonymous2.dmPosition.y = 0;
    let mut right = next.dmPelsWidth as i32;
    let mut said = format!(
        "the driver's monitor is the main display now: {}",
        change(&ours, &next, CDS_SET_PRIMARY | CDS_UPDATEREGISTRY | CDS_NORESET)
    );
    for other in &others {
        let Some(mut moved) = current(&other.DeviceName) else { continue };
        moved.dmFields = DM_POSITION;
        moved.Anonymous1.Anonymous2.dmPosition.x = right;
        moved.Anonymous1.Anonymous2.dmPosition.y = 0;
        right += moved.dmPelsWidth as i32;
        let result = change(&other.DeviceName, &moved, CDS_UPDATEREGISTRY | CDS_NORESET);
        said.push_str(&format!(", {} beside it {result}", text(&other.DeviceString)));
    }
    // SAFETY: applies what was set above.
    let applied = unsafe {
        ChangeDisplaySettingsExW(
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    };
    said.push_str(&format!(", applied {applied}"));
    Some(said)
}

/// Every mode the display lists, as `WIDTHxHEIGHTxHZ`.
fn listed(display: &[u16]) -> Vec<(u32, u32, u32)> {
    let mut modes = Vec::new();
    for index in 0.. {
        let mut found = mode();
        // SAFETY: fills the struct given.
        if unsafe { EnumDisplaySettingsW(display.as_ptr(), index, &mut found) } == 0 {
            break;
        }
        let entry = (found.dmPelsWidth, found.dmPelsHeight, found.dmDisplayFrequency);
        if !modes.contains(&entry) {
            modes.push(entry);
        }
    }
    modes
}

/// Asks the driver to list `modes`, through its control device.
fn send_modes(modes: &[(u32, u32, u32)]) -> Result<(), String> {
    let list: Vec<String> =
        modes.iter().map(|(width, height, rate)| format!("{width}x{height}x{rate}")).collect();
    let command = wide(&format!("SETMODES {}", list.join(",")));
    // SAFETY: Windows' device interface list for the driver's GUID, read into a buffer of the size it
    // gives; the device opened, sent one buffer, and closed.
    unsafe {
        let mut size = 0u32;
        let guid = CONTROL;
        if CM_Get_Device_Interface_List_SizeW(
            &mut size,
            &guid,
            std::ptr::null(),
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        ) != CR_SUCCESS
            || size <= 1
        {
            return Err("no control device".into());
        }
        let mut paths = vec![0u16; size as usize];
        if CM_Get_Device_Interface_ListW(
            &guid,
            std::ptr::null(),
            paths.as_mut_ptr(),
            size,
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        ) != CR_SUCCESS
        {
            return Err("no control device".into());
        }
        let device = CreateFileW(
            paths.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if device == INVALID_HANDLE_VALUE {
            return Err(format!("control device not opened: {}", std::io::Error::last_os_error()));
        }
        let mut returned = 0u32;
        let sent = DeviceIoControl(
            device,
            COMMAND,
            command.as_ptr().cast(),
            (command.len() * 2) as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        );
        let error = std::io::Error::last_os_error();
        CloseHandle(device);
        if sent == 0 {
            return Err(format!("modes refused: {error}"));
        }
    }
    Ok(())
}

/// The GDI name (`\\.\DISPLAY1`) of the desktop's primary display, used when Guesthouse's virtual
/// display driver is absent (such as on native VMM with Hyper-V's synthetic display).
fn primary_display() -> Option<Vec<u16>> {
    for index in 0.. {
        let mut adapter = device();
        // SAFETY: fills the struct given.
        if unsafe { EnumDisplayDevicesW(std::ptr::null(), index, &mut adapter, 0) } == 0 {
            return None;
        }
        if adapter.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP != 0
            && adapter.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE != 0
        {
            return Some(adapter.DeviceName.to_vec());
        }
    }
    None
}

/// Picks the closest available mode to `(width, height)` from `modes`, preferring an exact match.
fn nearest_mode(modes: &[(u32, u32, u32)], width: u32, height: u32, rate: u32) -> Option<(u32, u32, u32)> {
    modes.iter().copied().min_by_key(|&(w, h, r)| {
        let dist = (w as i64 - width as i64).abs() + (h as i64 - height as i64).abs();
        let exact = u32::from(w != width || h != height);
        let rate_diff = (r as i64 - rate as i64).abs();
        (exact, dist, rate_diff)
    })
}

/// Sizes the driver's monitor to `width` x `height` at `millihertz` (0 keeps the rate), adding the
/// mode to the driver's list first if it isn't there. Falls back to the nearest mode on the
/// primary display when Guesthouse's virtual display driver isn't installed.
pub fn size(width: u32, height: u32, millihertz: u32) -> String {
    let Some((display, can_add_modes)) =
        our_display().map(|d| (d, true)).or_else(|| primary_display().map(|d| (d, false)))
    else {
        return "no display".into();
    };
    let Some(now) = current(&display) else { return "no current mode".into() };
    let rate = if millihertz == 0 { now.dmDisplayFrequency } else { hertz(millihertz) };
    let (width, height, rate) = if can_add_modes {
        (width, height, rate)
    } else {
        let modes = listed(&display);
        let Some(chosen) = nearest_mode(&modes, width, height, rate) else {
            return "no listed modes".into();
        };
        chosen
    };
    if (now.dmPelsWidth, now.dmPelsHeight, now.dmDisplayFrequency) == (width, height, rate) {
        return format!("already {width}x{height} at {rate} Hz");
    }
    let wanted = (width, height, rate);
    if can_add_modes && !listed(&display).contains(&wanted) {
        let mut modes = listed(&display);
        modes.push(wanted);
        if let Err(error) = send_modes(&modes) {
            return error;
        }
        let start = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(30));
            if our_display().is_some_and(|display| listed(&display).contains(&wanted)) {
                break;
            }
            if start.elapsed() > LIST_PATIENCE {
                return format!("{width}x{height} at {rate} Hz not listed");
            }
        }
    }
    let Some(display) = (if can_add_modes { our_display() } else { primary_display() }) else {
        return "no display".into();
    };
    let Some(mut next) = current(&display) else { return "no current mode".into() };
    next.dmPelsWidth = width;
    next.dmPelsHeight = height;
    next.dmDisplayFrequency = rate;
    next.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
    // SAFETY: a mode of the display's own, changed in the three fields named.
    let result = unsafe {
        ChangeDisplaySettingsExW(
            display.as_ptr(),
            &next,
            std::ptr::null_mut(),
            CDS_UPDATEREGISTRY,
            std::ptr::null(),
        )
    };
    if result == DISP_CHANGE_SUCCESSFUL {
        format!("set {width}x{height} at {rate} Hz")
    } else {
        format!("refused: {result}")
    }
}

#[cfg(test)]
mod tests {
    use super::nearest_mode;

    #[test]
    fn nearest_mode_prefers_exact_then_closest() {
        let modes = [(800, 600, 60), (1360, 768, 60), (1680, 1050, 60), (1920, 1080, 60)];
        assert_eq!(nearest_mode(&modes, 1360, 768, 60), Some((1360, 768, 60)));
        assert_eq!(nearest_mode(&modes, 1366, 768, 60), Some((1360, 768, 60)));
        assert_eq!(nearest_mode(&modes, 1920, 1080, 60), Some((1920, 1080, 60)));
        assert_eq!(nearest_mode(&[], 1920, 1080, 60), None);
    }
}
