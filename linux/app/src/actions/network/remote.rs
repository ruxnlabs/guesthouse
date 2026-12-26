//! Remote View's actions and looks, as GTK's `settings/remote_view.rs` asks the core: each call on a
//! job of its own, as it may take as long as the guest does. An answer is the state as it is after.

use crate::app::{App, Message};
use guesthouse_app_core::context::Context;
use guesthouse_app_core::machine::{Kind, Machine, load_known};
use guesthouse_app_core::remote_view as rv;
use guesthouse_remote_view_core::share::{PAIRING_SECONDS, ShareInfo};
use guesthouse_ui::areas::network::RemoteViewAction;
use std::collections::HashMap;
use std::time::Instant;

use super::NetworkMsg;

/// What the area keeps of one machine's Remote View.
#[derive(Debug, Default)]
pub struct ViewState {
    pub info: Option<ShareInfo>,
    /// The machine's switch, as last said or as just turned.
    pub allowed: bool,
    pub looking: bool,
    /// Counts what was asked, so a look begun before an answer isn't taken over it.
    pub epoch: u64,
    /// Devices a person opened or closed, by fingerprint.
    pub expanded: HashMap<String, bool>,
    /// The device whose Remove asks again.
    pub confirm: Option<String>,
    /// The code of the device that waits, and when it was first seen, to count its time down.
    pub pending_seen: Option<(String, Instant)>,
}

/// A look's or an ask's answer.
pub struct Viewed {
    id: String,
    epoch: u64,
    look: bool,
    allowed: Option<bool>,
    /// The switch as it was, put back when turning it was refused.
    revert: Option<bool>,
    result: Result<ShareInfo, String>,
}

fn windows(app: &App) -> Option<Machine> {
    app.current().map(|entry| entry.machine.clone()).filter(|machine| machine.kind == Kind::Windows)
}

/// Looks at the current Windows machine's Remote View, unless a look is under way.
pub fn look(app: &mut App) {
    let Some(machine) = windows(app) else { return };
    let state = app.areas.network.views.entry(machine.id.clone()).or_default();
    if state.looking {
        return;
    }
    state.looking = true;
    let (which, id, epoch) = (machine.which(), machine.id, state.epoch);
    app.jobs.spawn(format!("remote view {id}"), move |context| {
        let looked = load_known(context, &which)
            .map(|machine| (rv::allowed(context, &machine), rv::info(context, &machine)));
        let (allowed, result) = match looked {
            Ok((allowed, info)) => (Some(allowed), Ok(info)),
            Err(failure) => (None, Err(failure.0)),
        };
        Message::Network(NetworkMsg::Viewed(Box::new(Viewed {
            id,
            epoch,
            look: true,
            allowed,
            revert: None,
            result,
        })))
    });
}

fn ask(
    app: &mut App,
    id: &str,
    revert: Option<bool>,
    call: impl FnOnce(&Context, &Machine) -> guesthouse_app_core::Result<ShareInfo> + Send + 'static,
) {
    let state = app.areas.network.views.entry(id.to_owned()).or_default();
    state.epoch += 1;
    let (id, epoch) = (id.to_owned(), state.epoch);
    let which = app.which(&id);
    app.jobs.spawn(format!("remote view ask {id}"), move |context| {
        let result = load_known(context, &which)
            .and_then(|machine| call(context, &machine))
            .map_err(|failure| failure.0);
        Message::Network(NetworkMsg::Viewed(Box::new(Viewed {
            id,
            epoch,
            look: false,
            allowed: None,
            revert,
            result,
        })))
    });
}

pub fn act(app: &mut App, machine: &Machine, action: RemoteViewAction) {
    if machine.kind != Kind::Windows {
        return;
    }
    let id = machine.id.as_str();
    let state = app.areas.network.views.entry(id.to_owned()).or_default();
    match action {
        RemoteViewAction::Allow(on) => {
            state.allowed = on;
            ask(app, id, Some(!on), move |context, machine| rv::share(context, machine, on, false, None));
        }
        RemoteViewAction::OpenPairing => {
            ask(app, id, None, |context, machine| {
                rv::share(context, machine, true, true, Some(PAIRING_SECONDS))
            });
        }
        RemoteViewAction::ClosePairing => ask(app, id, None, rv::pair_close),
        RemoteViewAction::Accept => ask(app, id, None, rv::pair_accept),
        RemoteViewAction::Decline => ask(app, id, None, rv::pair_decline),
        RemoteViewAction::Expand(fingerprint) => {
            let count = state.info.as_ref().map_or(0, |info| info.devices.len());
            let open = state.expanded.get(&fingerprint).copied().unwrap_or(count <= OPEN_UP_TO);
            state.expanded.insert(fingerprint, !open);
        }
        RemoteViewAction::Permission { fingerprint, what, on } => {
            ask(app, id, None, move |context, machine| {
                rv::device_allow(context, machine, &fingerprint, &what, on)
            });
        }
        RemoteViewAction::AskRemove(fingerprint) => state.confirm = Some(fingerprint),
        RemoteViewAction::CancelRemove => state.confirm = None,
        RemoteViewAction::Remove(fingerprint) => {
            state.confirm = None;
            ask(app, id, None, move |context, machine| rv::device_revoke(context, machine, &fingerprint));
        }
        // remoteman's host has one viewer at a time, so disconnecting drops whoever is connected.
        RemoteViewAction::Disconnect(_) => ask(app, id, None, rv::device_drop),
    }
}

/// A list of this many devices or fewer starts with each device open, as GTK's.
pub const OPEN_UP_TO: usize = 3;

pub fn took(app: &mut App, viewed: Viewed) {
    let state = app.areas.network.views.entry(viewed.id).or_default();
    if viewed.look {
        state.looking = false;
        // Something was asked since the look began: its answer is newer.
        if viewed.epoch != state.epoch {
            return;
        }
    }
    match viewed.result {
        Ok(info) => {
            if let Some(allowed) = viewed.allowed {
                state.allowed = allowed;
            }
            let code = info.pending.as_ref().map(|pending| pending.code.clone());
            match code {
                Some(code) if state.pending_seen.as_ref().is_none_or(|(seen, _)| *seen != code) => {
                    state.pending_seen = Some((code, Instant::now()));
                }
                Some(_) => {}
                None => state.pending_seen = None,
            }
            state.info = Some(info);
        }
        Err(problem) => {
            if let Some(allowed) = viewed.revert {
                state.allowed = allowed;
            }
            app.problem(problem);
        }
    }
}
