//! The timeline's file and its sources (src/timeline.rs has what goes in it). Changes come from the
//! facts thread's looks, which run anyway; GPU resets come from a subscription to Windows' System
//! log, which calls back only when one happens, and the past ones are read once at start. The file
//! is `C:\ProgramData\Guesthouse\timeline.log` where this user may write it, beside the logs the
//! host's report takes, or else `%LOCALAPPDATA%\Guesthouse\timeline.log`; past 1 MB it moves to
//! `timeline.1.log`. Writing it never fails the app: a line that can't be written is kept in memory.

use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::Mutex;

use windows_sys::Win32::Foundation::SYSTEMTIME;
use windows_sys::Win32::System::EventLog::{
    EVT_HANDLE, EVT_SUBSCRIBE_NOTIFY_ACTION, EvtNext, EvtQuery, EvtQueryChannelPath,
    EvtQueryReverseDirection, EvtRender, EvtRenderEventXml, EvtSubscribe, EvtSubscribeActionDeliver,
    EvtSubscribeToFutureEvents,
};
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::System::Time::SystemTimeToTzSpecificLocalTime;

use super::handles::EventHandle;
use super::{gather, log, wide};
use crate::facts::Facts;
use crate::timeline::{self, Entry, LogEvent, Recent};

/// Past GPU events read at start, at most.
const PAST_EVENTS: usize = 50;

struct Book {
    path: Option<PathBuf>,
    recent: Recent,
    /// The System log's subscription, closed when the book goes.
    _subscription: Option<EventHandle>,
}

static BOOK: Mutex<Option<Book>> = Mutex::new(None);

/// Opens the book: what the file has, a line for the app's start, past GPU events, and the
/// subscription for new ones.
pub fn start(first: &Facts) {
    let path = writable_path();
    let mut recent = Recent::default();
    if let Some(path) = &path {
        for line in read_end(path).lines() {
            if let Some(entry) = Entry::parse(line) {
                recent.push(entry);
            }
        }
    }
    // Where, without the path: a folder under C:\Users names its person.
    match &path {
        Some(path) if path.starts_with(gather::data_folder()) => log::say("timeline: in ProgramData"),
        Some(_) => log::say("timeline: in this user's local app data"),
        None => log::say("timeline: no folder this user may write it in; kept in memory"),
    }
    *BOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Book { path, recent, _subscription: None });
    add("Guesthouse app started", &timeline::start_detail(first));
    for event in past_events() {
        add_event(&event);
    }
    let subscription = subscribe();
    if let Some(book) = BOOK.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        book._subscription = subscription;
    }
}

/// In the window's process: the entries as the tray's process last wrote them, read again. Nothing
/// is written from here.
pub fn reload() {
    let shared = PathBuf::from(gather::data_folder()).join("timeline.log");
    let own = std::env::var("LOCALAPPDATA")
        .ok()
        .map(|base| PathBuf::from(base).join("Guesthouse").join("timeline.log"));
    let changed = |path: &PathBuf| std::fs::metadata(path).and_then(|m| m.modified()).ok();
    // The newer of the two, as the tray writes the one it may.
    let path = [Some(shared), own]
        .into_iter()
        .flatten()
        .filter_map(|path| Some((changed(&path)?, path)))
        .max()
        .map(|(_, path)| path);
    let mut recent = Recent::default();
    if let Some(path) = &path {
        for line in read_end(path).lines() {
            if let Some(entry) = Entry::parse(line) {
                recent.push(entry);
            }
        }
    }
    *BOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Book { path, recent, _subscription: None });
}

/// What changed between two looks.
pub fn record(before: &Facts, after: &Facts) {
    for (what, detail) in timeline::changes(before, after) {
        add(&what, &detail);
    }
}

/// The newest entries, for the window.
pub fn newest(count: usize) -> Vec<Entry> {
    BOOK.lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|book| book.recent.newest(count))
        .unwrap_or_default()
}

pub fn path() -> Option<PathBuf> {
    BOOK.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|book| book.path.clone())
}

fn now() -> String {
    // SAFETY: written by the call.
    let mut time: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut time) };
    timeline::stamp(time.wYear, time.wMonth, time.wDay, time.wHour, time.wMinute, time.wSecond)
}

fn add(what: &str, detail: &str) {
    add_at(&now(), what, detail);
}

fn add_at(at: &str, what: &str, detail: &str) {
    let entry = Entry::new(at, what, detail);
    let mut guard = BOOK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(book) = guard.as_mut() else { return };
    if book.recent.contains(&entry.at, &entry.what) {
        return;
    }
    if let Some(path) = &book.path {
        let line = entry.line();
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if timeline::needs_rotation(size, line.len() as u64) {
            let _ = std::fs::rename(path, path.with_file_name("timeline.1.log"));
        }
        if let Err(error) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut f| f.write_all(line.as_bytes()))
        {
            log::say(&format!("timeline: a line wasn't written: {error}"));
        }
    }
    book.recent.push(entry);
}

