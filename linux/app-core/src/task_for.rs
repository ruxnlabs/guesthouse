//! What a task was launched for, as whoever launched it knew it. A task is given the machine's id, and by the
//! time it runs that can be another machine's, and another VM can be running. So it is told which machine and,
//! if it is only for the VM that was running then, which VM that was, and looks for itself.

use crate::context::Context;
use crate::failure::Result;
use crate::machine::{Machine, id_from_argument, load};
use crate::machine_save::Held;
use crate::process_stat::Seen;
use crate::processes::still_running;
use crate::which_machine::{FolderId, WhichMachine};
use serde::{Deserialize, Serialize};
use std::process::Command;

const VARIABLE: &str = "GUESTHOUSE_TASK_FOR";

/// Nothing is said by a person who runs the task program, nor by an app from before this.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskFor {
    #[serde(default)]
    folder: Option<FolderId>,
    #[serde(default)]
    vm: Option<Seen>,
}

impl TaskFor {
    pub(crate) fn new(machine: &Machine, vm: Option<Seen>) -> Self {
        Self { folder: machine.read_from.0, vm }
    }

    /// What this process was told.
    pub fn from_process() -> Self {
        let said = std::env::var(VARIABLE).unwrap_or_default();
        serde_json::from_str(&said).unwrap_or_default()
    }

    /// Has the task program told of it. Always, as a task that launches another has a word of its own there.
    pub(crate) fn tell(&self, task: &mut Command) -> Result<()> {
        task.env(VARIABLE, serde_json::to_string(self).map_err(std::io::Error::from)?);
        Ok(())
    }

    /// The machine to work on. By now the task's record says that it is at work, and whoever deletes or
    /// changes the machine looks for that with the settings held. So once this had them too, either that is
    /// done, or it waits for this task. Force Off waits for nobody, and is for a machine that is running.
    pub(crate) fn machine(&self, context: &Context, action: &str, given: &str) -> Result<Machine> {
        let which = WhichMachine { id: id_from_argument(context, given)?, folder: self.folder };
        if action != "force" {
            return Held::of(context, &which).map(Held::release);
        }
        which.check(context)?;
        load(context, &which.id)
    }

    /// Whether the VM it is for, if it is for one, is the one in the task's slot, whose pid is `running`.
    pub(crate) fn has_its_vm(&self, context: &Context, running: Option<u32>) -> bool {
        self.vm.is_none_or(|vm| running == Some(vm.pid) && still_running(context, vm))
    }
}

#[cfg(test)]
#[path = "task_for_tests.rs"]
mod tests;
