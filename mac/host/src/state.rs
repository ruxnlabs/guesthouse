// SPDX-License-Identifier: GPL-2.0-or-later
//! Where a machine stands, and the moves between states. It is a pure function of the state and
//! an event, so every rule is tested without a process: the agent turns what happens (a request,
//! QEMU answering, QEMU exiting) into events and applies them one at a time.

use guesthouse_state_core::common::State;
use std::fmt;

/// Where a machine stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Stopped,
    /// QEMU is started but has not opened its control socket yet.
    Starting,
    Running,
    /// QEMU holds the guest (QMP `stop`): its processors stand, its memory and devices stay, its
    /// disk writes are flushed. Only this host has it; see `PAUSED`.
    Paused,
    /// The guest was asked to power off, or QEMU is being forced off. `stalled` is set when it
    /// has not gone in time; only then does the card offer Force Off.
    ShuttingDown {
        stalled: bool,
    },
    /// It could not start or it stopped unexpectedly, with a one-line reason.
    Failed {
        reason: String,
    },
}

/// The wire name of a paused machine, and the word it is shown with. It is not one of the shared
/// states (`guesthouse_state_core`): no other host pauses, and the Linux and Windows apps match
/// those states exhaustively. The Mac app reads a state as a string, and one that does not know
/// this name shows the machine as Off.
pub const PAUSED: (&str, &str) = ("paused", "Paused");

impl Status {
    /// The shared state this is, if it is one. The wire name and the word shown come from the
    /// shared crate, so every host says them alike; the reason of a failure stays here, beside
    /// the state. A paused machine is this host's own (`PAUSED`).
    pub fn shared(&self) -> Option<State> {
        Some(match self {
            Status::Stopped => State::Off,
            Status::Starting => State::Starting,
            Status::Running => State::Running,
            Status::Paused => return None,
            Status::ShuttingDown { stalled: false } => State::Stopping,
            Status::ShuttingDown { stalled: true } => State::StoppingStalled,
            Status::Failed { .. } => State::Failed,
        })
    }

    /// The name a state goes by in messages: the shared wire name (`off`, `stopping_stalled`...),
    /// or `paused`.
    pub fn name(&self) -> String {
        match self.shared().map(serde_json::to_value) {
            Some(Ok(serde_json::Value::String(name))) => name,
            Some(_) => String::new(),
            None => PAUSED.0.into(),
        }
    }

    /// The word a state is shown with (Off, Still stopping, Paused...).
    pub fn title(&self) -> &'static str {
        self.shared().map_or(PAUSED.1, State::name)
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Status::Failed { reason } => Some(reason),
            _ => None,
        }
    }

    pub fn stalled(&self) -> bool {
        matches!(self, Status::ShuttingDown { stalled: true })
    }

    /// Whether a QEMU process is, or may be, there.
    pub fn is_alive(&self) -> bool {
        matches!(self, Status::Starting | Status::Running | Status::Paused | Status::ShuttingDown { .. })
    }
}

/// Something that happened to a machine. The first five come from the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Start,
    ShutDown,
    ForceOff,
    /// Hold a running machine (QMP `stop`). A paused one stays paused.
    Pause,
    /// Let a paused machine go on (QMP `cont`). A running one stays running.
    Continue,
    /// QEMU could not be started at all.
    StartRefused {
        reason: String,
    },
    /// QEMU opened its control socket.
    Ready,
    /// QEMU did not open its control socket in time.
    StartTimedOut,
    /// The guest has not gone in time after being asked, or after a force off.
    ShutdownStalled,
    /// The QEMU process is gone. `clean` is an exit with status 0, or one whose status is not
    /// known (a QEMU found again after the agent restarted).
    Exited {
        clean: bool,
        reason: String,
    },
}

