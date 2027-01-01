//! Taking Windows' events as they come. Each run gets those of its own processes.

use super::ask::MAX_MODULES;
use super::correlate::{MAX_RAW_SAMPLES, RawCapture, RawModule};
use super::etw_drain::Progress;
use super::etw_kosm::{GUID_RUXNWDDM_KOSM, handle_kosm_region_event};
use super::etw_parse::{
    MAX_STACK_FRAMES, RawVramEvent, USER_MODE_ADDR_LIMIT, classify_process_trace_exit, parse_cswitch_payload,
    parse_extended_stack64_bytes, parse_image_load_64, parse_sample_profile_64, parse_stackwalk_64,
    parse_thread_lifecycle, resolve_sample_profile_pid, stackwalk_ids,
};
use super::etw_session::{GUID_DXGI, GUID_DXGKRNL, GUID_PERFINFO, GUID_THREAD};
use super::etw_tdh::decode_dxgkrnl_alloc;
use crate::broker::windows::sys::wide;
use crate::exec::control::lock;
use guesthouse_lens_capture::{FoldEvent, Leaves};
use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::thread::{self, JoinHandle};
use windows_sys::Win32::System::Diagnostics::Etw::{
    CloseTrace, EVENT_HEADER_EXT_TYPE_STACK_TRACE64, EVENT_RECORD, EVENT_TRACE_LOGFILEW, OpenTraceW,
    PROCESS_TRACE_MODE_EVENT_RECORD, PROCESS_TRACE_MODE_RAW_TIMESTAMP, PROCESS_TRACE_MODE_REAL_TIME,
    PROCESSTRACE_HANDLE, ProcessTrace,
};
use windows_sys::core::GUID;

pub const MAX_TID_MAP: usize = 16_384;

// Kernel ImageLoad {2CB15D1D-5FC1-11D2-ABE1-00A0C911F518}
const GUID_IMAGE: GUID = GUID::from_u128(0x2CB15D1D_5FC1_11D2_ABE1_00A0C911F518);
// Kernel StackWalk {DEF2FE46-7BD6-4B80-BD94-F57FE20D0CE3}
const GUID_STACKWALK: GUID = GUID::from_u128(0xDEF2FE46_7BD6_4B80_BD94_F57FE20D0CE3);

/// What is kept for one run.
#[derive(Default)]
pub struct Subscriber {
    pub track_vram: bool,
    pub deep: bool,
    pub raw: Arc<Mutex<RawCapture>>,
    /// The processes that run now, the one that was seen last at the end.
    pub alive: Vec<u32>,
    /// Only a PID in an earlier snapshot can be retired by the next snapshot.
    pub polled: HashSet<u32>,
    /// Which processes' modules were asked for already.
    pub has_modules_of: HashSet<u32>,
    /// The threads of the run's processes, and which process each is of.
    pub tid_to_pid: Mutex<HashMap<u32, u32>>,
    pub live_vram_handles: Mutex<HashSet<u64>>,
    pub live_kosm_handles: Mutex<HashSet<u64>>,
}

impl Subscriber {
    pub fn add_thread(&self, tid: u32, pid: u32) {
        let mut threads = lock(&self.tid_to_pid);
        if threads.len() < MAX_TID_MAP {
            threads.insert(tid, pid);
        }
    }

    /// Notes that a thread of this process is over. Whether it was one of the run's. Another processor's events
    /// of it may come up to a second later, so it stays known until its number is given out again, or there are
    /// too many.
    fn thread_ends(&self, tid: u32, pid: u32) -> bool {
        let mut threads = lock(&self.tid_to_pid);
        let is_known = threads.get(&tid) == Some(&pid);
        if is_known && threads.len() > MAX_TID_MAP / 2 {
            threads.remove(&tid);
        }
        is_known
    }
}

fn stops(tid: u32, leaves: Leaves) -> FoldEvent {
    FoldEvent::Switch { old: Some((tid, leaves)), new: None }
}

fn count_drop(raw: &mut RawCapture) {
    raw.drops.raw_cap_drops = raw.drops.raw_cap_drops.saturating_add(1);
}

/// The runs there are, by their names, together with any consumer-level faults observed on the hub.
#[derive(Default)]
pub struct SubscriberState {
    pub runs: HashMap<String, Subscriber>,
    pub faults: Vec<String>,
    pub render_error: Option<String>,
}

impl SubscriberState {
    /// Records a hub-wide ETW consumer failure and marks every active capture blind.
    pub fn record_fault(&mut self, note: &str) {
        if !self.faults.iter().any(|existing| existing == note) {
            self.faults.push(note.to_owned());
        }
        for run in self.runs.values() {
            lock(&run.raw).record_etw_fault(note);
        }
    }
}

