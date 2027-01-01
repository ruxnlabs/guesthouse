//! Starting and stopping the kernel, graphics and user-mode driver sessions.

use super::etw_kosm::{GUID_RUXNWDDM_KOSM, KOSM_ETW_KEYWORD_REGION};
use super::etw_parse::{
    SessionBuffers, WIN_ERROR_CANCELLED, WIN_ERROR_NOT_SUPPORTED, WIN_ERROR_SUCCESS,
    WIN_EVENT_TRACE_FLAG_CSWITCH, WIN_EVENT_TRACE_FLAG_IMAGE_LOAD, WIN_EVENT_TRACE_FLAG_PROFILE,
    WIN_EVENT_TRACE_FLAG_THREAD, shutting_down_error, start_kernel_with_profile_fallback,
    trace_stack_tracing_note,
};
use crate::broker::windows::sys::{Owned, wide};
use std::io;
use std::num::NonZero;
use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_CANCELLED, ERROR_NOT_SUPPORTED, ERROR_SUCCESS, FALSE, HANDLE, LUID,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows_sys::Win32::System::Diagnostics::Etw::{
    CLASSIC_EVENT_ID, CONTROLTRACE_HANDLE, ControlTraceW, ENABLE_TRACE_PARAMETERS,
    ENABLE_TRACE_PARAMETERS_VERSION_2, EVENT_CONTROL_CODE_ENABLE_PROVIDER, EVENT_ENABLE_PROPERTY_STACK_TRACE,
    EVENT_FILTER_DESCRIPTOR, EVENT_FILTER_TYPE_PID, EVENT_TRACE_CONTROL_FLUSH, EVENT_TRACE_CONTROL_QUERY,
    EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_FLAG_CSWITCH, EVENT_TRACE_FLAG_IMAGE_LOAD,
    EVENT_TRACE_FLAG_PROFILE, EVENT_TRACE_FLAG_THREAD, EVENT_TRACE_PROPERTIES, EVENT_TRACE_REAL_TIME_MODE,
    EVENT_TRACE_SYSTEM_LOGGER_MODE, EnableTraceEx2, StartTraceW, TRACE_LEVEL_INFORMATION,
    TraceSetInformation, TraceStackTracingInfo, WNODE_FLAG_TRACED_GUID,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::core::GUID;

pub const KERNEL_SESSION_NAME: &str = "GuesthouseLensKernel";
pub const GPU_SESSION_NAME: &str = "GuesthouseLensGpu";
pub const RENDER_SESSION_NAME: &str = "GuesthouseLensRender";
/// The most processes Windows filters a provider's events for.
pub const MAX_PIDS_FILTER: usize = 8;

// Explicit Win11 26100 provider keyword bitmasks (verified via wevtutil).
const DXGI_KEYWORDS_PRESENT: u64 = 0x0000_0000_0000_0002; // Events (Present 42/43; 0x1 is Objects)
const DXGKRNL_KEYWORDS_PRESENT_ALLOC: u64 = 0x0000_0000_0800_00C0; // Resource 0x40 | Memory 0x80 | Present 0x8000000

// Microsoft-Windows-DXGI {CA11C036-0102-4A2D-A6AD-F03CFED5D3C9}
pub const GUID_DXGI: GUID = GUID::from_u128(0xCA11C036_0102_4A2D_A6AD_F03CFED5D3C9);
// Microsoft-Windows-DxgKrnl {802EC45A-1E99-4B83-9920-87C98277BA9D}
pub const GUID_DXGKRNL: GUID = GUID::from_u128(0x802EC45A_1E99_4B83_9920_87C98277BA9D);
// Kernel PerfInfo {CE1DBFB4-137E-4DA6-87B0-3F59AA102CBC}
pub const GUID_PERFINFO: GUID = GUID::from_u128(0xCE1DBFB4_137E_4DA6_87B0_3F59AA102CBC);
// Kernel Thread {3D6FA8D1-FE05-11D0-9DDA-00C04FD7BA7C}
pub const GUID_THREAD: GUID = GUID::from_u128(0x3D6FA8D1_FE05_11D0_9DDA_00C04FD7BA7C);
const _: () = {
    assert!(WIN_ERROR_SUCCESS == ERROR_SUCCESS);
    assert!(WIN_ERROR_NOT_SUPPORTED == ERROR_NOT_SUPPORTED as i32);
    assert!(WIN_ERROR_CANCELLED == ERROR_CANCELLED);
    assert!(WIN_EVENT_TRACE_FLAG_THREAD == EVENT_TRACE_FLAG_THREAD);
    assert!(WIN_EVENT_TRACE_FLAG_IMAGE_LOAD == EVENT_TRACE_FLAG_IMAGE_LOAD);
    assert!(WIN_EVENT_TRACE_FLAG_CSWITCH == EVENT_TRACE_FLAG_CSWITCH);
    assert!(WIN_EVENT_TRACE_FLAG_PROFILE == EVENT_TRACE_FLAG_PROFILE);
};

/// A started kernel ETW session and whether CPU sample profiling (`EVENT_TRACE_FLAG_PROFILE`) is active.
pub struct KernelSession {
    pub handle: CONTROLTRACE_HANDLE,
    pub cpu_profiling: bool,
    pub stack_tracing_note: Option<String>,
}

/// Starts the kernel's session, with the stack of each sample and each switch of threads. Falls back to
/// running without `EVENT_TRACE_FLAG_PROFILE` when Windows reports `ERROR_NOT_SUPPORTED` (missing vPMU),
/// unless `is_shutting_down()` reports that agent shutdown has begun.
pub fn start_kernel_session(is_shutting_down: impl Fn() -> bool) -> io::Result<KernelSession> {
    if is_shutting_down() {
        return Err(shutting_down_error());
    }
    enable_system_profile_privilege();
    let base_flags = EVENT_TRACE_FLAG_CSWITCH | EVENT_TRACE_FLAG_IMAGE_LOAD | EVENT_TRACE_FLAG_THREAD;
    let full_flags = EVENT_TRACE_FLAG_PROFILE | base_flags;
    let mode = EVENT_TRACE_SYSTEM_LOGGER_MODE | EVENT_TRACE_REAL_TIME_MODE;
    let buffers = SessionBuffers::kernel(std::thread::available_parallelism().map_or(1, NonZero::get));
    let (handle, cpu_profiling) =
        start_kernel_with_profile_fallback(full_flags, base_flags, &is_shutting_down, |flags| {
            start_session(KERNEL_SESSION_NAME, mode, flags, buffers, &is_shutting_down)
        })?;
    if is_shutting_down() {
        let _ = stop_session(KERNEL_SESSION_NAME, handle);
        return Err(shutting_down_error());
    }
    // SampleProfile is opcode 46 and CSwitch opcode 36.
    let stack_ids: &[CLASSIC_EVENT_ID] = if cpu_profiling {
        &[
            CLASSIC_EVENT_ID { EventGuid: GUID_PERFINFO, Type: 46, Reserved: [0; 7] },
            CLASSIC_EVENT_ID { EventGuid: GUID_THREAD, Type: 36, Reserved: [0; 7] },
        ]
    } else {
        &[CLASSIC_EVENT_ID { EventGuid: GUID_THREAD, Type: 36, Reserved: [0; 7] }]
    };
    // SAFETY: the slice is as long as is said and outlives the call.
    let stack_err = unsafe {
        TraceSetInformation(
            handle,
            TraceStackTracingInfo,
            stack_ids.as_ptr().cast(),
            size_of_val(stack_ids) as u32,
        )
    };
    Ok(KernelSession { handle, cpu_profiling, stack_tracing_note: trace_stack_tracing_note(stack_err) })
}

/// Starts the graphics' session, which says nothing before it has a process to say it of.
pub fn start_gpu_session(is_shutting_down: impl Fn() -> bool) -> io::Result<CONTROLTRACE_HANDLE> {
    start_session(GPU_SESSION_NAME, EVENT_TRACE_REAL_TIME_MODE, 0, SessionBuffers::GPU, &is_shutting_down)
}

/// Enables the `Guesthouse.Ruxnwddm.Kosm` kernel TraceLogging provider on the GPU session with
/// `EVENT_ENABLE_PROPERTY_STACK_TRACE` and no `EVENT_FILTER_TYPE_PID` scope filter.
///
/// Microsoft documents `EVENT_FILTER_TYPE_PID` for providers in user mode, and a region can be freed
/// outside of its process (stop, D3). The consumer filters instead, by the owner's PID in the payload.
/// `EnableTraceEx2` succeeds (`ERROR_SUCCESS`) even when `ruxnwddm.sys` is not installed.
pub fn enable_kosm_provider(gpu_handle: CONTROLTRACE_HANDLE) -> Result<(), String> {
    let params = ENABLE_TRACE_PARAMETERS {
        Version: ENABLE_TRACE_PARAMETERS_VERSION_2,
        EnableProperty: EVENT_ENABLE_PROPERTY_STACK_TRACE,
        ControlFlags: 0,
        SourceId: GUID::from_u128(0),
        EnableFilterDesc: std::ptr::null_mut(),
        FilterDescCount: 0,
    };
    // SAFETY: `params` and `GUID_RUXNWDDM_KOSM` remain valid across `EnableTraceEx2`.
    let err = unsafe {
        EnableTraceEx2(
            gpu_handle,
            &GUID_RUXNWDDM_KOSM,
            EVENT_CONTROL_CODE_ENABLE_PROVIDER,
            TRACE_LEVEL_INFORMATION as u8,
            KOSM_ETW_KEYWORD_REGION,
            0,
            0,
            &params,
        )
    };
    if err == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(format!("RuxnwddmKosm: {}", io::Error::from_raw_os_error(err as i32)))
    }
}

