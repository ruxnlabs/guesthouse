//! An empty event from this process gives an otherwise idle user-mode
//! session a timestamp beyond the run. There is no provider in the driver
//! to enable or reconfigure for this, and no command data on the event.

use super::etw_drain::Stream;
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Diagnostics::Etw::{
    CONTROLTRACE_HANDLE, EVENT_CONTROL_CODE_ENABLE_PROVIDER, EVENT_DESCRIPTOR, EnableTraceEx2, EventRegister,
    EventUnregister, EventWrite, REGHANDLE, TRACE_LEVEL_INFORMATION,
};
use windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY;
use windows_sys::Win32::System::Threading::{
    GetActiveProcessorGroupCount, GetCurrentThread, GetThreadGroupAffinity, SetThreadAffinityMask,
};
use windows_sys::core::GUID;

pub const PROVIDER: GUID = GUID::from_u128(0xF4DE61B7_9BEC_4C32_8CF2_9D1A69363DC5);
pub const ID: u16 = 1;
const LEVEL: u8 = TRACE_LEVEL_INFORMATION as u8;

#[derive(Default)]
pub struct Marker {
    handle: REGHANDLE,
    enabled: u64,
}

impl Marker {
    pub fn new(render: Option<CONTROLTRACE_HANDLE>, gpu: CONTROLTRACE_HANDLE) -> Self {
        let mut provider = Self::default();
        let mut handle = 0;
        // SAFETY: no callbacks and the registration is held until the last writer drops it.
        if unsafe { EventRegister(&PROVIDER, None, std::ptr::null(), &mut handle) } == ERROR_SUCCESS {
            provider.handle = handle;
            if let Some(session) = render {
                provider.enable(session, Stream::Render);
            }
            provider.enable(gpu, Stream::Gpu);
        }
        provider
    }

    fn enable(&mut self, session: CONTROLTRACE_HANDLE, stream: Stream) {
        let bit = stream.keyword();
        // SAFETY: called at hub startup with a live session and no optional filters.
        let error = unsafe {
            EnableTraceEx2(
                session,
                &PROVIDER,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER,
                LEVEL,
                bit,
                0,
                0,
                std::ptr::null(),
            )
        };
        if error == ERROR_SUCCESS {
            self.enabled |= bit;
        }
    }

    pub fn enabled(&self, stream: Stream) -> bool {
        self.enabled & stream.keyword() != 0
    }

    pub fn write(&self, streams: &[Stream], every_cpu: bool) {
        let keyword = streams.iter().fold(0, |bits, s| bits | s.keyword()) & self.enabled;
        if keyword == 0 {
            // Moving this thread also generates later kernel switches.
            if every_cpu && streams.contains(&Stream::Kernel) {
                on_each_cpu(|| {});
            }
            return;
        }
        let event = EVENT_DESCRIPTOR { Id: ID, Level: LEVEL, Keyword: keyword, ..Default::default() };
        let emit = || {
            // SAFETY: the provider remains registered and this event has no payload.
            // A successful write is not an acknowledgment. Only the callback counts.
            unsafe { EventWrite(self.handle, &event, 0, std::ptr::null()) };
        };
        emit();
        if every_cpu {
            on_each_cpu(emit);
        }
    }
}

impl Drop for Marker {
    fn drop(&mut self) {
        if self.handle != 0 {
            // SAFETY: this registration has no callbacks and is unregistered once.
            unsafe { EventUnregister(self.handle) };
        }
    }
}

// One retry also gives idle processors a later buffer for the real-time
// timestamp merge. This is the capture thread, outside all hub locks.
// Never broaden its allowed set or move it across processor groups.
fn on_each_cpu(emit: impl Fn()) {
    let mut group = GROUP_AFFINITY::default();
    // SAFETY: query this thread's pseudo-handle and its writable affinity structure.
    let thread = unsafe { GetCurrentThread() };
    if unsafe { GetActiveProcessorGroupCount() } != 1
        || unsafe { GetThreadGroupAffinity(thread, &mut group) } == 0
        || group.Mask.count_ones() < 2
    {
        return;
    }
    let mut remaining = group.Mask;
    while remaining != 0 {
        let cpu = 1usize << remaining.trailing_zeros();
        remaining &= !cpu;
        // SAFETY: each bit was in this thread's original group mask.
        if unsafe { SetThreadAffinityMask(thread, cpu) } != 0 {
            emit();
        }
    }
    // SAFETY: restore the same thread to its original set of processors.
    unsafe { SetThreadAffinityMask(thread, group.Mask) };
}
