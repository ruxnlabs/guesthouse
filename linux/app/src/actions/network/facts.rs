//! What the Network area's pages need of this PC and of a machine's files, read on a job: nothing in
//! a view-model reads a file or starts a program.

use guesthouse_app_core::agent::share_address;
use guesthouse_app_core::bridge;
use guesthouse_app_core::context::Context;
use guesthouse_app_core::machine::{Kind, Machine};
use guesthouse_app_core::network::{InUse, Mode, lowest_free_port};
use guesthouse_app_core::network_settings::{network_in_use, other_machines};
use guesthouse_app_core::only_through::interface_names;
use guesthouse_app_core::remote_access::{Access, read_access, ssh_problem};
use guesthouse_app_core::remote_view::lan_address;
use guesthouse_app_core::vm_args::passt_installed;

/// What was read, for one machine as it was then.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    /// The bridge and mode it was read for: a change to either reads again at once.
    pub bridge: String,
    pub mode: Option<Mode>,
    pub interfaces: Vec<String>,
    pub passt: bool,
    /// What is wrong with the bridge, for a Bridged machine; what to do, and commands to copy.
    pub bridge_problems: Vec<String>,
    pub bridge_advice: String,
    pub bridge_commands: Option<String>,
    /// Why this build can't put OpenSSH into Windows.
    pub ssh_problem: Option<String>,
    pub access: Access,
    /// A Windows machine from before each machine had its own token, which has none yet.
    pub token_missing: bool,
    /// Where the guest finds the shared folder, by the key it is served under.
    pub share_address: Option<String>,
    /// What a running machine's QEMU uses for its network.
    pub in_use: Option<InUse>,
    /// This PC's address on its network, for Remote View's Address row.
    pub lan: Option<String>,
    /// While a forward is being added: the other machines running, whose forwards it can't take,
    /// and the lowest port a user may listen on (GTK's dialog read both as it was typed in).
    pub beside: Option<(Vec<Machine>, u16)>,
}

impl Facts {
    /// Whether these were read for the machine as it is now.
    pub fn fits(&self, machine: &Machine) -> bool {
        self.bridge == machine.bridge && self.mode == Some(machine.network_mode)
    }
}

pub fn read(context: &Context, machine: &Machine, running: bool, adding: bool) -> Facts {
    let mut facts = Facts {
        bridge: machine.bridge.clone(),
        mode: Some(machine.network_mode),
        interfaces: interface_names(),
        passt: passt_installed(),
        access: read_access(context, machine),
        ssh_problem: ssh_problem(context).map(str::to_owned),
        token_missing: machine.kind == Kind::Windows
            && !machine.installing
            && !machine.token_file(context).exists(),
        // Read, never made here: a job that runs by itself writes nothing in a machine's folder.
        // The key is made when a folder is chosen (`set_folder`) and at a start.
        share_address: std::fs::read_to_string(machine.share_key_file(context))
            .ok()
            .map(|key| share_address(key.trim())),
        in_use: if running { network_in_use(context, machine) } else { None },
        lan: if machine.kind == Kind::Windows {
            lan_address().map(|address| address.to_string())
        } else {
            None
        },
        beside: adding.then(|| (other_machines(context), lowest_free_port())),
        ..Facts::default()
    };
    if machine.network_mode == Mode::Bridged {
        let host = &context.bridge;
        let name = &machine.bridge;
        let interface = host.default_interface();
        let wireless = interface.as_deref().is_some_and(|found| host.is_wireless(found));
        let exists = host.exists(name);
        facts.bridge_problems = host.problems(name);
        facts.bridge_advice = bridge::advice(name, interface.as_deref(), wireless, host.filtered());
        facts.bridge_commands = (exists || (interface.is_some() && !wireless))
            .then(|| host.commands(name, interface.as_deref(), exists));
    }
    facts
}

/// The interfaces a machine can be held to: the host's, and the saved one if the host doesn't have it
/// now, as a VPN that isn't connected. "Any" comes before them in the list shown.
pub fn through_names(facts: Option<&Facts>, saved: &str) -> Vec<String> {
    let mut names = facts.map(|facts| facts.interfaces.clone()).unwrap_or_default();
    if !saved.is_empty() && !names.iter().any(|name| name == saved) {
        names.push(saved.to_owned());
    }
    names
}
