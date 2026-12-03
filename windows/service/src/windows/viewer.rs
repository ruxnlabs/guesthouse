//! A machine's screen in Guesthouse's own viewer: the service connects the guest's screen socket
//! (a Linux guest's presenter or a Windows guest's display driver, on `wire::GUEST_PORT`) and a
//! Windows guest's session helper (`wire::SESSION_PORT`), then starts `guesthouse-viewer.exe`,
//! which is beside the service, in the user's session with the rights it needs and no more
//! ([`super::session`]), and hands it the sockets, as it may not connect to a VM itself.

use std::time::Duration;

use guesthouse_frames_core::wire::{GUEST_PORT, SESSION_PORT};
use guesthouse_hcs::hvsock::handoff::Handoff;
use guesthouse_hcs::hvsock::{HvStream, parse_guid};
use guesthouse_hcs::system::ComputeSystem;

use super::session;

/// The viewer's program, beside the service's.
const VIEWER: &str = "guesthouse-viewer.exe";
/// How long the guest's screen may take to answer. A guest without one doesn't answer at all.
const SCREEN_PATIENCE: Duration = Duration::from_secs(3);
/// How long a Windows guest's helper may take; a Linux guest has none.
const HELPER_PATIENCE: Duration = Duration::from_millis(500);
/// How long the service keeps its own copies of the sockets: the viewer makes its copies as it
/// starts, and a socket handed over closes if every copy has gone before then.
const KEPT: Duration = Duration::from_secs(30);

/// Shows the running machine HCS knows by `id` in a viewer of its own, titled `name`; a Linux
/// guest's viewer has the user's whole token ([`session::start_viewer`]).
pub fn open(id: &str, name: &str, linux: bool) -> Result<(), String> {
    let machine = ComputeSystem::open(id).ok_or_else(|| format!("{name} isn't running."))?;
    let properties =
        machine.properties().map_err(|error| format!("{name}'s runtime ID can't be read: {error}"))?;
    let vm = parse_guid(&properties.runtime_id)
        .ok_or_else(|| format!("HCS gave {name} the runtime ID {:?}.", properties.runtime_id))?;
    let screen = HvStream::connect(vm, GUEST_PORT, SCREEN_PATIENCE).map_err(|_| {
        format!("{name}'s guest has no screen for Guesthouse's viewer yet: its display driver or presenter didn't answer.")
    })?;
    let helper = HvStream::connect(vm, SESSION_PORT, HELPER_PATIENCE).ok();
    let program = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join(VIEWER)))
        .filter(|program| program.is_file())
        .ok_or_else(|| format!("Guesthouse's viewer ({VIEWER}) isn't beside the service."))?;
    let name_owned = name.to_owned();
    let given = (screen.clone(), helper.clone());
    session::start_viewer(&program, &[], linux, move |pid| {
        let shared = |stream: &HvStream| {
            stream.share_with(pid).map_err(|error| format!("handing a socket over: {error}"))
        };
        let handoff = Handoff {
            vm,
            name: name_owned,
            screen: shared(&given.0)?,
            helper: given.1.as_ref().map(shared).transpose()?,
        };
        Ok(handoff.encode())
    })?;
    std::thread::spawn(move || {
        std::thread::sleep(KEPT);
        drop((screen, helper));
    });
    Ok(())
}
