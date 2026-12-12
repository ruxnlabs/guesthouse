//! A Windows machine that runs on through an update of the app keeps the tools its start brought.
//! Each look names the running machines whose tools may be older than this build's
//! (`running_tools::owed`), and the controller has each brought up to date on a job's thread, once for
//! each run of its VM, as the window never waits for it. A machine whose agent didn't answer, as
//! while Windows restarts, is tried again a minute later. What came of it is in the log, and the
//! machine's line about what its next start brings loses the guest files once it has them. A machine
//! whose tools are a later version than this build is left with them, and the user is told this
//! build is the older one.

use super::refresh::Report;
use super::{App, Message};
use guesthouse_app_core::actions::running_tools::{Kept, keep_running_tools, newer_tools_note};
use guesthouse_app_core::process_stat::Seen;
use guesthouse_app_core::slots;
use guesthouse_app_core::tasks::State;
use std::time::{Duration, Instant};

/// How long a machine whose agent didn't answer waits to be asked again.
pub const ASK_AGAIN: Duration = Duration::from_secs(60);

/// What was tried for a machine: for which run of its VM, and when it may be tried again, if at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tried {
    pub qemu: Seen,
    pub again: Option<Instant>,
}

/// What a job that brought a machine its tools found.
#[derive(Debug)]
pub struct ToolsKept {
    pub id: String,
    pub qemu: Seen,
    pub kept: Kept,
}

impl App {
    /// Starts a job for each machine the look found owed and that has none for this run of its VM.
    pub(super) fn keep_running_tools(&mut self, report: &Report) {
        if self.look_only {
            return;
        }
        let now = Instant::now();
        for id in &report.tools_owed {
            let Some(found) =
                report.statuses.get(id).filter(|found| found.state == State::Running && !found.busy)
            else {
                continue;
            };
            let (Some(slot), Some(qemu)) = (found.slot, found.qemu) else { continue };
            let tried = self.watch.tools_tried.get(id);
            if tried.is_some_and(|tried| tried.qemu == qemu && tried.again.is_none_or(|again| now < again)) {
                continue;
            }
            let Some(machine) = self.entry(id).map(|entry| entry.machine.clone()) else { continue };
            self.watch.tools_tried.insert(id.clone(), Tried { qemu, again: None });
            self.jobs.spawn(format!("guest tools {id}"), move |context| {
                let kept = keep_running_tools(context, &machine, slots::number(slot));
                Message::ToolsKept(ToolsKept { id: machine.id, qemu, kept })
            });
        }
    }

    /// A machine whose agent didn't answer is tried again later, if its VM still runs. One whose tools
    /// are later than this build's is told of.
    pub(super) fn running_tools_kept(&mut self, kept: ToolsKept) {
        if let Kept::Newer(has) = &kept.kept {
            let name = self.entry(&kept.id).map_or(kept.id.clone(), |entry| entry.machine.name.clone());
            self.toast(format!("{name}: {}", newer_tools_note(has)));
            return;
        }
        if kept.kept != Kept::NoAnswer {
            return;
        }
        if let Some(tried) = self.watch.tools_tried.get_mut(&kept.id)
            && tried.qemu == kept.qemu
        {
            tried.again = Some(Instant::now() + ASK_AGAIN);
        }
    }
}
