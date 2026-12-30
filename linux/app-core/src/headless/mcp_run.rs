//! The run of a machine that `mcp-screen` or `mcp-pair` was started for. `ruxn-mcp` keeps such a helper for many
//! requests, and the machine can be turned off between two of them. Whatever has its slot, its id or its name then
//! may be a machine that nobody let MCP use, so each request is for that run or it is refused, and what the
//! machine's user allows is read anew each time.

use super::mcp_agent::may_use;
use super::mcp_tries::{NoMore, look_again};
use crate::context::Context;
use crate::failure::{Failure, Result as Outcome};
use crate::machine::Machine;
use crate::monitor::{Command, ask_same_vm};
use crate::one_run::OneRun;
use crate::own_socket::Full;
use crate::process_stat::Seen;
use crate::processes::running_machine;
use crate::slots;
use crate::vmm_control::InputSessions;
use guesthouse_daemon::slot::Slot;
use guesthouse_mcp_core::wire::RpcError;
use serde_json::Value;
use std::path::PathBuf;

pub(super) struct HeldRun {
    run: OneRun,
    vm: Seen,
    slot: Slot,
    /// To this VM alone, so no key that goes to it is ever sent to the next one.
    native_input: InputSessions,
}

impl HeldRun {
    /// The run that there is now.
    pub(super) fn of(context: &Context, machine: &Machine) -> Outcome<Self> {
        if !machine.allow_mcp {
            return Err(Failure(format!(
                "MCP control is off for '{}'. Enable \"Allow MCP control\" in Guesthouse.",
                machine.name
            )));
        }
        let run = OneRun::new(context.clone(), machine.clone());
        let found = running_machine(context, machine).map(|(slot, qemu)| (slots::number(slot), qemu.seen));
        let Some((slot, vm)) = found.filter(|(_, vm)| run.is_still(Some(*vm))) else {
            return Err(Failure(format!("{} is not running.", machine.name)));
        };
        Ok(Self { run, vm, slot, native_input: InputSessions::new() })
    }

    pub(super) fn context(&self) -> &Context {
        &self.run.context
    }

    pub(super) fn machine(&self) -> &Machine {
        &self.run.machine
    }

    pub(super) fn slot(&self) -> Slot {
        self.slot
    }

    pub(super) fn folder(&self) -> PathBuf {
        self.context().run_folder(Some(self.slot))
    }

    /// A word that no other run of any machine has while this PC is on.
    pub(super) fn word(&self) -> String {
        format!("{} {} {}", self.machine().id, self.vm.pid, self.vm.started)
    }

    /// Whether the VM is still going, whatever its user allows by now. While it is, so is its slot its own, and
    /// what is found in the slot's folder is its.
    pub(super) fn goes_on(&self) -> bool {
        self.run.goes_on()
    }

    /// Whether the process with this pid is the VM.
    pub(super) fn is_vm(&self, pid: u32) -> bool {
        pid == self.vm.pid && self.goes_on()
    }

    /// Whether something may still be asked of it.
    pub(super) fn look(&self) -> Result<(), NoMore> {
        if !self.goes_on() {
            return Err(NoMore::Ended);
        }
        look_again(self.context(), self.machine(), &may_use)
    }

    /// The same before anything of a request was done, or before what came of it is given out.
    pub(super) fn check(&self) -> Result<(), RpcError> {
        self.look().map_err(|why| self.refusal(why, 0))
    }

    /// Why a request ends here, of which this many steps were sent.
    pub(super) fn refusal(&self, why: NoMore, sent: usize) -> RpcError {
        let done = match sent {
            0 => "Nothing was sent or shown.".to_owned(),
            1 => "One step of the input had been sent, and nothing after it.".to_owned(),
            _ => format!("{sent} steps of the input had been sent, and nothing after them."),
        };
        match why {
            NoMore::Refused(refusal) => RpcError::denied(format!("{} {done}", refusal.message)),
            NoMore::Ended => {
                let said =
                    format!("{} was turned off after its screen was opened. {done}", self.machine().name);
                if sent == 0 { RpcError::ended(said) } else { RpcError::transport(said) }
            }
        }
    }

    /// `why` something failed, or that the machine was turned off meanwhile, which explains it.
    pub(super) fn or_ended(&self, why: RpcError) -> RpcError {
        if self.goes_on() {
            return why;
        }
        RpcError::transport(format!(
            "{} was turned off meanwhile, and nobody knows how much of it arrived.",
            self.machine().name
        ))
    }

    /// Asks its own monitor, and no other VM's in its place.
    pub(super) fn ask(&self, command: &Command) -> Option<Value> {
        ask_same_vm(self.context(), Some(self.slot), self.vm, command, Full::Wait, &self.native_input)
    }
}
