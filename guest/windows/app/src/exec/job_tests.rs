//! Real processes in real jobs, so these only run on Windows.

use super::*;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const LONG: Duration = Duration::from_secs(20);

fn cmd(line: &str) -> Child {
    let mut command = Command::new("cmd.exe");
    command.args(["/d", "/c", line]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    command.creation_flags(CREATE_NO_WINDOW).spawn().unwrap()
}

#[test]
fn a_job_counts_its_processes_and_ends_them_all() {
    let job = Job::create_kill_on_close().unwrap();
    assert_eq!(job.active_processes().unwrap(), 0);
    // It waits for its input, which stays open.
    let mut waiting = cmd("set /p line=");
    job.assign(waiting.as_raw_handle()).unwrap();
    assert!(job.active_processes().unwrap() >= 1);
    assert!(job.has_non_conhost_processes(0).unwrap());
    assert!(job.end_all(LONG));
    assert_eq!(job.active_processes().unwrap(), 0);
    assert_eq!(waiting.wait().unwrap().code(), Some(1));
    assert!(!job.has_non_conhost_processes(0).unwrap());
}

#[test]
fn a_process_in_no_job_is_ended_too_and_known_to_be_gone() {
    // It waits for its input, which stays open.
    let mut waiting = cmd("set /p line=");
    let process = Owned::new(waiting.as_raw_handle()).unwrap();
    assert!(end_process(&process, LONG));
    // Again for one that is gone, which can't be ended any more.
    assert!(end_process(&process, Duration::ZERO));
    // The handle is the child's to close.
    std::mem::forget(process);
    assert_eq!(waiting.try_wait().unwrap().unwrap().code(), Some(1));
}

#[test]
fn a_jobs_end_is_that_of_its_processes() {
    let job = Job::create_kill_on_close().unwrap();
    let mut waiting = cmd("set /p line=");
    job.assign(waiting.as_raw_handle()).unwrap();
    drop(job);
    let until = Instant::now() + LONG;
    while waiting.try_wait().unwrap().is_none() {
        assert!(Instant::now() < until, "it outlived its job");
        thread::sleep(LOOK);
    }
}

#[test]
fn windows_own_folder_is_where_its_console_host_is() {
    let system = system_folder().unwrap();
    assert!(std::path::Path::new(&system).join("conhost.exe").is_file(), "{system}");
}
