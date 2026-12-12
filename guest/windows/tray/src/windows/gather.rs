//! The facts, read from Windows as the signed-in user. Each is a few calls any account may make; one
//! that fails is left unknown and the rest go on. What the answers mean is src/parse.rs's.

use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::Mutex;

use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessCommandLineInformation};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GETIDLIST_FILTER_ENUMERATOR, CM_GETIDLIST_FILTER_PRESENT, CM_Get_DevNode_Status,
    CM_Get_Device_ID_List_SizeW, CM_Get_Device_ID_ListW, CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW,
    CR_BUFFER_SMALL, CR_SUCCESS, DIGCF_PRESENT, GUID_DEVCLASS_DISPLAY, HDEVINFO, SETUP_DI_REGISTRY_PROPERTY,
    SP_DEVINFO_DATA, SPDRP_DEVICEDESC, SPDRP_FRIENDLYNAME, SPDRP_HARDWAREID, SPDRP_MFG,
    SetupDiEnumDeviceInfo, SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW, SetupDiGetDevicePropertyW,
    SetupDiGetDeviceRegistryPropertyW,
};
use windows_sys::Win32::Devices::Properties::{
    DEVPKEY_Device_DriverVersion, DEVPROP_TYPE_STRING, DEVPROPTYPE,
};
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SERVICE_DOES_NOT_EXIST, FILETIME, GetLastError, SYSTEMTIME,
    UNICODE_STRING,
};
use windows_sys::Win32::Graphics::Gdi::{
    DEVMODEW, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_PRIMARY_DEVICE, DISPLAY_DEVICEW,
    ENUM_CURRENT_SETTINGS, EnumDisplayDevicesW, EnumDisplaySettingsW,
};
use windows_sys::Win32::NetworkManagement::WNet::WNetGetConnectionW;
use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_MULTI_SZ, RRF_RT_REG_SZ, RegGetValueW, RegOpenKeyExW,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Services::{
    OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS,
    SERVICE_STATUS,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

use super::handles::{DeviceList, Owned};
use super::{graphics, wide};
use crate::facts::{
    self, Adapter, DeviceState, Facts, Helpers, LogFile, Monitor, ServiceState, Share, Stamp, Tools,
};
use crate::parse::{self, HelperScript};

/// The agent's service.
pub const SERVICE: &str = "GuesthouseAgent";
/// Guesthouse Tools' entry in Settings > Apps.
const TOOLS_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\GuesthouseGuestTools";
const SYSTEM_KEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
const SESSION_MANAGER_KEY: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager";
/// GetDriveTypeW's answer for a network drive.
const DRIVE_REMOTE: u32 = 4;

/// One look at everything.
pub fn gather() -> Facts {
    let processes = session_processes();
    Facts {
        system: system(),
        service: service(),
        controller: controller(),
        session_helper: processes.as_ref().map(|list| list.iter().any(|p| parse::is_session_helper(&p.exe))),
        tools: tools(),
        adapters: adapters(),
        monitors: monitors(&graphics::modes()),
        shares: shares(),
        helpers: processes.as_ref().map(|list| helpers(list)),
        logs: logs(),
        restart_pending: restart_pending(),
        encoders: Some(graphics::encoders()),
        nvidia_driver: graphics::nvidia_driver(),
    }
}

/// One of the looks alone, by name, for `--soak`; false for a name it doesn't know.
pub fn gather_one(name: &str) -> bool {
    match name {
        "system" => drop(system()),
        "service" => drop(service()),
        "controller" => drop(controller()),
        "tools" => drop(tools()),
        "adapters" => drop(adapters()),
        "modes" => drop(graphics::modes()),
        "monitors" => drop(monitors(&graphics::Modes::new())),
        "shares" => drop(shares()),
        "processes" => drop(session_processes()),
        "helpers" => drop(session_processes().map(|list| helpers(&list))),
        "logs" => drop(logs()),
        "restart" => drop(restart_pending()),
        _ => return false,
    }
    true
}

/// Where the service keeps its logs: `C:\ProgramData\Guesthouse`.
pub fn data_folder() -> String {
    let base = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".to_owned());
    format!(r"{}\Guesthouse", base.trim_end_matches('\\'))
}

fn system() -> Option<String> {
    let value = |name: &str| registry_text(SYSTEM_KEY, name).ok().flatten();
    parse::system_name(
        value("ProductName").as_deref(),
        value("DisplayVersion").as_deref(),
        value("CurrentBuild").as_deref(),
    )
}

fn service() -> Option<ServiceState> {
    // The service manager is opened once and kept: opening it on every look costs more than the
    // look, and under Wine leaks a little each time.
    static MANAGER: Mutex<Option<Owned>> = Mutex::new(None);
    let mut manager = MANAGER.lock().unwrap_or_else(|e| e.into_inner());
    if manager.is_none() {
        // SAFETY: null names this computer's active database; closed if the app ever drops it.
        *manager = Owned::service(unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT) });
    }
    let manager = manager.as_ref()?;
    let name = wide(SERVICE);
    // SAFETY: the manager is open and the name ends with a nul.
    let raw = unsafe { OpenServiceW(manager.raw(), name.as_ptr(), SERVICE_QUERY_STATUS) };
    // SAFETY: straight after the call.
    let error = unsafe { GetLastError() };
    let Some(service) = Owned::service(raw) else {
        return (error == ERROR_SERVICE_DOES_NOT_EXIST).then_some(ServiceState::Missing);
    };
    // SAFETY: a plain struct, written by the call for the open service.
    let mut status: SERVICE_STATUS = unsafe { zeroed() };
    if unsafe { QueryServiceStatus(service.raw(), &mut status) } == 0 {
        return None;
    }
    parse::service_state(status.dwCurrentState)
}

