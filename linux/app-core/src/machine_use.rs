//! What a running machine takes of this PC, from what the kernel counts for its QEMU: processor time,
//! the memory it holds, and what it read from and wrote to storage. A figure that can't be read
//! stays `None`, and a caller shows it as unknown. The card's share is `card_share`'s.

use crate::context::Context;
use std::fs;
use std::time::Duration;

/// The kernel's clock ticks in a second, as `/proc` counts processor time. It is 100 on every Linux
/// this runs on, whatever the kernel's own timer does.
const TICKS_PER_SECOND: f64 = 100.0;
const BYTES_PER_KIB: u64 = 1024;
/// In `stat`, after the program's name: the state is the first field, the time in the program the
/// twelfth and the time in the kernel for it the thirteenth. A guest's own running counts as the first.
const USER_TIME: usize = 11;
const KERNEL_TIME: usize = 12;

/// What the kernel had counted for a process when it was read. They only grow.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    pub cpu_ticks: u64,
    pub memory_bytes: Option<u64>,
    pub read_bytes: Option<u64>,
    pub written_bytes: Option<u64>,
}

/// What a machine took between two readings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Use {
    /// Of the machine's own cores: 100 is every one of them busy. QEMU's own work is in it, so it can
    /// pass 100.
    pub cpu_percent: Option<u32>,
    pub memory_bytes: Option<u64>,
    pub read_per_second: Option<u64>,
    pub written_per_second: Option<u64>,
}

fn cpu_ticks(stat: &str) -> Option<u64> {
    // The name can hold anything, brackets and spaces too.
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    let ticks = |field: usize| fields.get(field)?.parse::<u64>().ok();
    Some(ticks(USER_TIME)? + ticks(KERNEL_TIME)?)
}

/// The number after `name:` in one of `/proc`'s lists of names and values.
fn named(text: &str, name: &str) -> Option<u64> {
    let line = text.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))?;
    line.split_whitespace().next()?.parse().ok()
}

/// Reads the process's counters. `None` if it has gone.
pub fn read(context: &Context, pid: u32) -> Option<Counters> {
    let folder = context.processes.join(pid.to_string());
    let text = |file: &str| fs::read_to_string(folder.join(file)).unwrap_or_default();
    let io = text("io");
    Some(Counters {
        cpu_ticks: cpu_ticks(&text("stat"))?,
        memory_bytes: named(&text("status"), "VmRSS").map(|kib| kib * BYTES_PER_KIB),
        read_bytes: named(&io, "read_bytes"),
        written_bytes: named(&io, "write_bytes"),
    })
}

/// What the machine took from `before` to `now`, `elapsed` apart. With no earlier reading, or one of
/// another process, only what it holds is known.
pub fn between(before: Option<&Counters>, now: &Counters, elapsed: Duration, cores: u32) -> Use {
    let seconds = elapsed.as_secs_f64();
    let before = before.filter(|before| seconds > 0.0 && before.cpu_ticks <= now.cpu_ticks);
    let rate = |before: Option<u64>, now: Option<u64>| {
        let grown = now?.checked_sub(before?)?;
        Some((grown as f64 / seconds).round() as u64)
    };
    Use {
        cpu_percent: before.filter(|_| cores > 0).map(|before| {
            let busy = (now.cpu_ticks - before.cpu_ticks) as f64 / TICKS_PER_SECOND;
            (busy / (seconds * f64::from(cores)) * 100.0).round() as u32
        }),
        memory_bytes: now.memory_bytes,
        read_per_second: before.and_then(|before| rate(before.read_bytes, now.read_bytes)),
        written_per_second: before.and_then(|before| rate(before.written_bytes, now.written_bytes)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Scratch, scratch_context};

    const PID: u32 = 4242;

    fn process(scratch: &Scratch, user: u64, kernel: u64) -> Context {
        let stat = format!("{PID} (qemu (x) y) S 1 2 3 0 -1 0 0 0 0 0 {user} {kernel} 0 0 20 0 45 0 900 1 2");
        scratch.write(&format!("proc/{PID}/stat"), stat);
        let mut context = scratch_context(scratch);
        context.processes = scratch.path("proc");
        context
    }

    #[test]
    fn a_process_is_read_from_what_the_kernel_counts() {
        let scratch = Scratch::new();
        let context = process(&scratch, 700, 50);
        scratch.write(&format!("proc/{PID}/status"), "Name:\tqemu\nVmHWM:\t 9 kB\nVmRSS:\t 2048 kB\n");
        scratch.write(&format!("proc/{PID}/io"), "rchar: 1\nread_bytes: 4096\nwrite_bytes: 8192\n");
        let found = read(&context, PID).unwrap();
        assert_eq!(found.cpu_ticks, 750);
        assert_eq!(found.memory_bytes, Some(2048 * 1024));
        assert_eq!((found.read_bytes, found.written_bytes), (Some(4096), Some(8192)));
    }

    #[test]
    fn what_cant_be_read_stays_unknown_and_a_process_that_has_gone_is_nothing() {
        let scratch = Scratch::new();
        let context = process(&scratch, 1, 2);
        let found = read(&context, PID).unwrap();
        assert_eq!((found.memory_bytes, found.read_bytes, found.written_bytes), (None, None, None));
        assert_eq!(read(&context, PID + 1), None);
    }

    #[test]
    fn the_processor_is_a_share_of_the_machines_own_cores() {
        let before = Counters { cpu_ticks: 1000, ..Counters::default() };
        // Four cores busy for the whole second, of eight.
        let now = Counters { cpu_ticks: 1400, memory_bytes: Some(7), ..Counters::default() };
        let took = between(Some(&before), &now, Duration::from_secs(1), 8);
        assert_eq!(took.cpu_percent, Some(50));
        assert_eq!(took.memory_bytes, Some(7));
        assert_eq!(between(Some(&before), &now, Duration::from_secs(2), 8).cpu_percent, Some(25));
        // QEMU's own threads are counted too.
        let over = Counters { cpu_ticks: 1900, ..Counters::default() };
        assert_eq!(between(Some(&before), &over, Duration::from_secs(1), 8).cpu_percent, Some(113));
    }

    #[test]
    fn storage_is_bytes_a_second_where_both_readings_have_it() {
        let before = Counters { read_bytes: Some(1000), written_bytes: None, ..Counters::default() };
        let now = Counters { read_bytes: Some(5000), written_bytes: Some(9), ..Counters::default() };
        let took = between(Some(&before), &now, Duration::from_secs(2), 4);
        assert_eq!((took.read_per_second, took.written_per_second), (Some(2000), None));
    }

    #[test]
    fn a_first_reading_or_another_process_gives_no_rate() {
        let now =
            Counters { cpu_ticks: 10, memory_bytes: Some(3), read_bytes: Some(1), written_bytes: Some(1) };
        let first = between(None, &now, Duration::from_secs(1), 4);
        assert_eq!(first, Use { memory_bytes: Some(3), ..Use::default() });
        // A machine started again has a new QEMU, whose count begins again.
        let old =
            Counters { cpu_ticks: 5000, read_bytes: Some(0), written_bytes: Some(0), ..Counters::default() };
        assert_eq!(between(Some(&old), &now, Duration::from_secs(1), 4), first);
        assert_eq!(between(Some(&now), &now, Duration::ZERO, 4), first);
    }
}