/// This provider sees other processes. Isolate its traffic from DXGI and
/// DxgKrnl. Let each CPU write independently and join reads by commit.
pub fn start_render_session(is_shutting_down: impl Fn() -> bool) -> io::Result<CONTROLTRACE_HANDLE> {
    let buffers = SessionBuffers { size_kb: 64, at_least: 4, at_most: 16, flush_secs: 1 };
    start_session(RENDER_SESSION_NAME, EVENT_TRACE_REAL_TIME_MODE, 0, buffers, &is_shutting_down)
}

/// Enable before the command starts. Even a process over before the first
/// poll can have failed to create a device. Filter by owner in the consumer.
/// In deep mode FrameRead also comes from other processes, including dwm.exe.
pub fn enable_render_provider(render_handle: CONTROLTRACE_HANDLE, deep: bool) -> bool {
    let keywords = if deep { 3 } else { 1 };
    // SAFETY: the provider GUID is constant, and no filters or stack are requested.
    unsafe {
        EnableTraceEx2(
            render_handle,
            &super::etw_render::GUID_RUXNUMD_LENS,
            EVENT_CONTROL_CODE_ENABLE_PROVIDER,
            TRACE_LEVEL_INFORMATION as u8,
            keywords,
            0,
            0,
            std::ptr::null(),
        ) == ERROR_SUCCESS
    }
}

