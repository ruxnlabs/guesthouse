//! The backend's side of video work on the card's video ring: see [`crate::video`].

use crate::space_vm::GuestFence;
use crate::submit::Ib;
use crate::{
    AmdBackend, PreparedVideo, copy_video_commands, read_guest_commands, traffic, video_close,
    write_retired_video_fences,
};
use guesthouse_backend::{BackendError, Doorbell, HostServices, SpaceId, Work, WorkStart};
use std::io;
use std::os::fd::AsRawFd;
use std::time::Instant;

impl AmdBackend {
    /// Gets a guest's video work ready for the card's video ring, without waiting for anything: its
    /// command buffers are copied into a free place of the space's video buffer, as the ring is
    /// never given the guest's own (see [`video_ib`] for why), and its doorbell sends them. The
    /// host writes the queue's fence once the kernel says the run has retired: see
    /// [`Self::write_video_fences`].
    pub(crate) fn start_video(&mut self, work: &Work<'_>, ibs: &[Ib]) -> WorkStart {
        let card = self.device.info();
        let (start_alignment, alignment) = (card.ib_alignment.video.start, card.va_alignment);
        let Some(space) = self.spaces.get_mut(&work.space) else {
            log::warn!("video work for a space that isn't here");
            return WorkStart::QueueFailed;
        };
        let copied = &mut self.video_commands;
        let read = |ib: &Ib, room: &mut [u32]| read_guest_commands(&self.memory, &space.vm, ib, room);
        let run =
            traffic::VideoRun { queue: work.queue, fence_value: Some(work.fence_value), space: work.space };
        if let Err(error) = copy_video_commands(ibs, start_alignment, copied, read) {
            log::warn!("video work on queue {:#x} not run: {error}", work.queue);
            traffic::video_sent(run, &[], &Err(error));
            return WorkStart::QueueFailed;
        }
        traffic::video_commands(work, copied);
        let slot = match space.vm.place_video(alignment, copied) {
            Ok(Some(slot)) => slot,
            // Every place's run is still on the card, so the submission comes again shortly.
            Ok(None) => return WorkStart::Busy,
            Err(error) => {
                log::warn!("video work on queue {:#x} not run: {error}", work.queue);
                traffic::video_sent(run, &[], &Err(error));
                return WorkStart::QueueFailed;
            }
        };
        let seen = video_close::Seen::of(work.queue, work.space, copied);
        let fence = GuestFence { queue: work.queue, address: work.fence, value: work.fence_value };
        let prepared = PreparedVideo {
            space: work.space,
            slot,
            runs: copied.runs_in(slot),
            fence,
            seen,
            rest_said: false,
        };
        let doorbell = self.new_id();
        self.prepared_video.insert(doorbell, prepared);
        WorkStart::Started { doorbell, work: 1 }
    }

