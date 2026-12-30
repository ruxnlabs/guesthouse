//! One run of one machine, for whoever has something to do with it later or more than once. A slot is any
//! machine's, and a deleted machine's id and disk are the next one's, so neither says that it is still the one
//! that was meant.
//!
//! It is the machine in its folder ([`crate::which_machine`]), while the process that ran its VM at the first look
//! does. That process has its slot's folder among its words, so the slot is the same too. A restart of the guest
//! from inside keeps all of it.

use crate::context::Context;
use crate::machine::Machine;
use crate::process_stat::Seen;
use crate::processes::still_running;
use std::sync::OnceLock;

pub(crate) struct OneRun {
    pub(crate) context: Context,
    pub(crate) machine: Machine,
    vm: OnceLock<Seen>,
}

impl OneRun {
    /// Of the machine as it is at the first [`Self::is_still`].
    pub(crate) fn new(context: Context, machine: Machine) -> Self {
        Self { context, machine, vm: OnceLock::new() }
    }

    /// Whether `vm`, which was just found to run the machine, is the one that did at the first look.
    pub(crate) fn is_still(&self, vm: Option<Seen>) -> bool {
        self.is_the_machine() && vm.is_some_and(|vm| *self.vm.get_or_init(|| vm) == vm)
    }

    /// The same with no look for who runs the machine now, so it takes no time: whether the VM of the first look
    /// is still going.
    pub(crate) fn goes_on(&self) -> bool {
        self.is_the_machine() && self.vm.get().is_some_and(|vm| still_running(&self.context, *vm))
    }

    fn is_the_machine(&self) -> bool {
        let which = self.machine.which();
        which.folder.is_none() || which.is_there(&self.context)
    }
}