/// Defers `EnableTraceEx2` on the GPU session until at least one target PID is present, and
/// enables only DXGI/DxgKrnl Present & Allocation keyword bitmasks (never `u64::MAX`).
pub fn refresh_gpu_pid_filter(gpu_handle: CONTROLTRACE_HANDLE, pids: &[u32]) -> Result<(), String> {
    if pids.is_empty() {
        return Ok(());
    }
    let mut filter_desc = EVENT_FILTER_DESCRIPTOR {
        Ptr: pids.as_ptr() as u64,
        Size: size_of_val(pids) as u32,
        Type: EVENT_FILTER_TYPE_PID,
    };
    let params = ENABLE_TRACE_PARAMETERS {
        Version: ENABLE_TRACE_PARAMETERS_VERSION_2,
        EnableProperty: EVENT_ENABLE_PROPERTY_STACK_TRACE,
        ControlFlags: 0,
        SourceId: GUID::from_u128(0),
        EnableFilterDesc: &mut filter_desc,
        FilterDescCount: 1,
    };
    let mut errors = Vec::new();
    for (name, provider, keywords) in [
        ("DXGI", &GUID_DXGI, DXGI_KEYWORDS_PRESENT),
        ("DxgKrnl", &GUID_DXGKRNL, DXGKRNL_KEYWORDS_PRESENT_ALLOC),
    ] {
        // SAFETY: `params` and `filter_desc` (and `pids`) remain valid across `EnableTraceEx2`.
        let err = unsafe {
            EnableTraceEx2(
                gpu_handle,
                provider,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER,
                TRACE_LEVEL_INFORMATION as u8,
                keywords,
                0,
                0,
                &params,
            )
        };
        if err != ERROR_SUCCESS {
            errors.push(format!("{name}: {}", io::Error::from_raw_os_error(err as i32)));
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
}

fn start_session(
    name: &str,
    log_mode: u32,
    enable_flags: u32,
    buffers: SessionBuffers,
    is_shutting_down: &impl Fn() -> bool,
) -> io::Result<CONTROLTRACE_HANDLE> {
    if is_shutting_down() {
        return Err(shutting_down_error());
    }
    let name_w = wide(name);
    let mut buf = props_buffer(&name_w, log_mode, enable_flags, Some(buffers));
    let mut handle = CONTROLTRACE_HANDLE { Value: 0 };
    // SAFETY: `buf` holds a properly sized `EVENT_TRACE_PROPERTIES`; `name_w` is NUL-terminated.
    let mut err = unsafe {
        StartTraceW(&mut handle, name_w.as_ptr(), buf.as_mut_ptr().cast::<EVENT_TRACE_PROPERTIES>())
    };
    if err == ERROR_ALREADY_EXISTS {
        if is_shutting_down() {
            return Err(shutting_down_error());
        }
        stop_leftover(name);
        if is_shutting_down() {
            return Err(shutting_down_error());
        }
        buf = props_buffer(&name_w, log_mode, enable_flags, Some(buffers));
        // SAFETY: as above.
        err = unsafe {
            StartTraceW(&mut handle, name_w.as_ptr(), buf.as_mut_ptr().cast::<EVENT_TRACE_PROPERTIES>())
        };
    }
    if err != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(err as i32));
    }
    Ok(handle)
}

