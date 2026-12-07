//! Work that may be slow: anything that reads much of the disk, starts a process, waits on a socket
//! or the network. It runs on a thread of its own and answers the controller with a `Message`, so the
//! controller, and with it the window, never waits for it.
//!
//! Tests hold the jobs instead of running them (`Jobs::held`), to see what was asked, and run them
//! when they choose (`tests::run_jobs`).

use super::Message;
use guesthouse_app_core::context::Context;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::thread;

#[cfg(any(test, feature = "preview"))]
pub type Run = Box<dyn FnOnce(&Context) -> Message + Send>;

#[cfg(any(test, feature = "preview"))]
#[cfg_attr(not(test), allow(dead_code, reason = "the preview holds its jobs and never runs them"))]
pub struct Job {
    /// What it does, in a few words, such as "start w11": for tests and the log.
    pub what: String,
    pub run: Run,
}

pub enum Jobs {
    Threads {
        context: Arc<Context>,
        answers: Sender<Message>,
    },
    #[cfg(any(test, feature = "preview"))]
    Held(Vec<Job>),
}

impl Jobs {
    #[cfg(any(test, feature = "preview"))]
    pub fn held() -> Self {
        Self::Held(Vec::new())
    }

    /// Runs `run` on a thread, and sends what it says to the controller.
    pub fn spawn(&mut self, what: impl Into<String>, run: impl FnOnce(&Context) -> Message + Send + 'static) {
        let what = what.into();
        match self {
            Self::Threads { context, answers } => {
                let (context, answers) = (context.clone(), answers.clone());
                let started = thread::Builder::new().name(format!("job {what}")).spawn(move || {
                    let _ = answers.send(run(&context));
                });
                if let Err(error) = started {
                    eprintln!("guesthouse: could not start a thread for {what}: {error}");
                }
            }
            #[cfg(any(test, feature = "preview"))]
            Self::Held(jobs) => jobs.push(Job { what, run: Box::new(run) }),
        }
    }

    /// What the held jobs are, oldest first.
    #[cfg(test)]
    pub fn whats(&self) -> Vec<String> {
        match self {
            Self::Held(jobs) => jobs.iter().map(|job| job.what.clone()).collect(),
            Self::Threads { .. } => Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn take(&mut self) -> Vec<Job> {
        match self {
            Self::Held(jobs) => std::mem::take(jobs),
            Self::Threads { .. } => Vec::new(),
        }
    }
}
