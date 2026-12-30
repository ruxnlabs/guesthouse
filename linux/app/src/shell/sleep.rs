//! Pauses opted-in running machines when this PC sleeps and continues them on wake, using
//! systemd-logind's `PrepareForSleep` signal and a `"delay"` sleep inhibitor lock on the system
//! bus. On systems without logind or a system bus, this sits quietly and does nothing.

use guesthouse_app_core::context::Context;
use guesthouse_app_core::pause::{continue_after_sleep, pause_for_sleep};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedFd;

const SERVICE: &str = "org.freedesktop.login1";
const PATH: &str = "/org/freedesktop/login1";
const INTERFACE: &str = "org.freedesktop.login1.Manager";

/// The property that says how long logind lets a sleep be delayed, and what it is unless the PC's own
/// configuration says otherwise.
const DELAY_PROPERTY: &str = "InhibitDelayMaxUSec";
const USUAL_DELAY: Duration = Duration::from_secs(5);
/// What is left of that for logind to hear that the delay is over.
const DELAY_SPARE: Duration = Duration::from_secs(1);
/// A pause that takes longer has a disk that hangs, and no reason to keep the PC awake.
const LONGEST_PAUSE: Duration = Duration::from_secs(30);

/// Holds the background listener for host sleep/wake transitions.
pub struct SleepGuard {
    stop: Arc<AtomicBool>,
}

impl SleepGuard {
    pub fn start(context: Arc<Context>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let _ = thread::Builder::new().name("app-sleep".into()).spawn(move || {
            run_listener(context, stop_flag);
        });
        Self { stop }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Drop for SleepGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

fn acquire_delay_lock(proxy: &Proxy<'_>) -> Option<OwnedFd> {
    proxy
        .call::<_, _, OwnedFd>(
            "Inhibit",
            &("sleep", "Guesthouse", "Pause running virtual machines before sleep", "delay"),
        )
        .ok()
}

/// How long the machines have to be paused in, by how long logind waits before it sleeps all the same.
fn pause_wait(logind_waits: Option<Duration>) -> Duration {
    let delay = logind_waits.unwrap_or(USUAL_DELAY);
    delay.saturating_sub(DELAY_SPARE).max(delay / 2).min(LONGEST_PAUSE)
}

/// Waits for the thread to end, but not past `deadline`. Says whether it has ended.
fn ended_by(deadline: Instant, thread: &JoinHandle<()>) -> bool {
    const POLL: Duration = Duration::from_millis(10);
    while !thread.is_finished() && Instant::now() < deadline {
        thread::sleep(POLL);
    }
    thread.is_finished()
}

fn named_thread(name: &str, run: impl FnOnce() + Send + 'static) -> Option<JoinHandle<()>> {
    thread::Builder::new().name(name.into()).spawn(run).ok()
}

/// Continues what the last sleep paused, on a thread of its own, until the next one.
fn wake(
    context: &Arc<Context>,
    stop: &Arc<AtomicBool>,
    sleeps: &Arc<AtomicU64>,
    pausing: Option<JoinHandle<()>>,
) {
    let (context, stop, sleeps) = (context.clone(), stop.clone(), sleeps.clone());
    let this = sleeps.load(Ordering::Relaxed);
    named_thread("app-waking", move || {
        if let Some(pausing) = pausing {
            let _ = pausing.join();
        }
        continue_after_sleep(&context, || {
            !stop.load(Ordering::Relaxed) && sleeps.load(Ordering::Relaxed) == this
        });
    });
}

fn run_listener(context: Arc<Context>, stop: Arc<AtomicBool>) {
    let Ok(bus) = Connection::system() else { return };
    let Ok(proxy) = Proxy::new(&bus, SERVICE, PATH, INTERFACE) else { return };
    let Ok(signals) = proxy.receive_signal("PrepareForSleep") else { return };
    let mut lock = acquire_delay_lock(&proxy);
    // Which sleep this is, so that a thread at work for one wake ends with the next sleep.
    let sleeps = Arc::new(AtomicU64::new(0));
    let mut pausing: Option<JoinHandle<()>> = None;
    // The PC is awake. Its wake can have come while no app ran.
    wake(&context, &stop, &sleeps, None);

    for signal in signals {
        let heard = Instant::now();
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let Ok(going_to_sleep) = signal.body().deserialize::<bool>() else { continue };
        if going_to_sleep {
            sleeps.fetch_add(1, Ordering::Relaxed);
            let delay = proxy.get_property::<u64>(DELAY_PROPERTY).ok().map(Duration::from_micros);
            let deadline = heard + pause_wait(delay);
            let context = context.clone();
            // Another start can keep a pause from beginning, and logind doesn't wait for that.
            pausing = named_thread("app-pausing", move || pause_for_sleep(&context, deadline));
            if let Some(pausing) = &pausing {
                ended_by(deadline, pausing);
            }
            // Release the delay inhibitor so systemd proceeds with suspend.
            lock = None;
        } else {
            // Re-arm the delay lock for the next sleep before resuming guests.
            lock = acquire_delay_lock(&proxy);
            wake(&context, &stop, &sleeps, pausing.take());
        }
    }
    drop(lock);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_machines_have_as_long_as_logind_waits_but_for_a_moment() {
        let seconds = Duration::from_secs;
        assert_eq!(pause_wait(None), seconds(4));
        assert_eq!(pause_wait(Some(seconds(15))), seconds(14));
        assert_eq!(pause_wait(Some(seconds(1))), Duration::from_millis(500));
        assert_eq!(pause_wait(Some(seconds(3600))), LONGEST_PAUSE);
        assert_eq!(pause_wait(Some(Duration::ZERO)), Duration::ZERO);
    }

    #[test]
    fn the_pc_waits_for_the_pauses_to_end_and_not_past_the_deadline() {
        let slow = Duration::from_secs(2);
        let thread = thread::spawn(move || thread::sleep(slow));
        let began = Instant::now();
        assert!(!ended_by(began + Duration::from_millis(100), &thread));
        assert!(began.elapsed() < slow);
        assert!(ended_by(Instant::now() + slow * 10, &thread));
    }
}
