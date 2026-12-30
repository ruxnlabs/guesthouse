//! Watches a running `guesthouse-vmm` process: waits for it to exit, checks installer silence,
//! forwards stop requests, and collects its printable stderr output.

use super::super::boot::NEVER_SPOKE;
use super::super::silence::Silence;
use super::keeper::Child;
use super::stopping::{LATE_AFTER, SaidUnless, Stopping, Unless, stop_at_once};
use super::{POLL, PREFIX, Vmm};
use crate::events::Sink;
use crate::printable::{LINE_LIMIT, printable};
use guesthouse_hcs::control::VmmControl;
use std::io::{BufRead, BufReader, PipeReader, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::{Duration, Instant};

/// What is waited for beside the VMM's end, and for how long.
pub(super) struct Waits<'a> {
    pub(super) patience: Duration,
    pub(super) second_press_after: Duration,
    pub(super) silence: Option<Duration>,
    /// The guest goes on without its network if that ends first, and no port leads to it then.
    pub(super) network_is_gone: &'a dyn Fn() -> bool,
}

/// Waits for the VMM's end, and stops it when that's asked for. How it ended, and whether it was asked.
pub(super) fn watch(
    child: &Child,
    vmm: &Vmm,
    control: &dyn VmmControl,
    sink: &dyn Sink,
    stop: &AtomicBool,
    waits: Waits<'_>,
) -> Result<(u32, bool), String> {
    let Waits { patience, second_press_after, mut silence, network_is_gone } = waits;
    let mut has_network = true;
    let started = Instant::now();
    // Since the last key, too, and since the end of a pause.
    let mut silent = Silence::from(started);
    let unless = Unless { control, ended: stop };
    let (mut up, mut stopping) = (false, Stopping::new(second_press_after, LATE_AFTER));
    loop {
        if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
            return Ok((status, stopping.wished()));
        }
        // Said by the VMM, if it wasn't the VMM that let go of it as it ends.
        if has_network && network_is_gone() {
            has_network = false;
            sink.forwards(&[]);
        }
        if !up {
            up = match control.is_running() {
                Ok(_) => true,
                Err(_) if started.elapsed() < patience => false,
                Err(error) => {
                    sink.problem(format!("The VMM doesn't answer on its control pipe: {error}"));
                    true
                }
            };
            if up {
                vmm.hold.is_up(sink);
            }
        }
        if vmm.hold.is_silent() {
            silent = Silence::from(Instant::now());
        }
        // Before the VMM is asked anything here, as one that doesn't answer isn't a PC that slept.
        let quiet_for = silent.lasts(Instant::now());
        // The VMM knows whether the installer has said something, as what the firmware or GRUB shows comes to the serial
        // port too. If it doesn't answer it's asked again, and nothing is stopped for that.
        if let Some(most) = silence
            && quiet_for >= most
            && let (Ok(said), Ok(typed)) = (unless.system_said(), unless.last_key())
        {
            if said != Some(false) {
                silence = None;
                continue;
            }
            // Somebody who works in the firmware's menu gets the whole time again with each key.
            if let Some(ago) = typed.filter(|ago| *ago < most) {
                silent.was_broken(ago);
            } else {
                sink.problem(NEVER_SPOKE);
                silence = None;
                stopping.is_ended(Instant::now());
                stop_at_once(child, vmm, control, Instant::now)?;
                continue;
            }
        }
        if stop.swap(false, Ordering::SeqCst) || vmm.for_card_stop.swap(false, Ordering::SeqCst) {
            if stopping.wished() {
                sink.note("Stopping it now.");
                stop_at_once(child, vmm, control, Instant::now)?;
                continue;
            }
            stopping.wish(up, vmm, sink);
        }
        if up {
            stopping.go_on(Instant::now(), vmm, &unless, &SaidUnless { sink, ended: stop });
        }
        thread::sleep(POLL);
    }
}

/// Notes each line the VMM says. The last one comes back at its end, as why it failed if it did.
pub(super) fn words(errors: PipeReader, sink: &Arc<dyn Sink>) -> Receiver<String> {
    let (send, last) = channel();
    let sink = Arc::clone(sink);
    thread::spawn(move || {
        let mut said = String::new();
        each_line(errors, |line| {
            sink.note(line);
            if let Some(line) = line.strip_prefix(PREFIX) {
                said = line.to_owned();
            }
        });
        let _ = send.send(said);
    });
    last
}

/// Each line made printable, as some of what the VMM says is the guest's doing.
#[allow(clippy::disallowed_methods)] // each read is taken to LINE_LIMIT, and a longer line goes on as the next
pub(super) fn each_line(source: impl Read, mut then: impl FnMut(&str)) {
    let (mut source, mut line) = (BufReader::new(source), Vec::new());
    while source.by_ref().take(LINE_LIMIT as u64 + 1).read_until(b'\n', &mut line).is_ok_and(|read| read > 0)
    {
        then(&printable(&line));
        line.clear();
    }
}
