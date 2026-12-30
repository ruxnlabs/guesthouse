//! Saves the switches of the machine that its window has. Another program can hold the settings for a while,
//! so it is done on a thread of its own, one after the other as they were pressed, and never by the window's.

use guesthouse_app_core::context::Context;
use guesthouse_app_core::log::write_log;
use guesthouse_app_core::machine::Machine;
use guesthouse_app_core::machine_save::change_saved;
use guesthouse_app_core::which_machine::WhichMachine;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

type Change = Box<dyn FnOnce(&mut Machine) + Send>;

pub struct Saves {
    /// `None` is the last one.
    changes: Sender<Option<Change>>,
    problems: Arc<Mutex<Vec<String>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Saves {
    pub fn new(context: Arc<Context>, which: WhichMachine) -> Arc<Self> {
        let (changes, to_save) = channel::<Option<Change>>();
        let problems = Arc::new(Mutex::new(Vec::new()));
        let said = problems.clone();
        let thread = thread::spawn(move || {
            while let Ok(Some(change)) = to_save.recv() {
                let saved = change_saved(&context, &which, |machine| {
                    change(machine);
                    Ok(())
                });
                if let Err(why) = saved {
                    let _ = write_log(&context, &format!("screen: {why}"));
                    said.lock().unwrap_or_else(PoisonError::into_inner).push(why.0);
                }
            }
        });
        Arc::new(Self { changes, problems, thread: Mutex::new(Some(thread)) })
    }

    pub fn save(&self, change: impl FnOnce(&mut Machine) + Send + 'static) {
        let _ = self.changes.send(Some(Box::new(change)));
    }

    /// What was not saved since the last call, and why.
    pub fn problems(&self) -> Vec<String> {
        std::mem::take(&mut *self.problems.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Waits until all are saved, once the window is gone.
    pub fn finish(&self) {
        let thread = self.thread.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(thread) = thread {
            let _ = self.changes.send(None);
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::session::ScreenSession;
    use guesthouse_app_core::context::Context;
    use guesthouse_app_core::machine::{Kind, MACHINE_FILE, Machine, load};
    use guesthouse_app_core::testing::{Scratch, scratch_context};
    use guesthouse_basics::window_state::SavedWindow;
    use std::fs::File;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn session(context: &Arc<Context>) -> ScreenSession {
        let machine =
            Machine { kind: Kind::Plain, clipboard: true, ..Machine::new("lab", "Lab", "/d", "/v") };
        machine.save(context).unwrap();
        let opened = SavedWindow { x: 0, y: 0, width: 800, height: 600, maximized: false };
        let (texts, _) = calloop::channel::channel();
        let (files, _) = calloop::channel::channel();
        ScreenSession::new(context.clone(), machine, opened, None, None, texts, files)
    }

    /// Whatever another program has changed is for the next look at the file, which acts on it.
    #[test]
    fn a_clipboard_turned_off_elsewhere_ends_whatever_switch_of_the_window_is_pressed() {
        let scratch = Scratch::new();
        let context = Arc::new(scratch_context(&scratch));
        let mut session = session(&context);
        assert!(session.clipboard.is_some());
        Machine { clipboard: false, ..session.machine.clone() }.save(&context).unwrap();
        session.toggle_bar_hides();
        session.saves.finish();
        session.settings_checked = Instant::now().checked_sub(Duration::from_secs(2)).unwrap();
        session.check_machine_running();
        assert!(session.clipboard.is_none() && !session.machine.clipboard);
        let file = load(&context, "lab").unwrap();
        assert!(!file.clipboard && !file.bar_stays && !session.machine.bar_stays);
    }

    #[test]
    fn the_window_waits_for_nobody_who_has_the_settings_and_loses_no_switch() {
        let scratch = Scratch::new();
        let context = Arc::new(scratch_context(&scratch));
        let mut session = session(&context);
        let held = File::open(session.machine.folder(&context).join(MACHINE_FILE)).unwrap();
        held.lock().unwrap();
        let pressed = Instant::now();
        for _ in 0..3 {
            session.toggle_bar_hides();
        }
        session.saves.save(|machine| machine.overlay = true);
        assert!(pressed.elapsed() < Duration::from_secs(5), "{:?}", pressed.elapsed());
        assert!(load(&context, "lab").unwrap().bar_stays);
        drop(held);
        session.saves.finish();
        let file = load(&context, "lab").unwrap();
        assert!(!file.bar_stays && file.overlay && session.saves.problems().is_empty());
    }

    #[test]
    fn a_switch_that_is_not_saved_is_said() {
        let scratch = Scratch::new();
        let context = Arc::new(scratch_context(&scratch));
        let mut session = session(&context);
        std::fs::remove_file(session.machine.folder(&context).join(MACHINE_FILE)).unwrap();
        session.toggle_bar_hides();
        session.saves.finish();
        session.check_machine_running();
        assert!(session.bar.toast.is_some());
    }
}
