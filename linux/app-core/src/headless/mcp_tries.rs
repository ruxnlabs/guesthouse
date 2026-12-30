//! What a machine allows `mcp-agent`, looked at again for each try. While the guest's agent makes way for the next
//! one a request can wait for as long as 40 seconds, in which its user may have taken a permission back. `mcp-screen`
//! stays for many requests, and looks again for each ([`super::mcp_run`]).

use super::mcp_agent::Refusal;
use crate::context::Context;
use crate::guest_exec::{ConnectError, GuestConnector, GuestPathStyle, GuestStream, WireMode, ended_since};
use crate::machine::{Machine, load};
use guesthouse_guest_exec::ExecError;
use std::cell::RefCell;
use std::result::Result;
use std::time::Duration;

/// Why nothing more is asked of a machine.
pub(super) enum NoMore {
    /// It has gone, or its user put another one in its place.
    Ended,
    Refused(Refusal),
}

/// Whether the machine is still there and `allows` still says so of its settings.
pub(super) fn look_again(
    context: &Context,
    machine: &Machine,
    allows: &dyn Fn(&Machine) -> Result<(), Refusal>,
) -> Result<(), NoMore> {
    match load(context, &machine.id) {
        Ok(now) if !now.which().is_another(&machine.which()) => allows(&now).map_err(NoMore::Refused),
        Err(_) if machine.which().is_there(context) => Err(NoMore::Refused(Refusal::denied(
            "This machine's settings can't be read any more, so nothing was done.",
        ))),
        _ => Err(NoMore::Ended),
    }
}

/// Leads to the guest of the machine that was asked for, as long as `allows` says so of its settings.
pub(super) struct EachTry<'a> {
    pub(super) context: &'a Context,
    pub(super) machine: Machine,
    pub(super) to_guest: Box<dyn GuestConnector + 'a>,
    pub(super) allows: &'a dyn Fn(&Machine) -> Result<(), Refusal>,
    /// Why the last try wasn't made.
    pub(super) refused: RefCell<Option<Refusal>>,
}

impl EachTry<'_> {
    fn look(&self) -> Result<(), ConnectError> {
        let refusal = match look_again(self.context, &self.machine, self.allows) {
            Ok(()) => return Ok(()),
            Err(NoMore::Ended) => return Err(ended_since(&self.machine.name)),
            Err(NoMore::Refused(refusal)) => refusal,
        };
        let message = refusal.message.clone();
        *self.refused.borrow_mut() = Some(refusal);
        Err(ConnectError { error: ExecError::PermissionDenied, message })
    }

    /// The second look is for a connection that took its time.
    fn around(
        &self,
        connect: impl FnOnce() -> Result<Box<dyn GuestStream>, ConnectError>,
    ) -> Result<Box<dyn GuestStream>, ConnectError> {
        self.look()?;
        let stream = connect()?;
        self.look()?;
        Ok(stream)
    }
}

impl GuestConnector for EachTry<'_> {
    fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        self.around(|| self.to_guest.connect())
    }

    fn connect_unprivileged(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        self.around(|| self.to_guest.connect_unprivileged())
    }

    fn connect_v2(&self, refusal: &'static str) -> Result<Box<dyn GuestStream>, ConnectError> {
        self.around(|| self.to_guest.connect_v2(refusal))
    }

    fn path_style(&self) -> GuestPathStyle {
        self.to_guest.path_style()
    }

    fn wire_mode(&self) -> WireMode {
        self.to_guest.wire_mode()
    }

    fn knows_desktop(&self) -> bool {
        self.to_guest.knows_desktop()
    }

    fn before_try(&self) {
        self.to_guest.before_try();
    }

    fn may_come(&self, error: ExecError) -> bool {
        self.to_guest.may_come(error)
    }

    fn may_ask_again(&self, since: Duration) -> bool {
        self.to_guest.may_ask_again(since)
    }
}
