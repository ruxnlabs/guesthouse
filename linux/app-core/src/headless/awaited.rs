//! The way to the agent of a machine that may still be starting, for `--wait`.
//!
//! Which way there is only shows once the machine is up: its `agent.sock` comes with the agent. So the way is found
//! anew before each try, and what can't become better with time is said at once. It is only ever a way to the machine
//! that was asked for: to the one with its folder, and once its VM runs to no other run of it.

use crate::context::Context;
use crate::guest_exec::connect::{
    ConnectError, GuestConnector, GuestPathStyle, GuestStream, WireMode, is_worth_the_wait,
};
use crate::guest_exec::{ended_since, not_running_message};
use crate::machine::{Kind, Machine};
use crate::process_stat::Seen;
use crate::tasks::{State, status_looking};
use guesthouse_guest_exec::ExecError;
use std::cell::{OnceCell, Ref, RefCell};

type Way = Box<dyn GuestConnector>;
type Stream = Result<Box<dyn GuestStream>, ConnectError>;

pub(super) struct AwaitedConnector<'a> {
    context: &'a Context,
    machine: Machine,
    find: Box<dyn Fn(Machine) -> Way + 'a>,
    way: RefCell<Way>,
    /// The process of the VM, from when it was first seen running.
    run: OnceCell<Seen>,
}

impl<'a> AwaitedConnector<'a> {
    /// `find` gives the way as it is at that moment.
    pub(super) fn new(context: &'a Context, machine: Machine, find: impl Fn(Machine) -> Way + 'a) -> Self {
        let way = RefCell::new(find(machine.clone()));
        Self { context, machine, find: Box::new(find), way, run: OnceCell::new() }
    }

    fn way(&self) -> Ref<'_, Way> {
        self.way.borrow()
    }

    /// Nothing of ours is in a plain machine without the Linux GPU, and there is no port for it.
    fn can_have_agent(&self) -> bool {
        self.machine.kind != Kind::Plain || self.machine.own_linux_gpu()
    }

    /// What the machine is doing, or `None` if it isn't the one any more that was asked for.
    fn state(&self) -> Option<State> {
        let which = self.machine.which();
        if which.folder.is_some() && !which.is_there(self.context) {
            return None;
        }
        let found = status_looking(self.context, &self.machine, None, false);
        let is_same = match found.qemu.filter(|_| found.state == State::Running) {
            Some(vm) => *self.run.get_or_init(|| vm) == vm,
            None => true,
        };
        is_same.then_some(found.state)
    }

    /// The second look is for a connection that took its time.
    fn around(&self, connect: impl FnOnce() -> Stream) -> Stream {
        let check = || self.state().map(drop).ok_or_else(|| ended_since(&self.machine.name));
        check()?;
        let stream = connect()?;
        check()?;
        Ok(stream)
    }
}

impl GuestConnector for AwaitedConnector<'_> {
    fn connect(&self) -> Stream {
        self.around(|| self.way().connect())
    }

    /// A way that promises nothing is one of those before `agent.sock` is there.
    fn connect_unprivileged(&self) -> Stream {
        self.around(|| self.way().connect_unprivileged()).map_err(|refused| match refused.error {
            ExecError::PermissionDenied => ConnectError { error: ExecError::AgentUnreachable, ..refused },
            _ => refused,
        })
    }

    /// Before `agent.sock` appears on a starting machine, `way` can temporarily be a v1 fallback.
    /// Translate that into a retryable [`ExecError::AgentUnreachable`] while waiting, while still
    /// refusing stopped machines, dead sockets, or machines that can never have an agent at once.
    fn connect_v2(&self, refusal: &'static str) -> Stream {
        let state = self.state().ok_or_else(|| ended_since(&self.machine.name))?;
        if self.way().wire_mode() != WireMode::V2Broker {
            if self.can_have_agent() && matches!(state, State::Starting | State::Running) {
                return Err(ConnectError { error: ExecError::AgentUnreachable, message: refusal.into() });
            }
            if state != State::Running {
                return Err(ConnectError {
                    error: ExecError::VmNotRunning,
                    message: not_running_message(&self.machine.name, state),
                });
            }
            return Err(ConnectError { error: ExecError::StartFailed, message: refusal.into() });
        }
        self.around(|| self.way().connect_v2(refusal))
    }

    fn path_style(&self) -> GuestPathStyle {
        self.way().path_style()
    }

    fn wire_mode(&self) -> WireMode {
        self.way().wire_mode()
    }

    fn knows_desktop(&self) -> bool {
        self.way().knows_desktop()
    }

    fn before_try(&self) {
        let way = (self.find)(self.machine.clone());
        *self.way.borrow_mut() = way;
    }

    /// With a start under way the VM may have come up since the try. Once it ran, its end is the end of the wait.
    fn may_come(&self, error: ExecError) -> bool {
        let is_worth_it = is_worth_the_wait(error) || error == ExecError::VmNotRunning;
        is_worth_it && self.can_have_agent() && matches!(self.state(), Some(State::Starting | State::Running))
    }
}
