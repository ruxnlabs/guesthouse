//! What an agent asks of the guest itself, not of its screen: text for its clipboard, and a size
//! for its screen. Both go to the helpers a viewer uses, through the guest's agent. A helper a
//! viewer already started is used as it is; one is started only when none answers, since a start
//! ends the helper of the same name first. They are left running when the agent is done: a viewer
//! opened since may be using them, and the next start ends a leftover anyway.

use crate::agent::{
    MOST_CLIPBOARD_TEXT, Sized, size_guest_screen, start_guest_clipboard, start_guest_window_size,
    write_guest_clipboard,
};
use crate::context::Context;
use crate::display::machine_modes;
use crate::machine::{Kind, Machine};
use guesthouse_daemon::slot::Slot;
use guesthouse_mcp_core::wire::RpcError;

fn windows_only(machine: &Machine, what: &str) -> Result<(), RpcError> {
    match machine.kind {
        Kind::Linux => Err(RpcError::unsupported(format!("{what} is not available for a Linux guest yet"))),
        _ => Ok(()),
    }
}

pub(super) fn set_clipboard(
    context: &Context,
    machine: &Machine,
    slot: Slot,
    text: &str,
) -> Result<(), RpcError> {
    windows_only(machine, "the clipboard")?;
    if text.len() > MOST_CLIPBOARD_TEXT {
        return Err(RpcError::invalid(format!("clipboard text is over {MOST_CLIPBOARD_TEXT} bytes")));
    }
    let write = || write_guest_clipboard(context, machine, text, Some(slot)).unwrap_or(false);
    if write() {
        return Ok(());
    }
    match start_guest_clipboard(context, machine, Some(slot)) {
        Ok(true) if write() => Ok(()),
        Ok(true) => {
            Err(RpcError::transport("the guest's clipboard helper started and did not take the text"))
        }
        Ok(false) => Err(RpcError::transport(
            "the guest's clipboard helper did not start: nobody is signed in, or the guest's agent is not up",
        )),
        Err(e) => Err(RpcError::transport(format!("the guest's clipboard helper: {e}"))),
    }
}

/// The size the guest's screen took, which is the one asked for or an error saying why not.
pub(super) fn size_screen(
    context: &Context,
    machine: &Machine,
    slot: Slot,
    (width, height): (u32, u32),
    hz: Option<u32>,
) -> Result<(u32, u32), RpcError> {
    windows_only(machine, "a screen size")?;
    let modes = machine_modes(context, machine)
        .ok_or_else(|| RpcError::unsupported("the display driver's list of modes was not found"))?;
    let hz = hz.unwrap_or(machine.refresh_hz);
    // The helper adds the size to the driver's own list if Windows doesn't list it yet.
    let ask = || size_guest_screen(context, machine, (width, height, hz), &modes, Some(slot));
    let mut outcome = ask().unwrap_or(Sized::NoHelper);
    if outcome == Sized::NoHelper && start_guest_window_size(context, machine, Some(slot)).unwrap_or(false) {
        outcome = ask().unwrap_or(Sized::NoHelper);
    }
    match outcome {
        Sized::Set => Ok((width, height)),
        Sized::Held => Err(RpcError::unsupported(
            "an app in the guest has the screen in fullscreen, so its size was left alone",
        )),
        Sized::Not(said) => Err(RpcError::unsupported(format!("the guest refused {width}x{height}: {said}"))),
        Sized::NoHelper => Err(RpcError::transport(
            "the guest's screen size helper did not answer: nobody is signed in, or the guest's agent is not up",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::make_token;
    use crate::agent::stand_in::ScriptedAgent;
    use crate::slots;
    use crate::testing::{Scratch, scratch_context};
    use std::sync::Arc;

    fn guest(scratch: &Scratch, answers: &[&str]) -> (Context, Machine, Arc<ScriptedAgent>) {
        let mut context = scratch_context(scratch);
        for (file, text) in [
            ("clipboard.ps1", "the helper"),
            ("clipboard-start.ps1", "start it"),
            ("clipboard-ask.ps1", "ask it"),
            ("helper-stop.ps1", "stop it"),
        ] {
            scratch.write(&format!("program/guest/{file}"), text);
        }
        let agent = Arc::new(ScriptedAgent::answering(answers));
        context.agent = agent.clone();
        let machine = Machine::new("vm", "vm", "/d", "/v");
        machine.save(&context).unwrap();
        make_token(&context, &machine).unwrap();
        (context, machine, agent)
    }

    #[test]
    fn a_helper_that_answers_is_used_as_it_is_and_one_is_started_only_when_none_does() {
        let scratch = Scratch::new();
        let (context, machine, agent) = guest(
            &scratch,
            &["answer set\r\n", "", "started\r\n", "answer set\r\n", "", "nobody is logged in\r\n"],
        );
        let set = || set_clipboard(&context, &machine, slots::number(0), "text");
        set().unwrap();
        assert_eq!(agent.requests.lock().unwrap().len(), 1, "a viewer's helper is left alone");
        set().unwrap();
        assert_eq!(agent.requests.lock().unwrap().len(), 4, "no answer, a start, and the text again");
        assert_eq!(set().unwrap_err().code, "error", "nobody is signed in");
    }

    #[test]
    fn a_linux_guest_is_told_it_has_neither_yet() {
        let scratch = Scratch::new();
        let (context, mut machine, agent) = guest(&scratch, &[]);
        machine.kind = Kind::Linux;
        let slot = slots::number(0);
        assert_eq!(set_clipboard(&context, &machine, slot, "text").unwrap_err().code, "unsupported");
        assert_eq!(size_screen(&context, &machine, slot, (800, 600), None).unwrap_err().code, "unsupported");
        assert!(agent.requests.lock().unwrap().is_empty());
    }
}
