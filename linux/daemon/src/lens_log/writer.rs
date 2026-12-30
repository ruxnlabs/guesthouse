//! The thread that writes the Lens event log, so a slow disk or a rotation never holds up the message
//! loop, which only puts rows in a queue.
//!
//! It is started once the files are locked, which it then is as well, and before the calls are, which
//! covers every thread there is.

use super::{LensLog, now_ns};
use guesthouse_core::{LENS_EVENT_BUFFER_CAP, StampedEvent, VideoUse, monotonic_ns};
use guesthouse_lens_l0::ROLLUP_WINDOW_NS;
use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How long the end of the daemon waits for what is still in the queue.
const LAST_ROWS: Duration = Duration::from_millis(500);
/// How often a window that no frame ends is looked at.
const LOOK_AT_WINDOW: Duration = Duration::from_nanos(ROLLUP_WINDOW_NS);

enum Row {
    Event(StampedEvent),
    VideoUse(u64, VideoUse),
}

#[derive(Default)]
struct Queue {
    rows: VecDeque<Row>,
    /// Rows that made room for later ones since the thread last looked.
    lost: u32,
    stop: bool,
}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Hands rows to the thread that writes them. Dropping it writes what is left.
pub struct LensWriter {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl LensWriter {
    pub fn start(log: LensLog) -> io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let of_thread = Arc::clone(&shared);
        let thread = thread::Builder::new().name("lens-log".into()).spawn(move || write(&of_thread, log))?;
        Ok(Self { shared, thread: Some(thread) })
    }

    /// Queues rows and returns at once. When the disk is that far behind, the oldest rows go.
    pub fn send(&self, events: Vec<StampedEvent>, video: Option<VideoUse>) {
        if events.is_empty() && video.is_none() {
            return;
        }
        let video = video.map(|video| Row::VideoUse(now_ns(), video));
        let mut queue = self.shared.queue();
        for row in events.into_iter().map(Row::Event).chain(video) {
            if queue.rows.len() >= LENS_EVENT_BUFFER_CAP {
                queue.rows.pop_front();
                queue.lost = queue.lost.saturating_add(1);
            }
            queue.rows.push_back(row);
        }
        drop(queue);
        self.shared.wake.notify_one();
    }
}

impl Drop for LensWriter {
    fn drop(&mut self) {
        self.shared.queue().stop = true;
        self.shared.wake.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn write(shared: &Shared, mut log: LensLog) {
    let mut rows = VecDeque::new();
    loop {
        let (lost, stop) = next_rows(shared, &mut rows, log.rollup.has_frames());
        if lost != 0 {
            log::warn!("the disk is too slow for the lens event log, which goes on without {lost} rows");
            log.rollup.note_dropped(lost);
        }
        let until = stop.then(|| Instant::now() + LAST_ROWS);
        for row in rows.drain(..) {
            if until.is_some_and(|until| Instant::now() >= until) {
                break;
            }
            match row {
                Row::Event(event) => log.write_events(&[event]),
                Row::VideoUse(ts_ns, video) => log.write_video_use_at(ts_ns, video),
            }
        }
        if stop {
            return;
        }
        log.flush_rollup_if_over(monotonic_ns());
    }
}

/// Swaps the queue into `rows` once there is something in it, a window is to be looked at, or it is all over.
/// Gives the number of rows lost since the last time, and whether these are the last.
fn next_rows(shared: &Shared, rows: &mut VecDeque<Row>, window_open: bool) -> (u32, bool) {
    let mut queue = shared.queue();
    while queue.rows.is_empty() && !queue.stop {
        if !window_open {
            queue = shared.wake.wait(queue).unwrap_or_else(PoisonError::into_inner);
            continue;
        }
        let (woken, waited) =
            shared.wake.wait_timeout(queue, LOOK_AT_WINDOW).unwrap_or_else(PoisonError::into_inner);
        queue = woken;
        if waited.timed_out() {
            break;
        }
    }
    std::mem::swap(&mut queue.rows, rows);
    (std::mem::take(&mut queue.lost), queue.stop)
}

#[cfg(test)]
mod tests {
    use super::super::tests::temp_dir;
    use super::super::{DEFAULT_MAX_FILE_BYTES, LENS_EVENTS_FILE};
    use super::*;
    use guesthouse_core::SessionEvent;
    use std::fs;
    use std::path::Path;

    fn frame(number: u64) -> StampedEvent {
        let event = SessionEvent::FrameDone { windows_frame: number, present_time: 0, slot: None };
        StampedEvent { ts_ns: number, mono_ns: monotonic_ns(), event }
    }

    fn rows(folder: &Path) -> Vec<serde_json::Value> {
        let text = fs::read_to_string(folder.join(LENS_EVENTS_FILE)).unwrap();
        text.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    #[test]
    fn frames_before_a_silence_are_written_while_it_lasts() {
        let folder = temp_dir("writer-silence");
        let writer =
            LensWriter::start(LensLog::open(&folder, "vm", DEFAULT_MAX_FILE_BYTES).unwrap()).unwrap();
        for number in 0..5 {
            writer.send(vec![frame(number)], None);
        }
        let until = Instant::now() + Duration::from_secs(20);
        while rows(&folder).is_empty() {
            assert!(Instant::now() < until, "the window is long over");
            thread::sleep(Duration::from_millis(20));
        }
        let written = rows(&folder);
        assert_eq!(
            (&written[0]["data"]["layer"], &written[0]["data"]["count"]),
            (&"rollup".into(), &4.into())
        );
        drop(writer);
        assert_eq!(rows(&folder).len(), 1);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn what_is_queued_at_the_end_is_written_in_order() {
        let folder = temp_dir("writer-end");
        let writer =
            LensWriter::start(LensLog::open(&folder, "vm", DEFAULT_MAX_FILE_BYTES).unwrap()).unwrap();
        let fault = SessionEvent::GpuFault { space: Some(7), stopped: true };
        let fault = StampedEvent { event: fault, ..frame(3) };
        writer.send(vec![frame(1), frame(2), fault], Some(VideoUse { on_card: 9, spilled: 0, cap: None }));
        drop(writer);
        let kinds: Vec<_> =
            rows(&folder).iter().map(|row| row["kind"].as_str().unwrap().to_owned()).collect();
        assert_eq!(kinds, ["gpu.present", "gpu.fault", "gpu.vram"]);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_full_queue_keeps_the_latest_rows_and_counts_the_others() {
        let shared = Arc::new(Shared::default());
        let writer = LensWriter { shared: Arc::clone(&shared), thread: None };
        let all = LENS_EVENT_BUFFER_CAP as u64 + 5;
        writer.send((0..all).map(frame).collect(), None);
        let mut rows = VecDeque::new();
        assert_eq!(next_rows(&shared, &mut rows, false), (5, false));
        assert_eq!(rows.len(), LENS_EVENT_BUFFER_CAP);
        assert!(matches!(rows[0], Row::Event(StampedEvent { ts_ns: 5, .. })));
    }
}
