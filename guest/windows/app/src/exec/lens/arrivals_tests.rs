use super::Arrivals;
use crate::exec::job::Job;
use std::os::windows::io::AsRawHandle;
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::time::Duration;

#[test]
fn a_process_is_said_that_is_there_and_one_that_it_starts_and_is_over_at_once() {
    let job = Job::create_kill_on_close().unwrap();
    // It waits for a line, so that it is in the job before it starts the other.
    let line = "set /p go= & cmd /c exit 7";
    let mut command = Command::new("cmd");
    let mut child = command.args(["/c", line]).stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
    job.assign(child.as_raw_handle()).unwrap();
    let (say, said) = channel();
    let arrivals = Arrivals::of(&job, move |pid, joined| _ = say.send((pid, joined))).unwrap();
    let next = || said.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(next(), (child.id(), true));
    drop(child.stdin.take());
    let (grandchild, joined) = next();
    assert!(joined);
    assert_ne!(grandchild, child.id());
    assert_eq!(next(), (grandchild, false));
    assert_eq!(next(), (child.id(), false));
    child.wait().unwrap();
    drop(arrivals);
    while said.recv_timeout(Duration::from_secs(20)).is_ok() {}
    assert!(said.recv().is_err(), "the thread is over");
}
