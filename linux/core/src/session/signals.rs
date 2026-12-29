//! Handlers for what goes out once queues have done their work: signals, events and present tokens.

use super::{Handled, Session, answer_status};
use crate::pending::QueueAction;
use guesthouse_backend::{Backend, GuestMemory};
use guesthouse_messages::Status;
use guesthouse_messages::queue::PresentToken;
use guesthouse_messages::sync::{SignalSharedFence, SignalSyncObject};

impl<B: Backend, M: GuestMemory> Session<B, M> {
    pub(super) fn signal_sync_object(&mut self, message: &[u8], out: &mut Vec<u8>) -> Handled {
        let request = SignalSyncObject::parse(message)?;
        let contexts = request.contexts.iter();
        let mut status = Status::SUCCESS;
        if let Some(event) = request.cpu_event {
            // The guest passes its reference to the host here, so the event must be released.
            status = self.signal_after_queues(contexts, QueueAction::WakeEvent { event, release: 1 });
        } else if self.queues_idle(contexts.clone())
            && !self.has_pending_after(&self.queues_of(contexts.clone()))
        {
            match request.values {
                Some(values) => request
                    .objects
                    .iter()
                    .zip(values.iter())
                    .for_each(|(handle, value)| self.write_fence(handle, value)),
                None => request.objects.iter().for_each(|handle| self.write_fence(handle, 0)),
            }
        } else {
            let values = request.values.map(|values| values.iter().collect::<Vec<_>>());
            let value_of = |index: usize| values.as_ref().map_or(0, |values| values[index]);
            let signals = request.objects.iter().enumerate();
            let signals = signals.map(|(index, handle)| (handle, value_of(index))).collect();
            status = self.signal_after_queues(contexts, QueueAction::WriteFences(signals));
        }
        answer_status(status, out);
        Ok(())
    }

    pub(super) fn signal_shared_fence(&mut self, message: &[u8], out: &mut Vec<u8>) -> Handled {
        let request = SignalSharedFence::parse(message)?;
        log::debug!(
            "signal shared fence {:#x} = {:#x} on context {:#x}",
            request.handle,
            request.value,
            request.context
        );
        let action = QueueAction::WriteFences(vec![(request.handle, request.value)]);
        let status = self.signal_after_queues(std::iter::once(request.context), action);
        answer_status(status, out);
        Ok(())
    }

    /// The guest's compositor learns of a new frame when the token comes back, so it must not come
    /// back before the GPU gets here.
    pub(super) fn present_token(&mut self, message: &[u8], out: &mut Vec<u8>) -> Handled {
        let request = PresentToken::parse(message)?;
        log::debug!("present token {:x?} on context {:#x}", request.token, request.context);
        self.lens_events
            .record(|| crate::SessionEvent::PresentToken { context: request.context, token: request.token });
        let done = QueueAction::PresentDone(request.token);
        if let Err(done) = self.after_queues(std::iter::once(request.context), done) {
            // The compositor waits for every token, whatever the answer here says. One that is early
            // shows a frame that isn't done, and one that never comes stops the screen.
            log::warn!("a present's token goes back early, as too much is waiting for the gpu already");
            self.run_queue_action(done);
        }
        answer_status(Status::SUCCESS, out);
        Ok(())
    }
}
