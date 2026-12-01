// SPDX-License-Identifier: GPL-2.0-or-later
//! How long the doorbell takes the built program, seen from QEMU's end of the socket: the time
//! QEMU's processor thread waits in `pvg-fwd` before the guest goes on. It plays QEMU and the
//! Windows driver's queue call (a command in a child ring, its position in the ring's descriptor,
//! the ring's id written to the wake register) against Apple's framework, so it is a Mac's. It
//! measures and holds nothing to a number: run it by hand, on a release build, as a debug build
//! is many times slower.
//!
//!   cargo test --release -p guesthouse-pvg-host --test doorbell -- --ignored --nocapture
#![cfg(target_os = "macos")]

mod played;

use played::{ChildRing, Guest, PATIENCE};
use std::time::{Duration, Instant};

/// Times taken, in microseconds, as one line.
fn line(what: &str, mut times: Vec<f64>) -> String {
    times.sort_by(f64::total_cmp);
    let at = |share: f64| times[((times.len() - 1) as f64 * share) as usize];
    let mean = times.iter().sum::<f64>() / times.len() as f64;
    format!(
        "{what:<40} n {:>5}  mean {mean:>7.1}  p50 {:>7.1}  p99 {:>7.1}  max {:>7.1} us",
        times.len(),
        at(0.5),
        at(0.99),
        at(1.0)
    )
}

/// Waits until the device has stamped `stamp` in the child ring.
fn until_stamped(guest: &Guest, ring: &ChildRing, stamp: u32) -> Duration {
    let since = Instant::now();
    while ring.stamped(&guest.memory) != stamp {
        assert_eq!(ring.refused_at(&guest.memory), u32::MAX, "the child ring's command was refused");
        assert!(since.elapsed() < PATIENCE, "stamp {stamp} never came");
        std::hint::spin_loop();
    }
    since.elapsed()
}

/// Rings the doorbell for one command at a time, `rounds` times: the write, and then the stamp.
fn wakes(
    guest: &mut Guest,
    ring: &mut ChildRing,
    rounds: usize,
    number: u32,
    payload: &[u32],
) -> [Vec<f64>; 2] {
    let (mut doorbell, mut done) = (Vec::new(), Vec::new());
    for _ in 0..rounds {
        let stamp = ring.put(&guest.memory, number, payload);
        let since = Instant::now();
        ring.wake(&mut guest.qemu);
        doorbell.push(since.elapsed().as_secs_f64() * 1e6);
        done.push(until_stamped(guest, ring, stamp).as_secs_f64() * 1e6);
    }
    [doorbell, done]
}

#[test]
#[ignore = "a measurement, run by hand"]
fn a_doorbell_s_round_trip() {
    if !played::runnable() {
        return;
    }
    let rounds = std::env::var("DOORBELL_ROUNDS").ok().and_then(|n| n.parse().ok()).unwrap_or(2000);
    let mut guest = played::start(&[]);
    guest.swap();
    let mut lines = Vec::new();

    // A write the guard passes nothing of: the socket and the program's loop alone.
    let mut nothing = Vec::new();
    for _ in 0..rounds {
        let since = Instant::now();
        guest.write_nothing_new();
        nothing.push(since.elapsed().as_secs_f64() * 1e6);
    }
    lines.push(line("write, nothing passed on", nothing));

    // An empty command (30), then a command that names a user task of 4 GiB, as the Windows
    // driver makes them and as each of a game's does: a synchronize of no resources (53).
    let mut ring = guest.define_child(1);
    let [doorbell, done] = wakes(&mut guest, &mut ring, rounds, 30, &[]);
    lines.push(line("wake, empty command: the write", doorbell));
    lines.push(line("wake, empty command: then stamped", done));
    guest.define_user_task(1, 4 << 30);
    let [doorbell, done] = wakes(&mut guest, &mut ring, rounds, 53, &[1, 0]);
    lines.push(line("wake, a 4 GiB task's command: the write", doorbell));
    lines.push(line("wake, a 4 GiB task's command: stamped", done));

    for line in &lines {
        eprintln!("{line}");
    }
}
