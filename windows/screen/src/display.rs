//! The monitor a window is on, as Windows drives it: its refresh rate exactly (a fraction, so 59.94
//! Hz stays 59.94), for asking the guest to match it; and how bright it shows SDR white, for drawing
//! the bar over an HDR picture.

use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{ERROR_SUCCESS, HWND};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW, MonitorFromWindow,
};

/// The refresh rate of the monitor most of `window` is on, in thousandths of a hertz, or 0 when
/// Windows doesn't say.
pub fn refresh_millihertz(window: HWND) -> u32 {
    let Some(path) = path_of(window) else { return 0 };
    let rate = path.targetInfo.refreshRate;
    if rate.Denominator == 0 {
        return 0;
    }
    (u64::from(rate.Numerator) * 1000 / u64::from(rate.Denominator)) as u32
}

/// How bright the monitor `window` is on shows SDR white, over 80 nits (scRGB's 1.0): 1 on an SDR
/// monitor, Windows' "SDR content brightness" on an HDR one.
pub fn sdr_white(window: HWND) -> f32 {
    let Some(path) = path_of(window) else { return 1.0 };
    let mut level = DISPLAYCONFIG_SDR_WHITE_LEVEL {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
            size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        },
        ..Default::default()
    };
    // SAFETY: a query into a struct of the size it says.
    if unsafe { DisplayConfigGetDeviceInfo(&mut level.header) } != ERROR_SUCCESS.0 as i32
        || level.SDRWhiteLevel == 0
    {
        return 1.0;
    }
    // In thousandths of 80 nits.
    level.SDRWhiteLevel as f32 / 1000.0
}

/// The active display path of the monitor most of `window` is on.
fn path_of(window: HWND) -> Option<DISPLAYCONFIG_PATH_INFO> {
    let device = monitor_device(window)?;
    // SAFETY: buffers of the sizes Windows asks for, read only as far as it filled them.
    unsafe {
        let (mut path_count, mut mode_count) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
            != ERROR_SUCCESS
        {
            return None;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        ) != ERROR_SUCCESS
        {
            return None;
        }
        for path in &paths[..path_count as usize] {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut source.header) != ERROR_SUCCESS.0 as i32 {
                continue;
            }
            if wide(&source.viewGdiDeviceName) == device {
                return Some(*path);
            }
        }
    }
    None
}

/// The GDI name (`\\.\DISPLAY1`) of the monitor most of `window` is on.
fn monitor_device(window: HWND) -> Option<String> {
    // SAFETY: plain queries about the window's monitor, into a struct of the size it says.
    unsafe {
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        GetMonitorInfoW(monitor, &mut info.monitorInfo).as_bool().then(|| wide(&info.szDevice))
    }
}

fn wide(text: &[u16]) -> String {
    let end = text.iter().position(|&unit| unit == 0).unwrap_or(text.len());
    String::from_utf16_lossy(&text[..end])
}
