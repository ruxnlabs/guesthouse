//! What the helper runs: Windows PowerShell, with no window, each in the helper's job, which ends
//! everything in it when the helper ends.

use super::super::{Collected, LineCutter, MOST_OUTPUT_LINE, run_output, wait_of};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, INFINITE, WaitForSingleObject};

#[link(name = "kernel32")]
unsafe extern "system" {
    // Win32_Globalization's, which this crate's windows-sys doesn't have on.
    fn GetACP() -> u32;
    fn GetOEMCP() -> u32;
    fn MultiByteToWideChar(
        code_page: u32,
        flags: u32,
        text: *const u8,
        length: i32,
        wide: *mut u16,
        wide_length: i32,
    ) -> i32;
    fn WideCharToMultiByte(
        code_page: u32,
        flags: u32,
        wide: *const u16,
        length: i32,
        text: *mut u8,
        text_length: i32,
        default: *const u8,
        used_default: *mut i32,
    ) -> i32;
}

/// The job, which the helper holds until it ends.
struct Job(HANDLE);
// SAFETY: a kernel handle isn't tied to the thread that made it.
unsafe impl Send for Job {}

pub struct Children {
    named: Mutex<HashMap<String, Child>>,
    turns: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    job: Mutex<Option<Job>>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Children {
    pub fn new() -> Self {
        Self { named: Mutex::default(), turns: Mutex::default(), job: Mutex::new(make_job()) }
    }

    fn launch(&self, arguments: &str, input: &str, capture: bool) -> Result<Child, String> {
        let output = || if capture { Stdio::piped() } else { Stdio::null() };
        // A script this program does itself runs as this program instead, with the same input and
        // output; any other runs in PowerShell (crate::viewer).
        let builtin =
            crate::viewer::builtin(arguments).and_then(|name| Some((std::env::current_exe().ok()?, name)));
        let mut command = match builtin {
            Some((program, name)) => {
                let mut command = Command::new(program);
                command.args(["viewer", name]);
                command
            }
            None => {
                let mut command = Command::new(powershell());
                if !arguments.is_empty() {
                    command.raw_arg(arguments);
                }
                command
            }
        };
        command.stdin(Stdio::piped()).stdout(output()).stderr(output()).creation_flags(CREATE_NO_WINDOW);
        // Scripts ran from the program's folder.
        if let Some(folder) =
            std::env::current_exe().ok().and_then(|program| Some(program.parent()?.to_owned()))
        {
            command.current_dir(folder);
        }
        let mut child = command.spawn().map_err(|error| message(&error))?;
        if let Some(job) = locked(&self.job).as_ref() {
            // SAFETY: both handles are open.
            unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle()) };
        }
        if let Some(mut stdin) = child.stdin.take() {
            if !input.is_empty() {
                // .NET wrote it with the console's code page, which a program without a console takes
                // to be the ANSI one, and its line end.
                let _ = stdin.write_all(&encode(ansi_code_page(), &format!("{input}\r\n")));
            }
            drop(stdin);
        }
        Ok(child)
    }

    /// Runs a script and says its exit code and what it wrote, up to the most; -1 when it didn't end
    /// in time and was ended. What it wrote as errors comes after the rest.
    pub fn run(
        &self,
        arguments: &str,
        input: &str,
        wait_ms: i32,
        most: usize,
    ) -> Result<(i32, String), String> {
        let wait = wait_of(wait_ms)?;
        let mut child = self.launch(arguments, input, true)?;
        let output = Arc::new(Mutex::new(Collected::new(most)));
        let errors = Arc::new(Mutex::new(Collected::new(most)));
        // A console's PowerShell writes in the console's code page.
        let code_page = oem_code_page();
        let readers = [
            read_lines(child.stdout.take(), Arc::clone(&output), code_page),
            read_lines(child.stderr.take(), Arc::clone(&errors), code_page),
        ];
        let code = if wait_for(&child, wait) {
            // Once it has ended, all it wrote is read before the answer.
            for reader in readers {
                let _ = reader.join();
            }
            child.wait().ok().and_then(|status| status.code()).unwrap_or(-1)
        } else {
            let _ = child.kill();
            -1
        };
        let output = locked(&output);
        let errors = locked(&errors);
        Ok((code, run_output(output.text(), errors.text(), most)))
    }

    /// The commands come each on a thread of its own, and a start and a stop of one name are done one
    /// at a time: a stop that comes while a start launches waits for it, and ends what it started, so
    /// a start the agent gave up on leaves nothing running.
    fn turn(&self, name: &str) -> Arc<Mutex<()>> {
        Arc::clone(locked(&self.turns).entry(name.to_owned()).or_default())
    }

    /// Starts a script that goes on running, under a name, after ending one of that name. Its input
    /// is given and closed. Says its process number.
    pub fn start(&self, name: &str, arguments: &str, input: &str) -> Result<u32, String> {
        let turn = self.turn(name);
        let _turn = locked(&turn);
        self.stop_now(name, 0)?;
        let child = self.launch(arguments, input, false)?;
        let process = child.id();
        locked(&self.named).insert(name.to_owned(), child);
        Ok(process)
    }

    /// Gives the one of that name its time to end by itself, and then ends it. Says whether one ran.
    pub fn stop(&self, name: &str, grace_ms: i32) -> Result<bool, String> {
        let turn = self.turn(name);
        let _turn = locked(&turn);
        self.stop_now(name, grace_ms)
    }

    fn stop_now(&self, name: &str, grace_ms: i32) -> Result<bool, String> {
        let grace = wait_of(grace_ms)?;
        let Some(mut child) = locked(&self.named).remove(name) else { return Ok(false) };
        if let Ok(Some(_)) = child.try_wait() {
            return Ok(false);
        }
        if !wait_for(&child, grace) {
            let _ = child.kill();
        }
        Ok(true)
    }

    /// Lets go of the job, which ends everything in it.
    pub fn close(&self) {
        if let Some(job) = locked(&self.job).take() {
            // SAFETY: the job was made by `make_job` and is closed once.
            unsafe { CloseHandle(job.0) };
        }
    }
}

