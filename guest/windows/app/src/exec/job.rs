//! Holds a command's processes together, so all of them can be ended and counted, whatever they did to
//! get away. The agent and the worker have a job object each, the worker's inside of the agent's.
//!
//! No process leaves such a job: it allows neither of the two ways out, `BREAKAWAY_OK` for a process
//! that asks and `SILENT_BREAKAWAY_OK` for all. Only what another program was asked to start, as by a
//! scheduled task, the service manager or an app's activation, was never in it.

use super::command::is_console_host;
use crate::broker::windows::sys::Owned;
use std::io::{Error, ErrorKind, Result};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, ERROR_MORE_DATA, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_ASSOCIATE_COMPLETION_PORT, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectAssociateCompletionPortInformation,
    JobObjectBasicAccountingInformation, JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
};

/// What the processes of an ended command end with.
const ENDED_CODE: u32 = 1;
/// Between two looks whether all of them are gone.
const LOOK: Duration = Duration::from_millis(10);
/// How long a process whose file Windows doesn't name any more has to be gone. It takes less than one.
const ENDING_FOR_MS: u32 = 250;
/// The longest path Windows has, in UTF-16.
const LONGEST_PATH: usize = 32_768;
/// How many processes the first look at a job has room for, and the most it ever has.
const USUAL_PROCESSES: usize = 256;
const MOST_PROCESSES: usize = 1 << 20;

/// Ends the processes in it once it is dropped, or once this process is gone, however that went.
pub struct Job(Owned);