/// What Windows is told of a session to start, or has room to answer in for one that runs, which needs no
/// `buffers`.
fn props_buffer(
    name_w: &[u16],
    log_mode: u32,
    enable_flags: u32,
    buffers: Option<SessionBuffers>,
) -> Vec<u64> {
    let props_size = size_of::<EVENT_TRACE_PROPERTIES>();
    let name_bytes = size_of_val(name_w);
    let total_bytes = props_size + name_bytes;
    let words = total_bytes.div_ceil(size_of::<u64>());
    let mut buf = vec![0u64; words];
    // SAFETY: `buf` is 8-byte aligned (matching `EVENT_TRACE_PROPERTIES`), zero-initialized,
    // and covers `total_bytes = props_size + name_bytes`.
    unsafe {
        let base = buf.as_mut_ptr().cast::<u8>();
        let props = base.cast::<EVENT_TRACE_PROPERTIES>();
        (*props).Wnode.BufferSize = total_bytes as u32;
        (*props).Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        // ClientContext = 1 selects QPC timestamps on all sessions for exact correlation.
        (*props).Wnode.ClientContext = 1;
        if let Some(buffers) = buffers {
            (*props).BufferSize = buffers.size_kb;
            (*props).MinimumBuffers = buffers.at_least;
            (*props).MaximumBuffers = buffers.at_most;
            (*props).FlushTimer = buffers.flush_secs;
        }
        (*props).LogFileMode = log_mode;
        (*props).EnableFlags = enable_flags;
        (*props).LoggerNameOffset = props_size as u32;
        if name_bytes > 0 {
            std::ptr::copy_nonoverlapping(name_w.as_ptr().cast::<u8>(), base.add(props_size), name_bytes);
        }
    }
    buf
}