/// A request that does not fit where the machine stands, in words for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused(pub String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The state after `event`. What the user asks for that does not fit is refused; what the
/// machinery reports late (QEMU answering after a force off, say) changes nothing.
pub fn next(status: &Status, event: &Event) -> Result<Status, Refused> {
    use Status::*;
    let unchanged = || Ok(status.clone());
    match event {
        Event::Start => match status {
            Stopped | Failed { .. } => Ok(Starting),
            _ => Err(refuse(format!("the machine is {}", words(status)))),
        },
        Event::ShutDown => match status {
            // Continued first, so the guest can hear the power button (`agent::pause`).
            Running | Paused => Ok(ShuttingDown { stalled: false }),
            Starting => Err(refuse("the machine is still starting; use Force Off".into())),
            ShuttingDown { .. } => Err(refuse("the machine is already shutting down".into())),
            Stopped | Failed { .. } => Err(refuse("the machine is not running".into())),
        },
        Event::ForceOff => match status {
            // QMP `quit` ends a held QEMU as well; it is not continued first.
            Starting | Running | Paused | ShuttingDown { .. } => Ok(ShuttingDown { stalled: false }),
            Stopped | Failed { .. } => Err(refuse("the machine is not running".into())),
        },
        Event::Pause => match status {
            Running | Paused => Ok(Paused),
            Starting => Err(refuse("the machine is still starting".into())),
            ShuttingDown { .. } => Err(refuse("the machine is shutting down".into())),
            Stopped | Failed { .. } => Err(refuse("the machine is not running".into())),
        },
        Event::Continue => match status {
            Paused | Running => Ok(Running),
            Starting => Err(refuse("the machine is still starting".into())),
            ShuttingDown { .. } => Err(refuse("the machine is shutting down".into())),
            Stopped | Failed { .. } => Err(refuse("the machine is not running".into())),
        },
        Event::StartRefused { reason } => match status {
            Starting => Ok(Failed { reason: reason.clone() }),
            _ => unchanged(),
        },
        Event::Ready => match status {
            Starting => Ok(Running),
            _ => unchanged(),
        },
        Event::StartTimedOut => match status {
            Starting => Ok(Failed { reason: "QEMU did not open its control socket in time".into() }),
            _ => unchanged(),
        },
        Event::ShutdownStalled => match status {
            ShuttingDown { .. } => Ok(ShuttingDown { stalled: true }),
            _ => unchanged(),
        },
        Event::Exited { clean, reason } => match status {
            Starting => Ok(Failed {
                reason: if reason.is_empty() {
                    "QEMU exited before it was ready".into()
                } else {
                    reason.clone()
                },
            }),
            // A held QEMU that ends (killed, or its graphics process ended) ends as a running one.
            Running | Paused if *clean => Ok(Stopped),
            Running | Paused => Ok(Failed { reason: reason.clone() }),
            // Whatever the status, it went because it was asked to.
            ShuttingDown { .. } => Ok(Stopped),
            Stopped | Failed { .. } => unchanged(),
        },
    }
}

fn refuse(message: String) -> Refused {
    Refused(message)
}