/// Whether the VM's serial controller is there and not disabled, as the agent decides it.
fn controller() -> Option<bool> {
    let ids = pci_devices()?;
    Some(ids.iter().any(|id| {
        parse::is_serial_controller(id) && node_state(id).is_none_or(|state| state != DeviceState::Disabled)
    }))
}

/// The PCI devices that are present, by their instance IDs.
fn pci_devices() -> Option<Vec<String>> {
    let filter = wide("PCI");
    let flags = CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT;
    for _ in 0..2 {
        let mut size = 0u32;
        // SAFETY: the filter ends with a nul, and size is written by the call.
        if unsafe { CM_Get_Device_ID_List_SizeW(&mut size, filter.as_ptr(), flags) } != CR_SUCCESS {
            return None;
        }
        let mut buffer = vec![0u16; size as usize + 1];
        // SAFETY: the buffer holds as many characters as its length says.
        let listed = unsafe {
            CM_Get_Device_ID_ListW(filter.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32, flags)
        };
        // A device came between the two calls.
        if listed == CR_BUFFER_SMALL {
            continue;
        }
        if listed != CR_SUCCESS {
            return None;
        }
        return Some(parse::multi_text(&buffer));
    }
    None
}

/// A device's state by its instance ID.
fn node_state(id: &str) -> Option<DeviceState> {
    let id = wide(id);
    let mut node = 0u32;
    // SAFETY: the ID ends with a nul, and node is written by the call.
    if unsafe { CM_Locate_DevNodeW(&mut node, id.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) } != CR_SUCCESS {
        return None;
    }
    devnode_state(node)
}

fn devnode_state(node: u32) -> Option<DeviceState> {
    let (mut status, mut problem) = (0u32, 0u32);
    // SAFETY: both are written by the call, for a node Windows gave.
    if unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, node, 0) } != CR_SUCCESS {
        return None;
    }
    Some(parse::device_state(status, problem))
}

fn tools() -> Option<Tools> {
    let version = match registry_text(TOOLS_KEY, "DisplayVersion") {
        Ok(version) => version,
        // No entry at all: not installed.
        Err(ERROR_FILE_NOT_FOUND) => return Some(Tools::Missing),
        Err(_) => return None,
    };
    let folder = registry_text(TOOLS_KEY, "InstallLocation").ok().flatten();
    let folder = folder.map(|f| f.trim_end_matches('\\').to_owned()).filter(|f| !f.is_empty());
    let updated = folder.as_deref().and_then(newest_write).and_then(local_stamp);
    Some(Tools::Installed { version: version.filter(|v| !v.is_empty()), folder, updated })
}

/// The newest write time of the files at the top of a folder. The host's setup writes a file only
/// when its bytes change, so it is when the host last changed anything, scripts included.
fn newest_write(folder: &str) -> Option<std::time::SystemTime> {
    std::fs::read_dir(folder)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| entry.metadata().ok())
        .filter(|meta| meta.is_file())
        .filter_map(|meta| meta.modified().ok())
        .max()
}