/// Windows PowerShell, in the system's folder.
fn powershell() -> PathBuf {
    let mut buffer = vec![0u16; 260];
    // SAFETY: the buffer holds as many characters as its length says.
    let mut length = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if length > buffer.len() {
        buffer = vec![0u16; length];
        // SAFETY: as above.
        length = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    }
    let system = if length == 0 || length > buffer.len() {
        PathBuf::from(r"C:\Windows\System32")
    } else {
        PathBuf::from(String::from_utf16_lossy(&buffer[..length]))
    };
    system.join(r"WindowsPowerShell\v1.0\powershell.exe")
}

/// A job that ends everything in it when its last handle closes, as when the helper ends; nothing
/// when Windows made none, and then what the helper starts isn't in one.
fn make_job() -> Option<Job> {
    // SAFETY: an unnamed job with default security.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return None;
    }
    // SAFETY: plain data, and all of it zero is no limits.
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the information is the size given, of the kind given.
    unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    Some(Job(job))
}

/// Whether the child ended within the wait, `None` being as long as it takes.
fn wait_for(child: &Child, wait: Option<Duration>) -> bool {
    let ms = wait.map_or(INFINITE, |wait| wait.as_millis().min(u128::from(INFINITE - 1)) as u32);
    // SAFETY: the child's handle is open while it is borrowed.
    unsafe { WaitForSingleObject(child.as_raw_handle(), ms) == WAIT_OBJECT_0 }
}

/// Reads a stream of the child's until its end, a line at a time, into what it wrote.
fn read_lines(
    stream: Option<impl Read + Send + 'static>,
    into: Arc<Mutex<Collected>>,
    code_page: u32,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let Some(mut stream) = stream else { return };
        let mut lines = LineCutter::new(MOST_OUTPUT_LINE);
        let mut buffer = vec![0u8; 4096];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    for line in lines.push(&buffer[..count]) {
                        locked(&into).add(&decode(code_page, &line));
                    }
                }
            }
        }
        if let Some(line) = lines.finish() {
            locked(&into).add(&decode(code_page, &line));
        }
    })
}

/// An error as .NET put it, without Rust's note of its number.
fn message(error: &std::io::Error) -> String {
    let text = error.to_string();
    match text.rfind(" (os error ") {
        Some(at) if text.ends_with(')') => text[..at].to_owned(),
        _ => text,
    }
}

fn ansi_code_page() -> u32 {
    // SAFETY: takes nothing and only says a number.
    unsafe { GetACP() }
}

fn oem_code_page() -> u32 {
    // SAFETY: as above.
    unsafe { GetOEMCP() }
}

/// Text in a code page.
fn decode(code_page: u32, bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let length = bytes.len().min(i32::MAX as usize) as i32;
    // SAFETY: asks the length only; the bytes are as long as said.
    let wide_length =
        unsafe { MultiByteToWideChar(code_page, 0, bytes.as_ptr(), length, std::ptr::null_mut(), 0) };
    if wide_length <= 0 {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut wide = vec![0u16; wide_length as usize];
    // SAFETY: the buffer holds as many units as said.
    let written =
        unsafe { MultiByteToWideChar(code_page, 0, bytes.as_ptr(), length, wide.as_mut_ptr(), wide_length) };
    String::from_utf16_lossy(&wide[..written.max(0) as usize])
}

/// Text into a code page.
fn encode(code_page: u32, text: &str) -> Vec<u8> {
    let wide: Vec<u16> = text.encode_utf16().collect();
    if wide.is_empty() {
        return Vec::new();
    }
    let length = wide.len().min(i32::MAX as usize) as i32;
    // SAFETY: asks the length only; the text is as long as said.
    let size = unsafe {
        WideCharToMultiByte(
            code_page,
            0,
            wide.as_ptr(),
            length,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
            std::ptr::null_mut(),
        )
    };
    if size <= 0 {
        return text.as_bytes().to_vec();
    }
    let mut bytes = vec![0u8; size as usize];
    // SAFETY: the buffer holds as many bytes as said.
    let written = unsafe {
        WideCharToMultiByte(
            code_page,
            0,
            wide.as_ptr(),
            length,
            bytes.as_mut_ptr(),
            size,
            std::ptr::null(),
            std::ptr::null_mut(),
        )
    };
    bytes.truncate(written.max(0) as usize);
    bytes
}