fn add_event(event: &LogEvent) {
    let (what, detail) = timeline::event_entry(event);
    add_at(&local(event.utc), &what, &detail);
}

/// A UTC time from the log in this Windows' time zone.
fn local((year, month, day, hour, minute, second): (u16, u16, u16, u16, u16, u16)) -> String {
    let utc = SYSTEMTIME {
        wYear: year,
        wMonth: month,
        wDay: day,
        wHour: hour,
        wMinute: minute,
        wSecond: second,
        wDayOfWeek: 0,
        wMilliseconds: 0,
    };
    // SAFETY: plain structs; null is the current time zone.
    let mut time: SYSTEMTIME = unsafe { std::mem::zeroed() };
    if unsafe { SystemTimeToTzSpecificLocalTime(null(), &utc, &mut time) } == 0 {
        time = utc;
    }
    timeline::stamp(time.wYear, time.wMonth, time.wDay, time.wHour, time.wMinute, time.wSecond)
}

/// ProgramData's folder if this user may append there, else this user's own.
fn writable_path() -> Option<PathBuf> {
    let shared = PathBuf::from(gather::data_folder()).join("timeline.log");
    if OpenOptions::new().create(true).append(true).open(&shared).is_ok() {
        return Some(shared);
    }
    let own = PathBuf::from(std::env::var("LOCALAPPDATA").ok()?).join("Guesthouse");
    std::fs::create_dir_all(&own).ok()?;
    let own = own.join("timeline.log");
    OpenOptions::new().create(true).append(true).open(&own).ok().map(|_| own)
}

/// The file's last 64 KiB, for the entries the window shows.
fn read_end(path: &PathBuf) -> String {
    let Ok(mut file) = std::fs::File::open(path) else { return String::new() };
    let length = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut bytes = Vec::new();
    if file.seek(SeekFrom::Start(length.saturating_sub(64 * 1024))).is_err()
        || file.read_to_end(&mut bytes).is_err()
    {
        return String::new();
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    // A cut first line is dropped.
    if length > 64 * 1024 {
        text.split_once('\n').map(|(_, rest)| rest.to_owned()).unwrap_or_default()
    } else {
        text
    }
}

fn render(event: EVT_HANDLE) -> Option<String> {
    let mut used = 0u32;
    let mut count = 0u32;
    // SAFETY: first asks the size, then renders into a buffer that big.
    unsafe { EvtRender(0, event, EvtRenderEventXml, 0, null_mut(), &mut used, &mut count) };
    if used == 0 {
        return None;
    }
    let mut buffer = vec![0u16; (used as usize).div_ceil(2)];
    let size = (buffer.len() * 2) as u32;
    if unsafe {
        EvtRender(
            0,
            event,
            EvtRenderEventXml,
            size,
            buffer.as_mut_ptr().cast::<c_void>(),
            &mut used,
            &mut count,
        )
    } == 0
    {
        return None;
    }
    Some(crate::parse::wide_text(&buffer))
}

fn past_events() -> Vec<LogEvent> {
    let (channel, query) = (wide("System"), wide(timeline::GPU_QUERY));
    // SAFETY: the texts end with a nul; the result is closed when dropped.
    let Some(results) = EventHandle::new(unsafe {
        EvtQuery(0, channel.as_ptr(), query.as_ptr(), EvtQueryChannelPath | EvtQueryReverseDirection)
    }) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    while out.len() < PAST_EVENTS {
        let mut handles = [0isize; 10];
        let mut returned = 0u32;
        // SAFETY: room for 10 handles, each closed below.
        if unsafe { EvtNext(results.0, handles.len() as u32, handles.as_mut_ptr(), 0, 0, &mut returned) } == 0
        {
            break;
        }
        for raw in &handles[..returned as usize] {
            let Some(event) = EventHandle::new(*raw) else { continue };
            if let Some(parsed) = render(event.0).as_deref().and_then(timeline::parse_event) {
                out.push(parsed);
            }
        }
    }
    // Oldest first, as the file runs.
    out.reverse();
    out
}

unsafe extern "system" fn on_event(
    action: EVT_SUBSCRIBE_NOTIFY_ACTION,
    _: *const c_void,
    event: EVT_HANDLE,
) -> u32 {
    if action == EvtSubscribeActionDeliver
        && let Some(parsed) = render(event).as_deref().and_then(timeline::parse_event)
    {
        add_event(&parsed);
    }
    0
}

fn subscribe() -> Option<EventHandle> {
    let (channel, query) = (wide("System"), wide(timeline::GPU_QUERY));
    // SAFETY: the texts end with a nul; Windows calls back on its own thread pool until closed.
    let handle = EventHandle::new(unsafe {
        EvtSubscribe(
            0,
            null_mut(),
            channel.as_ptr(),
            query.as_ptr(),
            0,
            null(),
            Some(on_event),
            EvtSubscribeToFutureEvents,
        )
    });
    if handle.is_none() {
        log::say("timeline: no subscription to the System log; GPU resets are read only at start");
    }
    handle
}