fn enable_system_profile_privilege() {
    let mut raw_token: HANDLE = std::ptr::null_mut();
    // SAFETY: opens the current SYSTEM process token to enable `SeSystemProfilePrivilege`.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut raw_token) }
        == FALSE
    {
        return;
    }
    let Ok(token) = Owned::new(raw_token) else { return };
    let priv_name = wide("SeSystemProfilePrivilege");
    let mut luid = LUID::default();
    // SAFETY: `priv_name` is NUL-terminated UTF-16 and `luid` is writable.
    if unsafe { LookupPrivilegeValueW(std::ptr::null(), priv_name.as_ptr(), &mut luid) } == FALSE {
        return;
    }
    let tp = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
    };
    // SAFETY: `token` is open and `tp` is a valid `TOKEN_PRIVILEGES` struct.
    unsafe {
        let _ = AdjustTokenPrivileges(
            token.raw(),
            FALSE,
            &tp,
            size_of::<TOKEN_PRIVILEGES>() as u32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
    }
}

/// Goes by the session's handle alone. With a name Windows would take whichever session has that now, and
/// that can be another agent's.
fn control_session(name: &str, handle: CONTROLTRACE_HANDLE, code: u32) -> Result<Counts, u32> {
    let mut buf = props_buffer(&wide(name), 0, 0, None);
    let props = buf.as_mut_ptr().cast::<EVENT_TRACE_PROPERTIES>();
    // SAFETY: `buf` is 8-byte aligned and sized for `EVENT_TRACE_PROPERTIES` + trailing name.
    let err = unsafe { ControlTraceW(handle, std::ptr::null(), props, code) };
    if err != ERROR_SUCCESS {
        return Err(err);
    }
    // SAFETY: `ControlTraceW` populated `EVENT_TRACE_PROPERTIES`.
    let props = unsafe { &*buf.as_ptr().cast::<EVENT_TRACE_PROPERTIES>() };
    Ok(Counts {
        lost: (props.EventsLost, props.LogBuffersLost.saturating_add(props.RealTimeBuffersLost)),
        written: props.BuffersWritten,
    })
}

pub struct Counts {
    pub lost: (u32, u32),
    pub written: u32,
}

pub fn flush_session(name: &str, session: CONTROLTRACE_HANDLE) -> Result<Counts, u32> {
    control_session(name, session, EVENT_TRACE_CONTROL_FLUSH)?;
    // Snapshot the controller's counters after the flush. A busy session
    // may already have written another buffer by then.
    control_session(name, session, EVENT_TRACE_CONTROL_QUERY)
}

/// How many events and buffers the session lost so far, or the raw Win32 error from `ControlTraceW`.
pub fn lost_by(name: &str, session: CONTROLTRACE_HANDLE) -> Result<(u32, u32), u32> {
    control_session(name, session, EVENT_TRACE_CONTROL_QUERY).map(|c| c.lost)
}

/// Stops the session, and says what it lost in all, or the raw Win32 error from `ControlTraceW`.
pub fn stop_session(name: &str, session: CONTROLTRACE_HANDLE) -> Result<(u32, u32), u32> {
    control_session(name, session, EVENT_TRACE_CONTROL_STOP).map(|c| c.lost)
}

/// Stops the session of this name that an agent left behind, if there is one.
pub fn stop_leftover(name: &str) {
    let name_w = wide(name);
    let mut buf = props_buffer(&name_w, 0, 0, None);
    let props = buf.as_mut_ptr().cast::<EVENT_TRACE_PROPERTIES>();
    let none = CONTROLTRACE_HANDLE { Value: 0 };
    // SAFETY: the name ends with a nul, and `buf` is aligned and has room for the structure and a name.
    unsafe { ControlTraceW(none, name_w.as_ptr(), props, EVENT_TRACE_CONTROL_STOP) };
}
