//! What an agent asks of the guest itself, not of its screen: text for its clipboard, and a size
//! for its screen. For a Windows guest both go to the helpers a viewer uses, through the guest's
//! agent. A helper a viewer already started is used as it is; one is started only when none
//! answers, since a start ends the helper of the same name first. They are left running when the
//! agent is done: a viewer opened since may be using them, and the next start ends a leftover anyway.
//! Each of these can take most of a minute, so the run it is for is looked at again before the next.
//!
//! A Linux guest has no agent. Its clipboard is set through the session's input port, where its
//! desktop is on the forwarded card, and its screen there has the one size.

use super::mcp_run::HeldRun;
use crate::agent::{
    MOST_CLIPBOARD_TEXT, Sized, size_guest_screen, start_guest_clipboard, start_guest_window_size,
    write_guest_clipboard,
};
use crate::display::machine_modes;
use crate::forwarded_input::{ClipboardAnswer, ForwardedInput};
use crate::machine::Kind;
use guesthouse_mcp_core::wire::RpcError;

const NOT_ON_THE_CARD: &str = "a Linux guest's clipboard is set through its desktop on the forwarded \
    NVIDIA card, and this guest is not on it now";
const SILENT: &str = "the guest did not say it took the text: its Guesthouse parts are from before this \
    (they are renewed at a start with the GPU), nobody is signed in, or a viewer has the guest's input";
const REFUSED: &str = "the guest's session did not take the text: its shell has no clipboard for a \
    remote session, or the text did not arrive whole";
const ONE_SIZE: &str = "a Linux guest's screen can't be sized: on the forwarded NVIDIA card its one \
    monitor is 1920 by 1080";

pub(super) fn set_clipboard(
    run: &HeldRun,
    forwarded: Option<&mut ForwardedInput>,
    text: &str,
) -> Result<(), RpcError> {
    let (context, machine, slot) = (run.context(), run.machine(), run.slot());
    if text.len() > MOST_CLIPBOARD_TEXT {
        return Err(RpcError::invalid(format!("clipboard text is over {MOST_CLIPBOARD_TEXT} bytes")));
    }
    if machine.kind == Kind::Linux {
        return match forwarded.map(|session| session.set_clipboard(text)) {
            Some(ClipboardAnswer::Set) => Ok(()),
            // Neither is a broken helper, which a transport error would have the caller start again.
            Some(ClipboardAnswer::Refused) => Err(RpcError::unsupported(REFUSED)),
            Some(ClipboardAnswer::Silent) => Err(RpcError::timeout(SILENT)),
            None => Err(RpcError::unsupported(NOT_ON_THE_CARD)),
        };
    }
    let write = || write_guest_clipboard(context, machine, text, Some(slot)).unwrap_or(false);
    if write() {
        return Ok(());
    }
    run.check()?;
    match start_guest_clipboard(context, machine, Some(slot)) {
        Ok(true) if run.check().map(|()| write())? => Ok(()),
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
    run: &HeldRun,
    (width, height): (u32, u32),
    hz: Option<u32>,
) -> Result<(u32, u32), RpcError> {
    let (context, machine, slot) = (run.context(), run.machine(), run.slot());
    if machine.kind == Kind::Linux || machine.has_forwarded_frames() {
        return Err(RpcError::unsupported(ONE_SIZE));
    }
    let modes = machine_modes(context, machine)
        .ok_or_else(|| RpcError::unsupported("the display driver's list of modes was not found"))?;
    let hz = hz.unwrap_or(machine.refresh_hz);
    // The helper adds the size to the driver's own list if Windows doesn't list it yet.
    let ask = || size_guest_screen(context, machine, (width, height, hz), &modes, Some(slot));
    let mut outcome = ask().unwrap_or(Sized::NoHelper);
    if outcome == Sized::NoHelper {
        run.check()?;
        if start_guest_window_size(context, machine, Some(slot)).unwrap_or(false) {
            run.check()?;
            outcome = ask().unwrap_or(Sized::NoHelper);
        }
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
    use crate::context::Context;
    use crate::machine::Machine;
    use crate::processes::stand_in::fake_process;
    use crate::testing::{Scratch, scratch_context};
    use std::sync::Arc;

    fn guest(scratch: &Scratch, answers: &[&str]) -> (Context, Machine, Arc<ScriptedAgent>) {
        let mut context = scratch_context(scratch);
        for (file, text) in [
            ("helper-start.ps1", "start it"),
            ("clipboard-ask.ps1", "ask it"),
            ("helper-stop.ps1", "stop it"),
        ] {
            scratch.write(&format!("program/guest/{file}"), text);
        }
        let agent = Arc::new(ScriptedAgent::answering(answers));
        context.agent = agent.clone();
        let machine = Machine { allow_mcp: true, ..Machine::new("vm", "vm", "/d", "/v") };
        machine.save(&context).unwrap();
        make_token(&context, &machine).unwrap();
        (context, machine, agent)
    }

    /// The machine as if it ran.
    fn run_of(context: &Context, machine: &Machine) -> HeldRun {
        let monitor = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
        let qemu = context.paths.qemu.display().to_string();
        fake_process(context, 40, &[&qemu, "-qmp", &monitor, "file=/d,format=qcow2"], &[], "");
        HeldRun::of(context, machine).unwrap()
    }

    #[test]
    fn a_helper_that_answers_is_used_as_it_is_and_one_is_started_only_when_none_does() {
        let scratch = Scratch::new();
        let (context, machine, agent) = guest(
            &scratch,
            &["answer set\r\n", "", "started\r\n", "answer set\r\n", "", "nobody is logged in\r\n"],
        );
        let run = run_of(&context, &machine);
        let set = || set_clipboard(&run, None, "text");
        set().unwrap();
        assert_eq!(agent.requests.lock().unwrap().len(), 1, "a viewer's helper is left alone");
        set().unwrap();
        assert_eq!(agent.requests.lock().unwrap().len(), 4, "no answer, a start, and the text again");
        assert_eq!(set().unwrap_err().code, "error", "nobody is signed in");
    }

    #[test]
    fn a_linux_guest_s_text_goes_to_its_session_and_never_to_an_agent() {
        use std::io::{Read, Write};
        let scratch = Scratch::new();
        let (context, mut machine, agent) = guest(&scratch, &[]);
        machine.kind = Kind::Linux;
        let run = run_of(&context, &machine);
        let not_on_the_card = set_clipboard(&run, None, "text").unwrap_err();
        assert_eq!(not_on_the_card.code, "unsupported");
        assert_eq!(size_screen(&run, (800, 600), None).unwrap_err().code, "unsupported");
        let own = Machine { kind: Kind::Plain, linux_gpu: true, ..machine.clone() };
        let refused = size_screen(&run_of(&context, &own), (800, 600), None).unwrap_err();
        assert_eq!((refused.code, refused.message.as_str()), ("unsupported", ONE_SIZE));

        let path = scratch.path("forwarded-input.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let mut session = ForwardedInput::connect(&path).unwrap();
        let guest_side = std::thread::spawn(move || {
            let (mut port, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            while !seen.ends_with(b"c = 4\n") {
                let mut piece = [0u8; 64];
                let read = port.read(&mut piece).unwrap();
                seen.extend_from_slice(&piece[..read]);
            }
            port.write_all(b"c = 4\n").unwrap();
        });
        set_clipboard(&run, Some(&mut session), "text").unwrap();
        guest_side.join().unwrap();
        assert!(agent.requests.lock().unwrap().is_empty());
    }
}
