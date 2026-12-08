//! Where the install window is, and how it moves on: check this PC, show the plan, install, start the
//! installed app. Nothing here draws or runs anything, so it is tested on its own.

use guesthouse_app_core::payload_install::Plan;
use guesthouse_ui::setup::{Row, State};

/// The window's pages, as the Windows installer's: its welcome is the plan here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Checking,
    Plan,
    Installing,
    Failed,
}

/// The window's steps, in the list every page but the plan's shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Check,
    Install,
    Open,
}

/// Each step's title and caption, in order.
pub const STEPS: [(&str, &str); 3] = [
    ("Check this PC", "install.sh looks at this PC and says what it would do. Nothing changes yet."),
    ("Install", "Into your own folders. If a part needs root, a window asks for your password."),
    ("Open Guesthouse", "The installed app starts, and this window closes."),
];

pub struct Flow {
    pub page: Page,
    pub plan: Option<Plan>,
    pub rows: Vec<Row>,
    /// The step that failed and what it said.
    pub failed: Option<(Step, String)>,
    /// Whether the plan's checks of this PC are shown, which start folded.
    pub show_checked: bool,
    /// Someone tried to close the window while it installs.
    pub close_refused: bool,
}

impl Default for Flow {
    fn default() -> Self {
        let mut rows: Vec<Row> =
            STEPS.iter().map(|_| Row { state: State::Waiting, detail: None, word: None }).collect();
        rows[Step::Check as usize].state = State::Working;
        Self {
            page: Page::Checking,
            plan: None,
            rows,
            failed: None,
            show_checked: false,
            close_refused: false,
        }
    }
}

impl Flow {
    fn done(&mut self, step: Step, word: &str) {
        let row = &mut self.rows[step as usize];
        row.state = State::Done;
        row.word = Some(word.to_owned());
    }

    fn fail(&mut self, step: Step, words: String) {
        let row = &mut self.rows[step as usize];
        row.state = State::Failed;
        row.word = Some("Failed".to_owned());
        self.failed = Some((step, words));
        self.page = Page::Failed;
        self.close_refused = false;
    }

    /// The dry run's answer.
    pub fn checked(&mut self, found: Result<Plan, String>) {
        match found {
            Ok(plan) => {
                self.done(Step::Check, "Checked");
                self.plan = Some(plan);
                self.page = Page::Plan;
            }
            Err(words) => self.fail(Step::Check, words),
        }
    }

    /// Install was pressed. Only the plan's page has it, so anywhere else this does nothing.
    pub fn install(&mut self) -> bool {
        if self.page != Page::Plan {
            return false;
        }
        self.page = Page::Installing;
        self.rows[Step::Install as usize].state = State::Working;
        true
    }

    /// install.sh's answer.
    pub fn installed(&mut self, result: Result<(), String>) {
        match result {
            Ok(()) => {
                self.done(Step::Install, "Installed");
                self.rows[Step::Open as usize].state = State::Working;
            }
            Err(words) => self.fail(Step::Install, words),
        }
    }

    /// Whether the installed app started. Then the window closes.
    pub fn opened(&mut self, started: bool) {
        if started {
            self.done(Step::Open, "Started");
        } else {
            self.fail(
                Step::Open,
                "Guesthouse is installed, but it couldn't start. Open it from your apps.".into(),
            );
        }
    }

    /// While install.sh runs the window stays: it can't be stopped half way.
    pub fn busy(&self) -> bool {
        self.page == Page::Installing
    }

    /// Whether Try Again can help: the app that didn't start is installed, and the next try is the
    /// desktop's.
    pub fn can_try_again(&self) -> bool {
        !matches!(self.failed, Some((Step::Open, _)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> Plan {
        Plan { headline: "install Guesthouse 0.16.2".into(), ..Plan::default() }
    }

    fn states(flow: &Flow) -> Vec<State> {
        flow.rows.iter().map(|row| row.state).collect()
    }

    #[test]
    fn it_starts_by_checking() {
        let flow = Flow::default();
        assert_eq!(flow.page, Page::Checking);
        assert!(states(&flow) == [State::Working, State::Waiting, State::Waiting]);
        assert!(!flow.busy());
    }

    #[test]
    fn a_plan_then_install_then_the_app() {
        let mut flow = Flow::default();
        flow.checked(Ok(plan()));
        assert_eq!(flow.page, Page::Plan);
        assert!(flow.install());
        assert!(flow.busy());
        assert!(!flow.install(), "a second press does nothing");
        flow.installed(Ok(()));
        assert!(states(&flow) == [State::Done, State::Done, State::Working]);
        flow.opened(true);
        assert!(states(&flow) == [State::Done, State::Done, State::Done]);
        assert_eq!(flow.rows[1].word.as_deref(), Some("Installed"));
    }

    #[test]
    fn install_is_only_on_the_plan() {
        let mut flow = Flow::default();
        assert!(!flow.install());
        flow.checked(Err("This needs glibc 2.39.".into()));
        assert!(!flow.install());
    }

    #[test]
    fn a_failure_says_which_step_and_what_it_said() {
        let mut flow = Flow::default();
        flow.checked(Ok(plan()));
        flow.install();
        flow.close_refused = true;
        flow.installed(Err("Root's part didn't run, so I'm stopping.".into()));
        assert_eq!(flow.page, Page::Failed);
        assert!(!flow.busy());
        assert!(!flow.close_refused);
        assert_eq!(flow.failed, Some((Step::Install, "Root's part didn't run, so I'm stopping.".into())));
        assert!(states(&flow) == [State::Done, State::Failed, State::Waiting]);
        assert!(flow.can_try_again());
    }

    #[test]
    fn an_app_that_did_not_start_is_installed_and_not_tried_again() {
        let mut flow = Flow::default();
        flow.checked(Ok(plan()));
        flow.install();
        flow.installed(Ok(()));
        flow.opened(false);
        assert_eq!(flow.page, Page::Failed);
        assert!(!flow.can_try_again());
    }
}