    /// Sends a prepared video run, unless the engine is to rest before it: see [`video_close`].
    /// Resting, the doorbell is refused until the rest is over, and the core rings it again then,
    /// holding back only the queue's later work. The rest is worked out again at that ring, as the
    /// engine may have had work meanwhile.
    pub(crate) fn ring_video(
        &mut self,
        doorbell: u64,
        mut run: PreparedVideo,
    ) -> Result<Doorbell, BackendError> {
        let now = Instant::now();
        let queue = run.fence.queue;
        if let (Some(seen), Some(watch)) = (&run.seen, &mut self.video_close)
            && seen.starts()
        {
            let mut busy = false;
            for space in self.spaces.values_mut() {
                let (on_card, last_retired) = space.vm.video_state(now);
                busy |= on_card;
                if let Some(at) = last_retired {
                    watch.worked(at);
                }
            }
            let rest = watch.rest_before(seen, now, busy);
            if !rest.is_zero() {
                if !std::mem::replace(&mut run.rest_said, true) {
                    log::info!("amd video: resting {rest:?} before the session of queue {queue:#x}");
                }
                self.prepared_video.insert(doorbell, run);
                return Ok(Doorbell::NotBefore(now + rest));
            }
        }
        let Some(space) = self.spaces.get_mut(&run.space) else {
            return Err(BackendError::new("the run's address space has closed"));
        };
        let wake = self.video_wake.as_ref().map(AsRawFd::as_raw_fd);
        let sent = space.vm.send_video(run.slot, &run.runs, queue, Some(run.fence), wake, now);
        let named = traffic::VideoRun { queue, fence_value: Some(run.fence.value), space: run.space };
        match sent {
            Ok(()) => {
                traffic::video_sent(named, &run.runs, &Ok(()));
                if let Some(start) = run.seen.as_ref().and_then(|seen| self.video_starts.sent(seen)) {
                    log::info!(
                        "amd video session queue={queue:#x} session_info={:#x} context={:#x} context_before={} \
                         same_context={}",
                        start.session,
                        start.context,
                        start.before.map_or_else(|| "-".to_string(), |before| format!("{before:#x}")),
                        if start.same_as_before() { "yes" } else { "no" },
                    );
                }
                if let Some(watch) = &mut self.video_close {
                    watch.reached(run.seen, now);
                }
                Ok(Doorbell::Rung)
            }
            // amdgpu refuses a submission while pages it lists are moving, and takes it later.
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                self.prepared_video.insert(doorbell, run);
                Ok(Doorbell::NotYet)
            }
            Err(error) => {
                space.vm.drop_video_slot(run.slot);
                let why = format!("video: {error}");
                traffic::video_sent(named, &run.runs, &Err(error));
                Err(BackendError::new(why))
            }
        }
    }

    /// Writes the fence of each video run the kernel has retired, as the video ring writes none.
    /// A fence already past the run's value, as when the core gave up waiting for it, is left.
    pub(crate) fn write_video_fences(&mut self, host: &mut dyn HostServices, now: Instant) {
        for space in self.spaces.values_mut() {
            let retired = space.vm.take_retired_video(now);
            if retired.is_empty() {
                continue;
            }
            if let Some(watch) = &mut self.video_close {
                watch.worked(now);
            }
            write_retired_video_fences(host, &retired);
        }
    }

    /// Closes the encode session a queue has left open in the firmware, if the daemon was asked to:
    /// see [`video_close`]. The firmware reads the session's buffer to close it, so one that is no
    /// longer mapped is left alone: a fault there would cost every program on the card a reset. The
    /// closing commands are sent and not waited for.
    pub(crate) fn close_video_session(&mut self, queue: u32) {
        let Some(watch) = &mut self.video_close else { return };
        let Some((space_id, session)) = watch.take(queue) else { return };
        if !watch.closes() {
            return;
        }
        let Some(space) = self.spaces.get_mut(&space_id) else { return };
        if !space.vm.covers(session.address(), video_close::SESSION_BYTES) {
            log::warn!(
                "amd video: queue {queue:#x} left a session open whose buffer at {:#x} is no longer mapped, so \
                 it isn't closed",
                session.address()
            );
            return;
        }
        let card = self.device.info();
        let commands = video_close::close_commands(&session);
        let copied = &mut self.video_commands;
        copied.clear();
        let Ok(room) = copied.place(size_of_val(&commands) as u32, card.ib_alignment.video.start) else {
            return;
        };
        room.copy_from_slice(&commands);
        let slot = match space.vm.place_video(card.va_alignment, copied) {
            Ok(Some(slot)) => slot,
            Ok(None) => {
                log::warn!(
                    "amd video: the session of queue {queue:#x} isn't closed, as every place for video \
                     commands in its space is still on the card"
                );
                return;
            }
            Err(error) => {
                log::warn!("amd video: the session of queue {queue:#x} isn't closed: {error}");
                return;
            }
        };
        let now = Instant::now();
        let runs = copied.runs_in(slot);
        let wake = self.video_wake.as_ref().map(AsRawFd::as_raw_fd);
        let sent = space.vm.send_video(slot, &runs, queue, None, wake, now);
        log::info!(
            "amd video close queue={queue:#x} session_info={:#x} context={} task={} {}",
            session.address(),
            session.context.map_or_else(|| "-".to_string(), |context| format!("{context:#x}")),
            session.task.wrapping_add(1),
            match &sent {
                Ok(()) => "sent".to_string(),
                Err(error) => format!("not-sent why=\"{error}\""),
            }
        );
        match sent {
            Ok(()) => watch.reached(None, now),
            Err(_) => space.vm.drop_video_slot(slot),
        }
    }

    /// Takes as ended every session whose context buffer the guest has freed, and closes it if the
    /// daemon was asked to. Called when a guest's driver says a video session is over, which it
    /// says after freeing that buffer and without saying which of the firmware's sessions it was.
    pub(crate) fn end_video_sessions_without_context(&mut self) {
        let Some(watch) = &self.video_close else { return };
        let spaces = &self.spaces;
        let mapped =
            |space: SpaceId, context: u64| spaces.get(&space).is_some_and(|space| space.vm.holds(context, 1));
        for queue in watch.ended(mapped) {
            log::debug!("amd video: the session of queue {queue:#x} has ended");
            self.close_video_session(queue);
        }
    }
}
