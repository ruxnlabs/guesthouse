//! What Windows answers, read into facts: names, IDs, command lines and status numbers. Plain text and
//! numbers in, so it is tested on any system; the calls that get them are in src/windows/gather.rs.

use crate::facts::{DeviceState, ServiceState};

/// The address the host serves the shared folder at, inside the VM.
pub const SHARE_HOST: &str = "10.0.2.4";

/// A device node that started (cfgmgr32's DN_STARTED).
pub const DN_STARTED: u32 = 0x0000_0008;
/// A device node with a problem code (DN_HAS_PROBLEM).
pub const DN_HAS_PROBLEM: u32 = 0x0000_0400;
/// The problem code of a device someone disabled (CM_PROB_DISABLED).
pub const CM_PROB_DISABLED: u32 = 22;

/// The scripts of the viewer's helpers, as the session's helper starts them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperScript {
    Clipboard,
    Files,
    WindowSize,
}

impl HelperScript {
    pub const ALL: [HelperScript; 3] =
        [HelperScript::Clipboard, HelperScript::Files, HelperScript::WindowSize];

    pub fn file(self) -> &'static str {
        match self {
            HelperScript::Clipboard => "clipboard.ps1",
            HelperScript::Files => "files.ps1",
            HelperScript::WindowSize => "window-size.ps1",
        }
    }
}

/// Whether an ID of a PCI device is the VM's virtio-serial controller, in its transitional or its
/// modern form, as `serial-controller.cs` and the agent have it.
pub fn is_serial_controller(id: &str) -> bool {
    let id = id.to_ascii_uppercase();
    id.starts_with(r"PCI\VEN_1AF4&DEV_1003&") || id.starts_with(r"PCI\VEN_1AF4&DEV_1043&")
}

/// Whether a process's file name is the session's helper, which runs as a copy named
/// `guesthouse-session-<hash>.exe`.
pub fn is_session_helper(exe: &str) -> bool {
    let exe = exe.to_ascii_lowercase();
    exe.starts_with("guesthouse-session-") && exe.ends_with(".exe")
}

/// Whether a process's file name is Windows PowerShell's, which runs the viewer's helpers.
pub fn is_powershell(exe: &str) -> bool {
    exe.eq_ignore_ascii_case("powershell.exe")
}

/// Which helper a PowerShell command line runs: a script in Guesthouse's folder (or the older
/// gpupv's), named last in its path and followed by a space, a quote or the end. The same test as
/// `Stop-ViewerHelper` in session.ps1.
pub fn helper_script(command_line: &str) -> Option<HelperScript> {
    let line = command_line.to_ascii_lowercase();
    HelperScript::ALL.into_iter().find(|script| {
        [r"\guesthouse\", r"\gpupv\"].iter().any(|folder| {
            let wanted = format!("{folder}{}", script.file());
            line.match_indices(&wanted).any(|(at, _)| {
                let rest = &line[at + wanted.len()..];
                let rest = rest.strip_prefix('"').unwrap_or(rest);
                rest.is_empty() || rest.starts_with(char::is_whitespace)
            })
        })
    })
}

/// Whether a mapped drive's remote name is the host's shared folder: Windows' WebDAV client names it
/// `\\10.0.2.4\DavWWWRoot\KEY`, or with `@PORT` after the address.
pub fn is_shared_folder(remote: &str) -> bool {
    let remote = remote.to_ascii_lowercase();
    let host = format!(r"\\{SHARE_HOST}");
    remote.strip_prefix(&host).is_some_and(|rest| rest.starts_with('\\') || rest.starts_with('@'))
}

/// Whether a device's hardware IDs are Guesthouse's display driver's, as its INF lists them.
pub fn is_guesthouse_display(hardware_ids: &[String]) -> bool {
    hardware_ids.iter().any(|id| {
        id.eq_ignore_ascii_case(r"Root\GuesthouseDisplay") || id.eq_ignore_ascii_case("GuesthouseDisplay")
    })
}

/// UTF-16 up to its first nul, as text.
pub fn wide_text(wide: &[u16]) -> String {
    let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..end])
}

/// A list of strings each ended by a nul, the list by another (REG_MULTI_SZ), as text.
pub fn multi_text(wide: &[u16]) -> Vec<String> {
    let text = String::from_utf16_lossy(wide);
    let mut out = Vec::new();
    for part in text.split('\0') {
        if part.is_empty() {
            break;
        }
        out.push(part.to_owned());
    }
    out
}

/// A device node's status and problem code, as a state.
pub fn device_state(status: u32, problem: u32) -> DeviceState {
    if status & DN_HAS_PROBLEM != 0 {
        if problem == CM_PROB_DISABLED { DeviceState::Disabled } else { DeviceState::Problem(problem) }
    } else if status & DN_STARTED != 0 {
        DeviceState::Working
    } else {
        DeviceState::NotStarted
    }
}

/// A service's current state, as SERVICE_STATUS has it.
pub fn service_state(current: u32) -> Option<ServiceState> {
    match current {
        1 => Some(ServiceState::Stopped),
        2 => Some(ServiceState::Starting),
        3 => Some(ServiceState::Stopping),
        4 => Some(ServiceState::Running),
        // Continuing and pausing both end paused or running; neither is ready.
        5 | 6 => Some(ServiceState::Starting),
        7 => Some(ServiceState::Paused),
        _ => None,
    }
}

/// Windows' name, as `Windows 11 Pro 24H2 (build 26100)`. Windows 11 still calls itself Windows 10 in
/// the registry's ProductName; its build tells them apart.
pub fn system_name(
    product: Option<&str>,
    display_version: Option<&str>,
    build: Option<&str>,
) -> Option<String> {
    let product = product?.trim();
    let number = build.and_then(|build| build.trim().parse::<u32>().ok());
    let mut name = match number {
        Some(number) if number >= 22000 && product.starts_with("Windows 10") => {
            format!("Windows 11{}", &product["Windows 10".len()..])
        }
        _ => product.to_owned(),
    };
    if let Some(version) = display_version.map(str::trim).filter(|v| !v.is_empty()) {
        name.push(' ');
        name.push_str(version);
    }
    if let Some(build) = build.map(str::trim).filter(|b| !b.is_empty()) {
        name.push_str(&format!(" (build {build})"));
    }
    Some(name)
}

#[cfg(test)]
mod tests;