/// The runs there are, by their names. All consumer threads take a shared read lock on it.
pub type Subscribers = RwLock<SubscriberState>;

/// As [`lock`], it stays good after a panic.
pub fn read(subscribers: &Subscribers) -> RwLockReadGuard<'_, SubscriberState> {
    subscribers.read().unwrap_or_else(PoisonError::into_inner)
}

pub fn write(subscribers: &Subscribers) -> RwLockWriteGuard<'_, SubscriberState> {
    subscribers.write().unwrap_or_else(PoisonError::into_inner)
}

#[inline]
fn guid_eq(a: GUID, b: GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

pub struct Consumer {
    pub handle: PROCESSTRACE_HANDLE,
    pub progress: Arc<Progress>,
}

struct Context {
    subscribers: Arc<Subscribers>,
    progress: Arc<Progress>,
}

pub fn spawn_consumer(
    session_name: &str,
    subscribers: Arc<Subscribers>,
    stopping: Arc<AtomicBool>,
) -> io::Result<(Consumer, JoinHandle<()>)> {
    let mut name_w = wide(session_name);
    let progress = Arc::<Progress>::default();
    let context = Arc::new(Context { subscribers, progress: progress.clone() });
    let mut logfile: EVENT_TRACE_LOGFILEW = unsafe { std::mem::zeroed() };
    logfile.LoggerName = name_w.as_mut_ptr();
    logfile.Anonymous1.ProcessTraceMode =
        PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD | PROCESS_TRACE_MODE_RAW_TIMESTAMP;
    logfile.Anonymous2.EventRecordCallback = Some(on_event_record);
    logfile.BufferCallback = Some(on_buffer);
    logfile.Context = Arc::as_ptr(&context).cast_mut().cast();

    // SAFETY: `logfile` points to live `name_w` and callback for `OpenTraceW`.
    let consumer = unsafe { OpenTraceW(&mut logfile) };
    if consumer.Value == u64::MAX {
        return Err(io::Error::last_os_error());
    }
    let session = session_name.to_owned();
    let thread = match thread::Builder::new().name(format!("lens-etw-{session_name}")).spawn(move || {
        let handle = consumer;
        // SAFETY: the context stays alive on this thread until ProcessTrace
        // returns and both callbacks have stopped.
        let err = unsafe { ProcessTrace(&handle, 1, std::ptr::null(), std::ptr::null()) };
        context.progress.ended();
        if let Some(note) = classify_process_trace_exit(&session, err, stopping.load(Ordering::SeqCst)) {
            let mut state = write(&context.subscribers);
            if session == super::etw_session::RENDER_SESSION_NAME {
                for run in state.runs.values() {
                    lock(&run.raw).record_etw_note(&note);
                }
                state.render_error = Some(note);
            } else {
                state.record_fault(&note);
            }
        }
    }) {
        Ok(thread) => thread,
        Err(err) => {
            // SAFETY: the handle was opened here. ProcessTrace never ran.
            unsafe { CloseTrace(consumer) };
            return Err(err);
        }
    };
    Ok((Consumer { handle: consumer, progress }, thread))
}

// ETW calls this only after delivering all the events in a buffer.
unsafe extern "system" fn on_buffer(logfile: *mut EVENT_TRACE_LOGFILEW) -> u32 {
    // SAFETY: ProcessTrace supplies the logfile and our context for this callback.
    if let Some(log) = unsafe { logfile.as_ref() }
        && let Some(ctx) = unsafe { log.Context.cast::<Context>().as_ref() }
    {
        ctx.progress.delivered(log.BuffersRead);
    }
    1 // continue processing
}

unsafe extern "system" fn on_event_record(record: *mut EVENT_RECORD) {
    if record.is_null() {
        return;
    }
    // SAFETY: ETW guarantees `record` and its context pointer are valid for the callback.
    let rec = unsafe { &*record };
    if rec.UserContext.is_null() {
        return;
    }
    // SAFETY: the consumer thread holds the context until ProcessTrace returns.
    let ctx = unsafe { &*rec.UserContext.cast::<Context>() };
    let state = read(&ctx.subscribers);
    if state.runs.is_empty() {
        return;
    }
    let runs = &state.runs;

    let hdr = &rec.EventHeader;
    let qpc = hdr.TimeStamp.max(0) as u64;
    let pid = hdr.ProcessId;
    let tid = hdr.ThreadId;
    let provider = hdr.ProviderId;
    let opcode = hdr.EventDescriptor.Opcode;
    let event_id = hdr.EventDescriptor.Id;
    let version = hdr.EventDescriptor.Version;
    let user_data = if !rec.UserData.is_null() && rec.UserDataLength > 0 {
        // SAFETY: ETW guarantees `UserData` points to `UserDataLength` readable bytes.
        unsafe { std::slice::from_raw_parts(rec.UserData.cast::<u8>(), usize::from(rec.UserDataLength)) }
    } else {
        &[]
    };

    if guid_eq(provider, GUID_IMAGE) && matches!(opcode, 10 | 3 | 4) {
        if let Some(img) = parse_image_load_64(user_data) {
            for sub in runs.values() {
                let mut raw = lock(&sub.raw);
                if raw.owns(img.pid, qpc) || img.pid == 0 {
                    if raw.modules.len() < MAX_MODULES {
                        raw.modules.push(RawModule {
                            pid: img.pid,
                            base: img.image_base,
                            size: img.image_size,
                            path: img.file_name.clone(),
                        });
                    } else {
                        count_drop(&mut raw);
                    }
                }
            }
        }
        return;
    }

    if guid_eq(provider, GUID_STACKWALK) {
        let Some((s_pid, s_tid)) = stackwalk_ids(user_data) else { return };
        for sub in runs.values() {
            let mut raw = lock(&sub.raw);
            if !raw.owns(s_pid, qpc) {
                continue;
            }
            if s_tid != 0 {
                sub.add_thread(s_tid, s_pid);
            }
            // The kernel's part of a stack comes by itself, and nothing is left of it here.
            if let Some((of, _, tid, addrs)) = parse_stackwalk_64(user_data)
                && !addrs.is_empty()
            {
                raw.fold(s_pid, qpc, FoldEvent::Stack { tid, of, addrs });
            }
        }
        return;
    }

    if guid_eq(provider, GUID_PERFINFO) && opcode == 46 {
        let (ip, s_tid) = match parse_sample_profile_64(user_data) {
            Some((parsed_ip, parsed_tid)) => {
                let resolved_tid = if parsed_tid != 0 && parsed_tid != u32::MAX { parsed_tid } else { tid };
                (parsed_ip, resolved_tid)
            }
            None => (0, tid),
        };
        for sub in runs.values() {
            let mut raw = lock(&sub.raw);
            let real_pid = resolve_sample_profile_pid(pid, s_tid, &raw.pids, &lock(&sub.tid_to_pid));
            if let Some(real_pid) = real_pid.filter(|&pid| raw.owns(pid, qpc)) {
                if s_tid != 0 && s_tid != u32::MAX {
                    sub.add_thread(s_tid, real_pid);
                }
                let mut addrs = extract_extended_stack64(rec);
                let is_whole = !addrs.is_empty();
                if !is_whole && ip != 0 && ip < USER_MODE_ADDR_LIMIT {
                    addrs.push(ip);
                }
                raw.fold(real_pid, qpc, FoldEvent::Sample { tid: s_tid, addrs, is_whole });
            }
        }
        return;
    }

    if guid_eq(provider, GUID_THREAD) && matches!(opcode, 1 | 3) {
        if let Some(th) = parse_thread_lifecycle(user_data) {
            for sub in runs.values() {
                let mut raw = lock(&sub.raw);
                if opcode == 1
                    && let Some(old_pid) = lock(&sub.tid_to_pid).remove(&th.tid)
                {
                    // The number was another thread's of the run.
                    raw.fold(old_pid, qpc, stops(th.tid, Leaves::Gone));
                }
                if raw.owns(th.pid, qpc) {
                    sub.add_thread(th.tid, th.pid);
                }
            }
        }
        return;
    }

    if guid_eq(provider, GUID_THREAD) && opcode == 2 {
        if let Some(th) = parse_thread_lifecycle(user_data) {
            for sub in runs.values() {
                let mut raw = lock(&sub.raw);
                if sub.thread_ends(th.tid, th.pid) && raw.owns(th.pid, qpc) {
                    raw.fold(th.pid, qpc, stops(th.tid, Leaves::Ends));
                }
            }
        }
        return;
    }

    if guid_eq(provider, GUID_THREAD) && opcode == 36 {
        if let Some(cs) = parse_cswitch_payload(user_data) {
            for sub in runs.values() {
                let (old_pid, new_pid) = {
                    let threads = lock(&sub.tid_to_pid);
                    let pid_of = |tid| threads.get(tid).copied().unwrap_or(0);
                    (pid_of(&cs.old_tid), pid_of(&cs.new_tid))
                };
                // Most are between threads of other programs.
                if old_pid == 0 && new_pid == 0 {
                    continue;
                }
                let mut raw = lock(&sub.raw);
                if raw.owns(old_pid, qpc) {
                    raw.fold(old_pid, qpc, stops(cs.old_tid, cs.old_leaves));
                }
                if raw.owns(new_pid, qpc) {
                    raw.fold(new_pid, qpc, FoldEvent::Switch { old: None, new: Some(cs.new_tid) });
                }
            }
        }
        return;
    }

    if guid_eq(provider, GUID_DXGI) && matches!(event_id, 42 | 43) {
        for sub in runs.values() {
            let mut raw = lock(&sub.raw);
            if !raw.owns(pid, qpc) {
                continue;
            }
            if event_id == 42 {
                sub.add_thread(tid, pid);
                raw.fold(pid, qpc, FoldEvent::Present);
                if sub.deep {
                    raw.ways.start(pid, tid, qpc);
                }
            } else {
                raw.faults.present_stop(pid, qpc, user_data);
                if sub.deep {
                    raw.ways.stop(pid, tid, qpc);
                }
            }
        }
        return;
    }

    if guid_eq(provider, super::etw_render::GUID_RUXNUMD_LENS) {
        for sub in runs.values() {
            let mut raw = lock(&sub.raw);
            if opcode == super::etw_render::FRAME_READ && sub.deep && qpc > raw.started {
                raw.ways.read(pid, qpc, user_data);
            } else if opcode == super::etw_render::FAULT {
                raw.driver_fault(pid, qpc, user_data);
            } else if opcode == super::etw_render::FRAME_COMMIT && sub.deep && raw.owns(pid, qpc) {
                raw.ways.commit(pid, tid, qpc, user_data);
            }
        }
        return;
    }

    if guid_eq(provider, GUID_DXGKRNL)
        && let Some(alloc) = decode_dxgkrnl_alloc(rec, event_id, version, user_data)
    {
        let addrs = if alloc.is_create { extract_extended_stack64(rec) } else { Vec::new() };
        for sub in runs.values() {
            if !sub.track_vram {
                continue;
            }
            let mut raw = lock(&sub.raw);
            let pid_matches = raw.owns(pid, qpc);
            let accept = if alloc.is_create {
                pid_matches
            } else {
                pid_matches || pid == 4 || pid == 0 || lock(&sub.live_vram_handles).contains(&alloc.handle)
            };
            if accept {
                if pid_matches {
                    sub.add_thread(tid, pid);
                }
                if alloc.is_create {
                    let mut handles = lock(&sub.live_vram_handles);
                    if handles.len() < MAX_RAW_SAMPLES {
                        handles.insert(alloc.handle);
                    }
                }
                if raw.vram_events.len() < MAX_RAW_SAMPLES {
                    raw.vram_events.push(RawVramEvent {
                        qpc,
                        pid,
                        kind: alloc.kind,
                        event_id: alloc.event_id,
                        handle: alloc.handle,
                        bytes: alloc.bytes,
                        is_create: alloc.is_create,
                        addrs: addrs.clone(),
                    });
                } else {
                    count_drop(&mut raw);
                }
            }
        }
        return;
    }

    if guid_eq(provider, GUID_RUXNWDDM_KOSM) {
        handle_kosm_region_event(opcode, qpc, pid, tid, user_data, || extract_extended_stack64(rec), runs);
    }
}

fn extract_extended_stack64(rec: &EVENT_RECORD) -> Vec<u64> {
    if rec.ExtendedData.is_null() || rec.ExtendedDataCount == 0 {
        return Vec::new();
    }
    // SAFETY: ETW guarantees `ExtendedData` has `ExtendedDataCount` valid items.
    let items = unsafe { std::slice::from_raw_parts(rec.ExtendedData, usize::from(rec.ExtendedDataCount)) };
    let mut out = Vec::new();
    for item in items {
        if u32::from(item.ExtType) == EVENT_HEADER_EXT_TYPE_STACK_TRACE64 && item.DataPtr != 0 {
            let data_size = usize::from(item.DataSize);
            if data_size > size_of::<u64>() {
                let ptr = item.DataPtr as *const u8;
                // SAFETY: ETW guarantees `DataPtr` points to `DataSize` readable bytes;
                // reading via `&[u8]` avoids any alignment requirement on `DataPtr`.
                let bytes = unsafe { std::slice::from_raw_parts(ptr, data_size) };
                for addr in parse_extended_stack64_bytes(bytes) {
                    if addr < USER_MODE_ADDR_LIMIT && out.len() < MAX_STACK_FRAMES {
                        out.push(addr);
                    }
                }
            }
        }
    }
    out
}