/// A time in this Windows' own time zone, as its clock shows it then.
fn local_stamp(time: std::time::SystemTime) -> Option<Stamp> {
    // FILETIME counts 100 ns from 1601; the Unix epoch is this many of them later.
    const UNIX_EPOCH: u64 = 116_444_736_000_000_000;
    let since = time.duration_since(std::time::UNIX_EPOCH).ok()?;
    let ticks = UNIX_EPOCH + since.as_secs() * 10_000_000 + u64::from(since.subsec_nanos() / 100);
    let file_time = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    // SAFETY: plain structs, written by the calls; null is the current time zone.
    unsafe {
        let mut utc: SYSTEMTIME = zeroed();
        let mut local: SYSTEMTIME = zeroed();
        if FileTimeToSystemTime(&file_time, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTime(null(), &utc, &mut local) == 0
        {
            return None;
        }
        Some(Stamp {
            year: local.wYear,
            month: local.wMonth,
            day: local.wDay,
            hour: local.wHour,
            minute: local.wMinute,
        })
    }
}

/// Whether files of Guesthouse Tools wait for a restart to be replaced.
fn restart_pending() -> Option<bool> {
    let folder = match tools() {
        Some(Tools::Installed { folder: Some(folder), .. }) => folder,
        _ => return Some(false),
    };
    match registry_value(SESSION_MANAGER_KEY, "PendingFileRenameOperations", RRF_RT_REG_MULTI_SZ) {
        Ok(Some(entries)) => Some(parse::renames_touch(&parse::multi_text(&entries), &folder)),
        Ok(None) => Some(false),
        Err(_) => None,
    }
}

/// A text value of a key in HKLM: `Ok(None)` when the key is there without the value, `Err` with
/// Windows' error when the key isn't (ERROR_FILE_NOT_FOUND) or can't be read.
fn registry_text(key: &str, value: &str) -> Result<Option<String>, u32> {
    registry_value(key, value, RRF_RT_REG_SZ).map(|found| found.map(|units| parse::wide_text(&units)))
}

/// A value of a key in HKLM, of the kinds `kinds` allows, as UTF-16.
fn registry_value(key: &str, value: &str, kinds: u32) -> Result<Option<Vec<u16>>, u32> {
    let (key, value) = (wide(key), wide(value));
    let mut handle: HKEY = null_mut();
    // SAFETY: the name ends with a nul; the key is closed when dropped.
    let error = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, key.as_ptr(), 0, KEY_READ, &mut handle) };
    if error != 0 {
        return Err(error);
    }
    let Some(key) = Owned::key(handle) else { return Err(error) };
    let mut buffer = vec![0u16; 260];
    let mut answer = Ok(None);
    for _ in 0..2 {
        let mut bytes = (buffer.len() * 2) as u32;
        // SAFETY: the key is open, the value's name ends with a nul, the buffer holds `bytes` bytes.
        let error = unsafe {
            RegGetValueW(
                key.raw(),
                null(),
                value.as_ptr(),
                kinds,
                null_mut(),
                buffer.as_mut_ptr().cast::<c_void>(),
                &mut bytes,
            )
        };
        answer = match error {
            0 => {
                buffer.truncate((bytes as usize).div_ceil(2));
                Ok(Some(buffer))
            }
            ERROR_FILE_NOT_FOUND => Ok(None),
            ERROR_MORE_DATA => {
                // Grown between the calls: once more, with the size it said.
                buffer = vec![0u16; (bytes as usize).div_ceil(2) + 1];
                answer = Err(ERROR_MORE_DATA);
                continue;
            }
            other => Err(other),
        };
        break;
    }
    answer
}

