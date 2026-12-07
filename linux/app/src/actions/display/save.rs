//! A change to the current machine's file that needs more than the file: the context while it is made
//! (a card's video memory), or something done once it is saved (the display note forgotten, Windows
//! told, the remote view told). Like `App::change_machine`, it runs on a job's thread on the file as it
//! is then, so a change a task made meanwhile stays. The Devices area saves with it too.

use crate::app::{App, Message};
use guesthouse_app_core::context::Context;
use guesthouse_app_core::machine::{Machine, load};

/// What the job says: the machine's id, the file as saved or why it wasn't, and what went wrong after.
pub struct Saved {
    pub id: String,
    pub saved: Result<Box<Machine>, String>,
    pub problem: Option<String>,
}

/// Changes the machine with this id with `change`, saves it, then runs `after` on what was saved.
/// `answer` makes the area's message of what happened.
pub fn save_with(
    app: &mut App,
    id: &str,
    what: &str,
    change: impl FnOnce(&Context, &mut Machine) + Send + 'static,
    after: impl FnOnce(&Context, &Machine) -> Result<(), String> + Send + 'static,
    answer: fn(Saved) -> Message,
) {
    app.writes += 1;
    let id = id.to_owned();
    app.jobs.spawn(format!("{what} {id}"), move |context| {
        let saved = load(context, &id).and_then(|known| {
            let mut changed = known.clone();
            change(context, &mut changed);
            changed.save_changes(context, &known)
        });
        let problem = saved.as_ref().ok().and_then(|machine| after(context, machine).err());
        answer(Saved { id, saved: saved.map(Box::new).map_err(|failure| failure.0), problem })
    });
}

/// Takes what a save said: the window shows the file as saved, and a problem after it.
pub fn took_saved(app: &mut App, saved: Saved) {
    app.update(Message::Saved(saved.id, saved.saved));
    if let Some(problem) = saved.problem {
        app.problem(problem);
    }
}
