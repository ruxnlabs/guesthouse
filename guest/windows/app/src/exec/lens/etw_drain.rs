//! An ETW flush gives the controller the number of buffers written. Only
//! the consumer can say when the events in those buffers have been handled.

use super::etw_parse::SessionLostQuery;
use crate::exec::control::lock;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Instant;

#[derive(Default)]
struct State {
    read: u32,
    ended: bool,
}

#[derive(Default)]
pub struct Progress {
    state: Mutex<State>,
    changed: Condvar,
}

impl Progress {
    pub fn delivered(&self, buffers_read: u32) {
        lock(&self.state).read = buffers_read;
        self.changed.notify_all();
    }

    pub fn ended(&self) {
        lock(&self.state).ended = true;
        self.changed.notify_all();
    }

    fn wait(&self, written: u32, deadline: Instant) -> bool {
        let mut state = lock(&self.state);
        // Both ETW counters wrap. An outstanding set of buffers is much
        // smaller than half their range, even when the session is full.
        while written.wrapping_sub(state.read) as i32 > 0 {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else { return false };
            if state.ended {
                return false;
            }
            (state, _) = self.changed.wait_timeout(state, left).unwrap_or_else(PoisonError::into_inner);
        }
        true
    }
}

pub struct Flush {
    pub name: &'static str,
    pub optional: bool,
    pub written: u32,
    pub progress: Arc<Progress>,
}

pub fn drain(flushes: Vec<Flush>, deadline: Instant, lost: &mut SessionLostQuery) {
    for f in flushes {
        if !f.progress.wait(f.written, deadline) {
            let note = format!("Windows did not deliver all {} buffers before the capture ended", f.name);
            if f.optional {
                lost.notes.push(note);
            } else {
                lost.errors.push(note);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{thread, time::Duration};

    fn target(name: &'static str, written: u32, optional: bool) -> Flush {
        Flush { name, written, optional, progress: Arc::default() }
    }

    #[test]
    fn removal_waits_for_each_consumer_to_finish_the_last_buffer() {
        let a = target("kernel", 10, false);
        a.progress.delivered(11);
        let b = target("gpu", 1, false);
        let c = target("render", 3, true);
        let (gpu, render) = (b.progress.clone(), c.progress.clone());
        let faults = Arc::new(Mutex::new(Vec::new()));
        let received = faults.clone();
        let consumer = thread::spawn(move || {
            render.delivered(2);
            gpu.delivered(1);
            thread::sleep(Duration::from_millis(10));
            lock(&received).push(42);
            render.delivered(3);
        });
        let mut lost = SessionLostQuery::default();
        drain(vec![a, b, c], Instant::now() + Duration::from_secs(2), &mut lost);
        assert_eq!(*lock(&faults), [42]);
        assert_eq!(lost, SessionLostQuery::default());
        consumer.join().unwrap();
    }

    #[test]
    fn an_ended_consumer_and_a_stalled_consumer_do_not_hold_up_a_run() {
        let a = target("kernel", 9, false);
        a.progress.ended();
        let b = target("gpu", u32::MAX, false);
        b.progress.delivered(1);
        let c = target("render", 1, true);
        let mut lost = SessionLostQuery::default();
        drain(vec![a, b, c], Instant::now(), &mut lost);
        assert_eq!(lost.errors.len(), 1);
        assert!(lost.errors[0].contains("kernel"));
        assert_eq!(lost.notes.len(), 1);
        assert!(lost.notes[0].contains("render"));
    }
}
