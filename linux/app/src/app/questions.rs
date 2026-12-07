//! The questions the app asks in a dialog, and what each answer does. The window shows one at a time
//! (`view_model::modals::dialog`) and answers with `ConfirmDialog` or `CancelDialog`.

use super::App;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
    /// Something the GTK app has and this one doesn't yet, named. Only says so.
    NotHereYet(&'static str),
    /// Only something to read.
    Told { title: String, body: String },
    /// The machine's card or driver is not the one it was made for (`machine_gpu_warning`).
    StartAnyway { id: String, title: String, warning: String },
    /// Cut the power to a machine that is starting, stopping, or busy.
    ForceOff(String),
    /// Update to this version, with this explanation.
    Update { version: String, body: String },
}

impl App {
    pub fn ask(&mut self, question: Question) {
        self.more_menu_open = false;
        self.question = Some(question);
    }

    /// The person answered the open question: `yes` for its confirm button.
    pub fn answered(&mut self, yes: bool) {
        let Some(question) = self.question.take() else { return };
        if !yes {
            return;
        }
        match question {
            Question::NotHereYet(_) | Question::Told { .. } => {}
            Question::StartAnyway { id, .. } => self.start_now(&id),
            Question::ForceOff(id) => self.launch_on(&id, "force"),
            Question::Update { version, .. } => self.run_update(version),
        }
    }
}
