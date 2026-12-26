//! What a native start does where `guesthouse-bus-helper` is missing. The start itself goes by this, and so
//! does all that is asked before a machine is made, switched or imported for the native backend.

use super::ports::plugin_tcp_ports;
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::machine::{Kind, Machine};
use crate::network::Mode;
use crate::plugins::planned_ports;

const NOT_ISOLATED: &str = "The native backend needs guesthouse-bus-helper to isolate this machine's network and \
    sound, and it was not found beside guesthouse-vmm. With these settings it starts without the helper only \
    if Start without a jail is on.";

/// The network of a machine that starts without the helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WithoutHelper {
    /// The NAT in `guesthouse-vmm` itself, on Guesthouse-Net.
    OwnNat,
    NoCard,
}

/// What the machine has that the helper is for.
pub(super) struct Wants<'a> {
    pub(super) mode: Mode,
    /// The interface its NAT is held to, or empty.
    pub(super) only_through: &'a str,
    /// Whether a port of the host reaches the guest.
    pub(super) is_reached: bool,
    /// Whether it has something else that runs in a helper, such as sound.
    pub(super) more: bool,
    pub(super) unjailed: bool,
}

impl Wants<'_> {
    /// The VMM's own NAT lets a guest go anywhere, so without the helper it would break the machine's
    /// network settings and not only its isolation. A guest that's to reach nothing and isn't reached
    /// either can do without a card.
    pub(super) fn without_helper(&self) -> Result<WithoutHelper> {
        let network = match self.mode {
            Mode::Nat if self.only_through.is_empty() => Ok(WithoutHelper::OwnNat),
            Mode::Nat => Err(format!("{} as the only way out", self.only_through)),
            Mode::Bridged => Err("the bridge".to_owned()),
            Mode::None if self.is_reached => Err("no internet".to_owned()),
            Mode::None => Ok(WithoutHelper::NoCard),
        };
        let network = network.map_err(|setting| {
            Failure(format!(
                "guesthouse-bus-helper was not found beside guesthouse-vmm; {setting} can't be kept without it."
            ))
        })?;
        if !self.unjailed && (network == WithoutHelper::OwnNat || self.more) {
            return Err(Failure::new(NOT_ISOLATED));
        }
        Ok(network)
    }
}

/// The same for a machine by its settings, before there is a plan for its start.
pub(crate) fn without_helper(context: &Context, machine: &Machine) -> Result<WithoutHelper> {
    let wants = Wants {
        mode: machine.network_mode,
        only_through: machine.only_through.trim(),
        // Windows' agent answers on a port of its own.
        is_reached: machine.kind == Kind::Windows
            || !machine.forwards.is_empty()
            || !plugin_tcp_ports(&planned_ports(context, machine)).is_empty(),
        more: machine.sound || !machine.share.is_empty(),
        unjailed: machine.start_without_jail,
    };
    wants.without_helper()
}
