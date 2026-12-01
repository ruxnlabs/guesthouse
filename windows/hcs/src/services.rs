//! Windows' services, only as far as asking whether one is installed and running, and in which
//! process.

use crate::text::wide;
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_HANDLE, SC_MANAGER_CONNECT,
    SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS_PROCESS,
    SERVICE_WIN32_OWN_PROCESS,
};

/// The Host Compute Service, which starts each machine's worker.
pub const HOST_COMPUTE: &str = "vmcompute";

/// How a service stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// No service has this name, as with Hyper-V's `vmms` where Hyper-V isn't installed.
    Missing,
    Stopped,
    Running,
}

/// Whether the service `name` is installed, and running. A service that can't be asked about, as
/// the manager can't be opened, reads as missing.
pub fn standing(name: &str) -> Standing {
    match asked(name, status) {
        None => Standing::Missing,
        Some(Some(status)) if status.dwCurrentState == SERVICE_RUNNING => Standing::Running,
        Some(_) => Standing::Stopped,
    }
}

/// The ID of the process the service `name` runs in, as Windows' service manager tells it: only
/// while the service is running, and only when it has that process to itself.
pub fn process(name: &str) -> Option<u32> {
    let status = asked(name, status)??;
    let own = status.dwServiceType & SERVICE_WIN32_OWN_PROCESS != 0;
    (status.dwCurrentState == SERVICE_RUNNING && own && status.dwProcessId != 0).then_some(status.dwProcessId)
}

/// What `ask` learns of the service `name`, opened for asking about its status: `None` when no
/// service has this name, or the manager can't be opened.
fn asked<T>(name: &str, ask: impl FnOnce(SC_HANDLE) -> T) -> Option<T> {
    // SAFETY: the null names are the local machine and the default database.
    let manager = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
    if manager.is_null() {
        return None;
    }
    let name = wide(name);
    // SAFETY: the manager is open and the name ends in a zero.
    let service = unsafe { OpenServiceW(manager, name.as_ptr(), SERVICE_QUERY_STATUS) };
    let answer = (!service.is_null()).then(|| {
        let answer = ask(service);
        // SAFETY: the handle came from OpenServiceW and isn't used after this.
        unsafe { CloseServiceHandle(service) };
        answer
    });
    // SAFETY: the handle came from OpenSCManagerW and isn't used after this.
    unsafe { CloseServiceHandle(manager) };
    answer
}

/// The status of `service`, which is open for asking about it, with the process it runs in.
fn status(service: SC_HANDLE) -> Option<SERVICE_STATUS_PROCESS> {
    // SAFETY: a zeroed status is a valid one to fill.
    let mut status: SERVICE_STATUS_PROCESS = unsafe { std::mem::zeroed() };
    let mut needed = 0u32;
    // SAFETY: the service is open, and `status` is a place of the size said for its status.
    let asked = unsafe {
        QueryServiceStatusEx(
            service,
            SC_STATUS_PROCESS_INFO,
            std::ptr::from_mut(&mut status).cast(),
            size_of::<SERVICE_STATUS_PROCESS>() as u32,
            &mut needed,
        )
    };
    (asked != 0).then_some(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_nobody_installed_runs_in_no_process() {
        assert_eq!(standing("guesthouse-no-such-service"), Standing::Missing);
        assert_eq!(process("guesthouse-no-such-service"), None);
    }

    /// Remote Procedure Call is on every Windows, running in a process it shares.
    #[test]
    fn a_service_sharing_its_process_is_named_no_process() {
        assert_eq!(standing("RpcSs"), Standing::Running);
        assert_eq!(process("RpcSs"), None);
    }
}