/// The display class's devices that are present.
fn adapters() -> Option<Vec<Adapter>> {
    // SAFETY: the class's GUID, no enumerator, no window; the list is destroyed below.
    let list = DeviceList::new(unsafe {
        SetupDiGetClassDevsW(&GUID_DEVCLASS_DISPLAY, null(), null_mut(), DIGCF_PRESENT)
    })?;
    let set: HDEVINFO = list.0;
    let mut out = Vec::new();
    for index in 0.. {
        // SAFETY: a plain struct whose size the call checks.
        let mut data: SP_DEVINFO_DATA = unsafe { zeroed() };
        data.cbSize = size_of::<SP_DEVINFO_DATA>() as u32;
        // SAFETY: the set is open, and data says its size.
        if unsafe { SetupDiEnumDeviceInfo(set, index, &mut data) } == 0 {
            break;
        }
        let hardware_ids = registry_property(set, &data, SPDRP_HARDWAREID).map(|w| parse::multi_text(&w));
        let name = registry_property(set, &data, SPDRP_FRIENDLYNAME)
            .or_else(|| registry_property(set, &data, SPDRP_DEVICEDESC))
            .map(|w| parse::wide_text(&w))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "Unnamed adapter".to_owned());
        out.push(Adapter {
            name,
            manufacturer: registry_property(set, &data, SPDRP_MFG)
                .map(|w| parse::wide_text(&w))
                .filter(|maker| !maker.is_empty()),
            instance_id: instance_id(set, &data),
            driver_version: driver_version(set, &data),
            guesthouse: hardware_ids.is_some_and(|ids| parse::is_guesthouse_display(&ids)),
            state: devnode_state(data.DevInst).unwrap_or(DeviceState::Unknown),
        });
    }
    drop(list);
    Some(out)
}

/// A device's instance ID, as `ROOT\DISPLAY\0000`.
fn instance_id(set: HDEVINFO, data: &SP_DEVINFO_DATA) -> Option<String> {
    let mut buffer = [0u16; 512];
    // SAFETY: the buffer holds as many characters as said.
    let got = unsafe {
        SetupDiGetDeviceInstanceIdW(set, data, buffer.as_mut_ptr(), buffer.len() as u32, null_mut())
    };
    (got != 0).then(|| parse::wide_text(&buffer)).filter(|id| !id.is_empty())
}

/// A device's property from its registry entry, as UTF-16.
fn registry_property(
    set: HDEVINFO,
    data: &SP_DEVINFO_DATA,
    property: SETUP_DI_REGISTRY_PROPERTY,
) -> Option<Vec<u16>> {
    let mut buffer = vec![0u16; 512];
    let mut needed = 0u32;
    for _ in 0..2 {
        // SAFETY: the buffer holds as many bytes as said.
        let got = unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                set,
                data,
                property,
                null_mut(),
                buffer.as_mut_ptr().cast::<u8>(),
                (buffer.len() * 2) as u32,
                &mut needed,
            )
        };
        if got != 0 {
            buffer.truncate((needed as usize).div_ceil(2));
            return Some(buffer);
        }
        if (needed as usize) <= buffer.len() * 2 {
            return None;
        }
        buffer = vec![0u16; (needed as usize).div_ceil(2) + 1];
    }
    None
}

fn driver_version(set: HDEVINFO, data: &SP_DEVINFO_DATA) -> Option<String> {
    let mut buffer = [0u16; 128];
    let mut kind: DEVPROPTYPE = 0;
    let mut needed = 0u32;
    // SAFETY: the buffer holds as many bytes as said; the key is Windows' own.
    let got = unsafe {
        SetupDiGetDevicePropertyW(
            set,
            data,
            &DEVPKEY_Device_DriverVersion,
            &mut kind,
            buffer.as_mut_ptr().cast::<u8>(),
            (buffer.len() * 2) as u32,
            &mut needed,
            0,
        )
    };
    (got != 0 && kind == DEVPROP_TYPE_STRING).then(|| parse::wide_text(&buffer)).filter(|v| !v.is_empty())
}

/// The screens on the desktop, each with its current mode.
fn monitors(modes: &graphics::Modes) -> Option<Vec<Monitor>> {
    let mut out = Vec::new();
    for index in 0.. {
        // SAFETY: a plain struct whose size the call checks.
        let mut adapter: DISPLAY_DEVICEW = unsafe { zeroed() };
        adapter.cb = size_of::<DISPLAY_DEVICEW>() as u32;
        // SAFETY: as above; null asks for the adapters.
        if unsafe { EnumDisplayDevicesW(null(), index, &mut adapter, 0) } == 0 {
            break;
        }
        if adapter.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP == 0 {
            continue;
        }
        // SAFETY: as above.
        let mut mode: DEVMODEW = unsafe { zeroed() };
        mode.dmSize = size_of::<DEVMODEW>() as u16;
        // SAFETY: the adapter's name ends with a nul, and mode says its size.
        if unsafe { EnumDisplaySettingsW(adapter.DeviceName.as_ptr(), ENUM_CURRENT_SETTINGS, &mut mode) } == 0
        {
            continue;
        }
        // SAFETY: as above, for the first monitor on this adapter.
        let mut screen: DISPLAY_DEVICEW = unsafe { zeroed() };
        screen.cb = size_of::<DISPLAY_DEVICEW>() as u32;
        let named = unsafe { EnumDisplayDevicesW(adapter.DeviceName.as_ptr(), 0, &mut screen, 0) } != 0;
        let device = parse::wide_text(&adapter.DeviceName);
        let (refresh, hdr) = modes.get(&device.to_uppercase()).copied().unwrap_or((None, None));
        out.push(Monitor {
            device,
            name: named.then(|| parse::wide_text(&screen.DeviceString)).filter(|name| !name.is_empty()),
            width: mode.dmPelsWidth,
            height: mode.dmPelsHeight,
            hertz: mode.dmDisplayFrequency,
            refresh,
            hdr,
            primary: adapter.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE != 0,
        });
    }
    Some(out)
}