fn words(status: &Status) -> &'static str {
    match status {
        Status::Stopped => "stopped",
        Status::Starting => "already starting",
        Status::Running => "already running",
        Status::Paused => "paused; continue it, shut it down or force it off",
        Status::ShuttingDown { .. } => "shutting down",
        Status::Failed { .. } => "failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Status::*;

    fn exited(clean: bool, reason: &str) -> Event {
        Event::Exited { clean, reason: reason.into() }
    }

    fn failed(reason: &str) -> Status {
        Failed { reason: reason.into() }
    }

    #[test]
    fn a_normal_life() {
        let mut status = Stopped;
        for (event, expected) in [
            (Event::Start, Starting),
            (Event::Ready, Running),
            (Event::ShutDown, ShuttingDown { stalled: false }),
            (exited(true, ""), Stopped),
        ] {
            status = next(&status, &event).unwrap();
            assert_eq!(status, expected);
        }
    }

    #[test]
    fn start_is_for_stopped_and_failed_machines_only() {
        assert_eq!(next(&Stopped, &Event::Start), Ok(Starting));
        assert_eq!(next(&failed("x"), &Event::Start), Ok(Starting));
        for status in [Starting, Running, ShuttingDown { stalled: false }] {
            assert!(next(&status, &Event::Start).is_err());
        }
    }

    #[test]
    fn shut_down_needs_a_running_machine() {
        assert_eq!(next(&Running, &Event::ShutDown), Ok(ShuttingDown { stalled: false }));
        for status in [Stopped, Starting, failed("x"), ShuttingDown { stalled: true }] {
            assert!(next(&status, &Event::ShutDown).is_err(), "{status:?}");
        }
    }

    #[test]
    fn force_off_works_on_anything_alive() {
        for status in [Starting, Running, ShuttingDown { stalled: true }] {
            assert_eq!(next(&status, &Event::ForceOff), Ok(ShuttingDown { stalled: false }));
        }
        assert!(next(&Stopped, &Event::ForceOff).is_err());
        assert!(next(&failed("x"), &Event::ForceOff).is_err());
    }

    #[test]
    fn a_stall_is_only_marked_while_shutting_down() {
        assert_eq!(
            next(&ShuttingDown { stalled: false }, &Event::ShutdownStalled),
            Ok(ShuttingDown { stalled: true })
        );
        assert_eq!(next(&Running, &Event::ShutdownStalled), Ok(Running));
        assert_eq!(next(&Stopped, &Event::ShutdownStalled), Ok(Stopped));
    }

    #[test]
    fn a_failed_start_keeps_its_reason() {
        let refused = Event::StartRefused { reason: "no QEMU".into() };
        assert_eq!(next(&Starting, &refused), Ok(failed("no QEMU")));
        assert_eq!(next(&Starting, &exited(false, "cannot open disk")), Ok(failed("cannot open disk")));
        // Even a clean exit before the machine was up is a failure.
        assert_eq!(next(&Starting, &exited(true, "")), Ok(failed("QEMU exited before it was ready")));
        assert!(matches!(next(&Starting, &Event::StartTimedOut), Ok(Failed { .. })));
    }

    #[test]
    fn exiting_by_itself_is_told_from_a_crash() {
        assert_eq!(next(&Running, &exited(true, "")), Ok(Stopped));
        assert_eq!(
            next(&Running, &exited(false, "QEMU exited with status 3")),
            Ok(failed("QEMU exited with status 3"))
        );
    }

    #[test]
    fn leaving_while_shutting_down_is_a_stop_even_after_a_signal() {
        assert_eq!(next(&ShuttingDown { stalled: true }, &exited(false, "signal 15")), Ok(Stopped));
    }

    #[test]
    fn late_news_changes_nothing() {
        assert_eq!(next(&Stopped, &Event::Ready), Ok(Stopped));
        assert_eq!(next(&Running, &Event::Ready), Ok(Running));
        assert_eq!(next(&Running, &Event::StartTimedOut), Ok(Running));
        assert_eq!(next(&Stopped, &exited(true, "")), Ok(Stopped));
        assert_eq!(next(&failed("x"), &exited(true, "")), Ok(failed("x")));
        let late = Event::StartRefused { reason: "r".into() };
        assert_eq!(next(&Running, &late), Ok(Running));
    }

    #[test]
    fn pause_holds_a_running_machine_and_continue_lets_it_go_on() {
        assert_eq!(next(&Running, &Event::Pause), Ok(Paused));
        assert_eq!(next(&Paused, &Event::Continue), Ok(Running));
    }

    #[test]
    fn a_second_pause_and_a_continue_of_a_running_machine_change_nothing() {
        assert_eq!(next(&Paused, &Event::Pause), Ok(Paused));
        assert_eq!(next(&Running, &Event::Continue), Ok(Running));
    }

    #[test]
    fn pause_and_continue_need_a_machine_that_is_up() {
        for event in [Event::Pause, Event::Continue] {
            for status in [Stopped, Starting, failed("x"), ShuttingDown { stalled: false }] {
                assert!(next(&status, &event).is_err(), "{event:?} {status:?}");
            }
        }
        assert_eq!(next(&Starting, &Event::Pause).unwrap_err().0, "the machine is still starting");
        assert_eq!(next(&Stopped, &Event::Continue).unwrap_err().0, "the machine is not running");
    }

    #[test]
    fn a_paused_machine_shuts_down_and_is_forced_off_but_is_not_started() {
        assert_eq!(next(&Paused, &Event::ShutDown), Ok(ShuttingDown { stalled: false }));
        assert_eq!(next(&Paused, &Event::ForceOff), Ok(ShuttingDown { stalled: false }));
        let refused = next(&Paused, &Event::Start).unwrap_err();
        assert!(refused.0.starts_with("the machine is paused; continue it"), "{refused}");
    }

    #[test]
    fn qemu_ending_while_paused_ends_the_machine_as_if_it_ran() {
        assert_eq!(next(&Paused, &exited(true, "")), Ok(Stopped));
        assert_eq!(next(&Paused, &exited(false, "signal 9")), Ok(failed("signal 9")));
        // What the machinery reports late leaves a paused machine paused.
        for late in [Event::Ready, Event::StartTimedOut, Event::ShutdownStalled] {
            assert_eq!(next(&Paused, &late), Ok(Paused));
        }
    }

    #[test]
    fn a_paused_machine_is_alive_and_has_its_own_name() {
        assert!(Paused.is_alive());
        assert_eq!(Paused.name(), "paused");
        assert_eq!(Paused.title(), "Paused");
        assert_eq!(Paused.shared(), None);
        assert_eq!(Running.shared(), Some(State::Running));
        // Not a shared state: an app reading the shared states would not know it.
        assert!(serde_json::from_str::<State>(r#""paused""#).is_err());
    }

    #[test]
    fn names_and_reasons_for_messages() {
        assert_eq!(ShuttingDown { stalled: true }.name(), "stopping_stalled");
        assert_eq!(ShuttingDown { stalled: false }.name(), "stopping");
        assert_eq!(Stopped.name(), "off");
        assert_eq!(Stopped.title(), "Off");
        assert!(ShuttingDown { stalled: true }.stalled());
        assert!(!Running.stalled());
        assert_eq!(failed("why").reason(), Some("why"));
        assert_eq!(Running.reason(), None);
        assert!(Starting.is_alive() && !Stopped.is_alive() && !failed("x").is_alive());
    }
}