impl Job {
    pub fn create_kill_on_close() -> Result<Self> {
        // SAFETY: a job with no name and the default rules, whose handle no child inherits.
        let job = Self(Owned::new(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) })?);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // This one alone, so nothing breaks away.
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the structure is the one this class of information has, with its own size.
        let set = unsafe {
            SetInformationJobObject(
                job.0.raw(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            )
        };
        done(set).map(|()| job)
    }

    /// Takes a process in. One that was started suspended has not run an instruction outside of the job.
    ///
    /// A job takes the session of its first process, so a service's own can hold a user's processes, as
    /// long as it never held one of another session.
    pub fn assign(&self, process: HANDLE) -> Result<()> {
        // SAFETY: both handles are open, the caller's for the length of the call.
        done(unsafe { AssignProcessToJobObject(self.0.raw(), process) })
    }

    /// Has Windows say to a completion port what happens in the job, under this key. It says each process that is
    /// in it by now too.
    pub fn tell(&self, port: HANDLE, key: usize) -> Result<()> {
        let to = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
            CompletionKey: std::ptr::without_provenance_mut(key),
            CompletionPort: port,
        };
        // SAFETY: the structure is the one this class of information has, with its own size, and the key is only
        // given back.
        done(unsafe {
            SetInformationJobObject(
                self.0.raw(),
                JobObjectAssociateCompletionPortInformation,
                (&raw const to).cast(),
                size_of_val(&to) as u32,
            )
        })
    }

    pub fn terminate(&self, exit_code: u32) -> Result<()> {
        // SAFETY: the handle is open.
        done(unsafe { TerminateJobObject(self.0.raw(), exit_code) })
    }

    /// Accounting totals (user/kernel CPU times and active process count) for this job.
    pub fn accounting(&self) -> Result<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION> {
        let mut about = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: the structure is the one this class of information has, with its own size.
        let read = unsafe {
            QueryInformationJobObject(
                self.0.raw(),
                JobObjectBasicAccountingInformation,
                (&raw mut about).cast(),
                size_of_val(&about) as u32,
                std::ptr::null_mut(),
            )
        };
        done(read).map(|()| about)
    }

    /// How many processes in it run, those of the jobs inside of it too.
    pub fn active_processes(&self) -> Result<u32> {
        self.accounting().map(|about| about.ActiveProcesses)
    }

    /// Whether anything runs in it but `known` and consoles' own processes.
    ///
    /// Windows starts a `conhost.exe` for a program that has a console, in the program's job. It ends by
    /// itself once nobody uses the console any more, which is a moment after the program did. Without
    /// the look at its name, every console program would seem to have left something running.
    pub fn has_non_conhost_processes(&self, known: u32) -> Result<bool> {
        self.count_others(known).map(|count| count > 0)
    }

    /// How many such processes there are.
    pub fn count_others(&self, known: u32) -> Result<usize> {
        let system = system_folder()?;
        let others = self.processes()?.into_iter().filter(|&id| id != known);
        Ok(others.filter(|&id| self.is_running_other(id, &system)).count())
    }

    /// One that can't be looked at counts, as it is there and not known to be harmless.
    fn is_running_other(&self, id: u32, system: &str) -> bool {
        // SAFETY: plain values; the handle is this function's to close.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, id) };
        let process = match Owned::new(process) {
            Ok(process) => process,
            // Gone since the look at the list.
            Err(error) => return error.raw_os_error() != Some(ERROR_INVALID_PARAMETER as i32),
        };
        let mut is_in_job = 0;
        // SAFETY: both handles are open, and the answer is written during the call.
        let known = unsafe { IsProcessInJob(process.raw(), self.0.raw(), &mut is_in_job) } != 0;
        // SAFETY: the handle is open.
        let has_ended = unsafe { WaitForSingleObject(process.raw(), 0) } == WAIT_OBJECT_0;
        // Its number can be another process's by now.
        if has_ended || (known && is_in_job == 0) {
            return false;
        }
        if let Some(image) = image_of(process.raw()) {
            return !is_console_host(&image, system);
        }
        // Windows doesn't say it of one that is ending, as a console's process mostly is by now.
        // SAFETY: the handle is open.
        let waited = unsafe { WaitForSingleObject(process.raw(), ENDING_FOR_MS) };
        waited != WAIT_OBJECT_0
    }

    /// The numbers of the processes in it.
    pub fn processes(&self) -> Result<Vec<u32>> {
        /// The two counts before the list, which together take as much as one entry.
        const HEAD: usize = 8 / size_of::<usize>();
        let mut room = USUAL_PROCESSES;
        loop {
            let mut list = vec![0usize; HEAD + room];
            // SAFETY: a JOBOBJECT_BASIC_PROCESS_ID_LIST is two u32 and then a usize for each process, and
            // the buffer is aligned for it and has the size given.
            let read = unsafe {
                QueryInformationJobObject(
                    self.0.raw(),
                    JobObjectBasicProcessIdList,
                    list.as_mut_ptr().cast(),
                    size_of_val(&list[..]) as u32,
                    std::ptr::null_mut(),
                )
            };
            let error = done(read).err();
            // SAFETY: the buffer starts with the two counts, which are zero if the call wrote nothing.
            let [all, listed] = unsafe { *list.as_ptr().cast::<[u32; 2]>() };
            let is_cut = error.as_ref().is_some_and(|error| is_error(error, ERROR_MORE_DATA));
            match error {
                Some(error) if !is_cut => return Err(error),
                None if listed >= all => {
                    let listed = list.iter().skip(HEAD).take(listed as usize);
                    return Ok(listed.map(|&id| id as u32).collect());
                }
                _ if room >= MOST_PROCESSES => return Err(ErrorKind::OutOfMemory.into()),
                _ => room = (room * 2).max(all as usize + USUAL_PROCESSES).min(MOST_PROCESSES),
            }
        }
    }

    /// Ends all in it and waits for that. Whether nothing runs in it any more: false is no certain "it
    /// does", but nobody may say then that it doesn't.
    pub fn end_all(&self, within: Duration) -> bool {
        let until = Instant::now() + within;
        loop {
            // Again each time, for a process that was being made during the last call.
            let _ = self.terminate(ENDED_CODE);
            if self.active_processes().is_ok_and(|active| active == 0) {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            thread::sleep(LOOK);
        }
    }

    /// Waits for all in it to end by themselves, and says whether they did.
    pub fn is_empty_within(&self, within: Duration) -> bool {
        let until = Instant::now() + within;
        loop {
            if self.active_processes().is_ok_and(|active| active == 0) {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            thread::sleep(LOOK);
        }
    }
}

/// Ends one process, which may be in no job, and waits for that. Only true if Windows says that it is gone.
pub fn end_process(process: &Owned, within: Duration) -> bool {
    let until = Instant::now() + within;
    loop {
        // Its answer isn't enough: it only asks for the end, and fails for a process that is ending already.
        // SAFETY: the handle is open.
        unsafe { TerminateProcess(process.raw(), ENDED_CODE) };
        // SAFETY: as above.
        if unsafe { WaitForSingleObject(process.raw(), LOOK.as_millis() as u32) } == WAIT_OBJECT_0 {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        // A wait that fails comes back at once.
        thread::sleep(LOOK);
    }
}

/// The whole path of a process's file.
fn image_of(process: HANDLE) -> Option<String> {
    let mut image = vec![0u16; LONGEST_PATH];
    let mut length = image.len() as u32;
    // SAFETY: the callers' handles are open, and the path is written into a buffer of the length given.
    let read =
        unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, image.as_mut_ptr(), &mut length) };
    (read != 0).then(|| String::from_utf16_lossy(&image[..(length as usize).min(image.len())]))
}

/// The file this process runs from, by the name that it has now. An update gives a running program another
/// name and puts the new one in its place.
pub fn own_image() -> Option<String> {
    // SAFETY: the call only gives a number that stands for this process, which nothing has to close.
    image_of(unsafe { GetCurrentProcess() })
}

/// Windows' own folder of programs, as `C:\Windows\System32`.
pub fn system_folder() -> Result<String> {
    let mut folder = vec![0u16; LONGEST_PATH];
    // SAFETY: the path is written into a buffer of the length given.
    let length = unsafe { GetSystemDirectoryW(folder.as_mut_ptr(), folder.len() as u32) } as usize;
    if length == 0 || length >= folder.len() {
        return Err(Error::last_os_error());
    }
    Ok(String::from_utf16_lossy(&folder[..length]))
}

/// What a call that gives 0 for a failure came to.
pub fn done(answer: i32) -> Result<()> {
    if answer == 0 { Err(Error::last_os_error()) } else { Ok(()) }
}

pub fn is_error(error: &Error, code: u32) -> bool {
    error.raw_os_error() == Some(code as i32)
}

#[cfg(test)]
#[path = "job_tests.rs"]
mod tests;