/// The network drives of this logon that are the host's shared folder.
fn shares() -> Option<Vec<Share>> {
    // SAFETY: no arguments.
    let drives = unsafe { GetLogicalDrives() };
    if drives == 0 {
        return None;
    }
    let mut out = Vec::new();
    for (bit, letter) in ('A'..='Z').enumerate() {
        if drives & (1 << bit) == 0 {
            continue;
        }
        let root = wide(&format!(r"{letter}:\"));
        // SAFETY: the root ends with a nul.
        if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_REMOTE {
            continue;
        }
        let drive = format!("{letter}:");
        let local = wide(&drive);
        let mut remote = vec![0u16; 1024];
        let mut length = remote.len() as u32;
        // SAFETY: the buffer holds `length` characters.
        if unsafe { WNetGetConnectionW(local.as_ptr(), remote.as_mut_ptr(), &mut length) } != 0 {
            continue;
        }
        let remote = parse::wide_text(&remote);
        if parse::is_shared_folder(&remote) {
            out.push(Share { drive, remote });
        }
    }
    Some(out)
}

/// A process in this session: its file name, and its id for its command line.
struct Process {
    id: u32,
    exe: String,
}

/// The processes in this app's own session.
fn session_processes() -> Option<Vec<Process>> {
    let mut mine = 0u32;
    // SAFETY: mine is written by the call.
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut mine) } == 0 {
        return None;
    }
    // SAFETY: a snapshot of the processes, closed below.
    let owned = Owned::handle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })?;
    let snapshot = owned.raw();
    let mut out = Vec::new();
    // SAFETY: a plain struct whose size the call checks.
    let mut entry: PROCESSENTRY32W = unsafe { zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    // SAFETY: the snapshot is open, and entry says its size.
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while more {
        let mut session = 0u32;
        // SAFETY: session is written by the call. A process that ended since is skipped.
        if unsafe { ProcessIdToSessionId(entry.th32ProcessID, &mut session) } != 0 && session == mine {
            out.push(Process { id: entry.th32ProcessID, exe: parse::wide_text(&entry.szExeFile) });
        }
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    Some(out)
}

/// Which of the viewer's helpers run: PowerShells in this session, as this user, running their
/// scripts.
fn helpers(processes: &[Process]) -> Helpers {
    let mut found = Helpers::default();
    // The helpers with a port: whoever listens on it, when that is a helper. Newer tools serve them
    // from a Guesthouse program whose command line this user may not read.
    for (port, pid) in listeners() {
        let Some(helper) = parse::helper_port(port) else { continue };
        let path = super::programs::image_path(pid);
        let exe = match &path {
            Some(path) => path.rsplit('\\').next().unwrap_or("").to_owned(),
            None => match processes.iter().find(|p| p.id == pid) {
                Some(process) => process.exe.clone(),
                None => continue,
            },
        };
        let line = if parse::is_powershell(&exe) { command_line(pid) } else { None };
        if parse::owns_helper(&exe, path.as_deref(), line.as_deref(), helper) {
            mark(&mut found, helper);
        }
    }
    for process in processes {
        let script = if parse::is_powershell(&process.exe) {
            command_line(process.id).as_deref().and_then(parse::helper_script)
        } else if parse::is_guesthouse_program(&process.exe) {
            command_line(process.id).as_deref().and_then(parse::viewer_helper)
        } else {
            continue;
        };
        if let Some(script) = script {
            mark(&mut found, script);
        }
    }
    found
}

fn mark(found: &mut Helpers, helper: HelperScript) {
    match helper {
        HelperScript::Clipboard => found.clipboard = true,
        HelperScript::Files => found.files = true,
        HelperScript::WindowSize => found.window_size = true,
        HelperScript::AppWindows => found.app_windows = true,
        HelperScript::IdleInput => found.idle_input = true,
    }
}

/// The TCP ports listened on, IPv4 and IPv6, with each one's process. Only Windows' table is read:
/// nothing connects to them.
fn listeners() -> Vec<(u16, u32)> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
    };
    const AF_INET: u32 = 2;
    const AF_INET6: u32 = 23;
    let mut out = Vec::new();
    for family in [AF_INET, AF_INET6] {
        let mut buffer = vec![0u64; 512];
        let mut read = false;
        for _ in 0..3 {
            let mut size = (buffer.len() * 8) as u32;
            // SAFETY: the buffer holds `size` bytes, aligned for the table.
            let error = unsafe {
                GetExtendedTcpTable(
                    buffer.as_mut_ptr().cast(),
                    &mut size,
                    0,
                    family,
                    TCP_TABLE_OWNER_PID_LISTENER,
                    0,
                )
            };
            if error == 0 {
                read = true;
                break;
            }
            // ERROR_INSUFFICIENT_BUFFER: the size it needs is in `size`.
            if error != 122 {
                break;
            }
            buffer = vec![0u64; (size as usize).div_ceil(8) + 64];
        }
        if !read {
            continue;
        }
        let count = buffer[0] as u32 as usize;
        // The rows start after the count, at the rows' alignment: 4 bytes in.
        let rows = buffer.as_ptr().cast::<u8>().wrapping_add(4);
        let room = buffer.len() * 8 - 4;
        if family == AF_INET {
            let wanted = count.min(room / size_of::<MIB_TCPROW_OWNER_PID>());
            // SAFETY: `wanted` rows inside the buffer, written by the call.
            let rows = unsafe { std::slice::from_raw_parts(rows.cast::<MIB_TCPROW_OWNER_PID>(), wanted) };
            out.extend(rows.iter().map(|row| (u16::from_be(row.dwLocalPort as u16), row.dwOwningPid)));
        } else {
            let wanted = count.min(room / size_of::<MIB_TCP6ROW_OWNER_PID>());
            // SAFETY: as above.
            let rows = unsafe { std::slice::from_raw_parts(rows.cast::<MIB_TCP6ROW_OWNER_PID>(), wanted) };
            out.extend(rows.iter().map(|row| (u16::from_be(row.dwLocalPort as u16), row.dwOwningPid)));
        }
    }
    out
}

