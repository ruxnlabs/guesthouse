//! Guesthouse's tools in a Windows machine that runs on through an update of this app. A start brings
//! them (`keep_guest_current`), and a machine that stays on kept the ones its start brought. The app
//! finds such a machine at its look at what runs, as after the update it starts again, and has its
//! tools brought to this app's in the background, as a start would: the guest's folder's rights, then
//! the tools, with the hand-over to a new service and the session's helpers taking the new program. Not
//! the driver store, which may restart Windows, nor the serial port's driver: a VM that an older app
//! started may have no port for the host's commands. Once for each build of the app: the started-on
//! note (`started_on.rs`) says which build's tools the machine has, so a machine with this build's
//! costs nothing, and one with no note costs one question, the version its tools have, before anything
//! is sent. Tools of a later version than this build's, as Guesthouse Tools' setup run by hand
//! installs, are left as they are.

use super::{Task, guest_tools, install};
use crate::context::Context;
use crate::log::write_log;
use crate::machine::Machine;
use crate::started_on;
use crate::updates::VERSION;
use crate::vm_host::LocalHost;
use guesthouse_daemon::slot::Slot;
use guesthouse_update_check::later_build;

pub use super::guest_tools::newer_tools_note;

/// What the tools in the guest say their version is, which guest-tools.ps1 writes in their entry in
/// Apps & features, after a word that says an agent answered. A guest with no entry says the word alone.
const VERSION_SCRIPT: &str = "'version ' + (Get-ItemProperty -LiteralPath \
     'HKLM:\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\GuesthouseGuestTools' -ea 0).DisplayVersion";
const VERSION_WORD: &str = "version";
const ASK_SECONDS: u64 = 5;

/// How it went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kept {
    /// No agent answered, as while Windows starts or restarts. Nothing was sent, and a later look
    /// may try again.
    NoAnswer,
    /// The guest had this build's tools already.
    Current,
    /// The guest has this build's tools now.
    Updated,
    /// The guest keeps the tools it had. The log says why, and its next start tries again.
    Behind,
    /// The guest's tools are this later version, and stay as they are: this build is the older one.
    Newer(String),
}

/// Whether a running machine may have tools older than this build's: a Windows machine whose note
/// names another build, or that has no note, as one started by a build from before notes.
pub fn owed(context: &Context, machine: &Machine) -> bool {
    machine.has_gpu() && started_on::read(context, machine).is_none_or(|note| note.app != VERSION)
}

/// Brings the tools of the machine running in `slot` to this build's. It waits for what a start
/// waits for, so it runs on a thread of its own, and only for a machine that runs with no task.
pub fn keep_running_tools(context: &Context, machine: &Machine, slot: Slot) -> Kept {
    let mut context = context.clone();
    context.slot = slot;
    let host = LocalHost::new(&context);
    let mut task = Task::new(&context, &host, "tools", machine.clone());
    let said = task.ask_guest(VERSION_SCRIPT, ASK_SECONDS);
    let Some(has) = said.trim().strip_prefix(VERSION_WORD) else {
        return Kept::NoAnswer;
    };
    let has = has.trim();
    if has == VERSION {
        started_on::brought_tools(&context, machine);
        return Kept::Current;
    }
    if later_build(has, VERSION) {
        let _ = write_log(
            &context,
            &format!(
                "{}: guest tools: it runs with {has}'s, later than {VERSION}'s, so they stay as they are",
                machine.id
            ),
        );
        return Kept::Newer(has.to_owned());
    }
    let had = if has.is_empty() { "tools that name no version".to_owned() } else { format!("{has}'s tools") };
    let _ = write_log(
        &context,
        &format!(
            "{}: guest tools: it runs on with {had}, so Guesthouse {VERSION} brings its own",
            machine.id
        ),
    );
    install::keep_guest_folder(&task);
    if !guest_tools::keep_guest_tools(&mut task) {
        return Kept::Behind;
    }
    started_on::brought_tools(&context, machine);
    Kept::Updated
}

#[cfg(test)]
#[path = "running_tools_tests.rs"]
mod tests;