/// A process's command line. Only a process of this user's (or one it may query) answers.
fn command_line(id: u32) -> Option<String> {
    // SAFETY: the handle is closed below.
    let owned = Owned::handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, id) })?;
    let process = owned.raw();
    // A UNICODE_STRING and the text after it, in 8-byte units for its pointer's alignment.
    let mut buffer = vec![0u64; 512];
    let mut answer = None;
    for _ in 0..2 {
        let mut needed = 0u32;
        let bytes = (buffer.len() * 8) as u32;
        // SAFETY: the buffer holds `bytes` bytes, and is aligned for the struct at its start.
        let status = unsafe {
            NtQueryInformationProcess(
                process,
                ProcessCommandLineInformation,
                buffer.as_mut_ptr().cast::<c_void>(),
                bytes,
                &mut needed,
            )
        };
        if status >= 0 {
            // SAFETY: the call wrote the struct at the buffer's start, pointing into the buffer.
            let text = unsafe { &*buffer.as_ptr().cast::<UNICODE_STRING>() };
            if !text.Buffer.is_null() {
                // SAFETY: Length bytes of UTF-16 at Buffer, inside the buffer.
                let units = unsafe { std::slice::from_raw_parts(text.Buffer, text.Length as usize / 2) };
                answer = Some(String::from_utf16_lossy(units));
            }
            break;
        }
        if needed as usize <= buffer.len() * 8 {
            break;
        }
        buffer = vec![0u64; (needed as usize).div_ceil(8)];
    }
    answer
}

fn logs() -> Vec<LogFile> {
    facts::log_files(&data_folder(), |path| std::fs::File::open(path).is_ok())
}
