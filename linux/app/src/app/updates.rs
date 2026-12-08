//! Newer releases: one look as the app opens, another when asked in Settings; a banner when one is
//! out; and the update itself, which ends with the app starting again as the new version. The GTK
//! app's `window/updates.rs`.

use super::{App, Message, Question};
use guesthouse_app_core::updates::{Found, Method, PACMAN_UPDATE, VERSION, check_saying, method, update};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

/// The app's program, in the install's `current` folder, which is the new version once it's updated.
const APP_PROGRAM: &str = "guesthouse";
/// Waits for this process to be gone, so the new one isn't handed to it as a second start, then
/// starts the new one. `$0` is this process and `$1` the program.
const WAIT_THEN_START: &str = r#"while kill -0 "$0" 2>/dev/null; do sleep 0.2; done; exec "$1""#;
const SHUT_DOWN_FIRST: &str = "Shut your VMs down first. Guesthouse can't update while one is running.";

#[derive(Debug, Default)]
pub struct Updates {
    /// A newer release, once a look has found one.
    pub newer: Option<String>,
    pub looking: bool,
    pub updating: bool,
    /// What the last look found, in words, for Settings.
    pub said: Option<String>,
}

pub enum UpdateMsg {
    /// What a look found; `asked` if the person asked for it, so it says what it found either way.
    Looked {
        found: Found,
        /// What failed, when the look couldn't tell and knows why.
        why: Option<String>,
        asked: bool,
    },
    Updated(Result<(), String>),
}

impl App {
    /// The only thing the app does on the network by itself is the look as it opens, which speaks up
    /// only if there's something new.
    pub fn check_for_updates(&mut self, asked: bool) {
        if self.updates.looking {
            return;
        }
        self.updates.looking = true;
        self.jobs.spawn("look for an update", move |context| {
            let (found, why) = check_saying(context);
            Message::Updates(UpdateMsg::Looked { found, why, asked })
        });
    }

    pub(super) fn updates_took(&mut self, msg: UpdateMsg) {
        match msg {
            UpdateMsg::Looked { found, why, asked } => {
                self.updates.looking = false;
                let text = match found {
                    Found::Newer(version) => {
                        self.news = Some(offer(&version));
                        self.notify("update", &format!("Guesthouse {version} is out"), "");
                        self.updates.said = Some(format!("Guesthouse {version} is out."));
                        self.updates.newer = Some(version);
                        return;
                    }
                    Found::Latest => format!("Guesthouse {VERSION} is the latest release."),
                    Found::NotInstalled => {
                        "This copy wasn't installed with install.sh or a package, so it can't update itself."
                            .to_owned()
                    }
                    Found::CantTell => why.unwrap_or_else(|| {
                        "Couldn't find out the latest release. Are you online?".to_owned()
                    }),
                };
                self.updates.said = Some(text.clone());
                if asked {
                    self.toast(text);
                }
            }
            UpdateMsg::Updated(Ok(())) => self.start_again(),
            UpdateMsg::Updated(Err(problem)) => {
                self.updates.updating = false;
                self.news = self.updates.newer.as_deref().map(offer);
                self.problem(problem);
            }
        }
    }

    /// Settings' Install & Restart, and the banner's Update.
    pub fn ask_to_update(&mut self) {
        let Some(version) = self.updates.newer.clone() else { return };
        if self.vm_running_now() {
            self.problem(SHUT_DOWN_FIRST);
            return;
        }
        let body = match method(&self.context) {
            // Arch takes no partial upgrades, so Guesthouse can't update alone.
            Some(Method::Pacman) => {
                self.ask(Question::Told {
                    title: format!("Guesthouse {version} is out"),
                    body: format!(
                        "Arch updates the whole system at once, so Guesthouse comes with the rest. Shut your VMs \
                         down, run {PACMAN_UPDATE} in a terminal, then open Guesthouse again."
                    ),
                });
                return;
            }
            Some(Method::Apt) => manager_body(&version, "apt"),
            Some(Method::Dnf) => manager_body(&version, "dnf"),
            _ => format!(
                "This downloads Guesthouse {version}, checks it and puts it in place of {VERSION}. Your machines \
                 and settings stay as they are. If a part needs root, a window asks for your password. Then \
                 Guesthouse starts again."
            ),
        };
        self.ask(Question::Update { version, body });
    }

    /// Whether a machine runs, as the update must wait for all of them.
    fn vm_running_now(&self) -> bool {
        self.machines.iter().any(|entry| entry.status.state != guesthouse_app_core::tasks::State::Off)
    }

    pub(super) fn run_update(&mut self, version: String) {
        if self.vm_running_now() {
            self.problem(SHUT_DOWN_FIRST);
            return;
        }
        self.updates.updating = true;
        // Up until the app starts again, as the GTK app's dialog that couldn't be closed stayed.
        self.news = Some(format!("Updating to {version}. This takes a minute or two. Keep Guesthouse open."));
        self.jobs.spawn(format!("update to {version}"), |context| {
            Message::Updates(UpdateMsg::Updated(
                update(context, std::process::id()).map_err(|failure| failure.0),
            ))
        });
    }

    /// The files of the version that's running may be gone now, so the new version takes over at once.
    fn start_again(&mut self) {
        let program = self.context.paths.helper(APP_PROGRAM);
        let started = Command::new("sh")
            .arg("-c")
            .arg(WAIT_THEN_START)
            .arg(std::process::id().to_string())
            .arg(&program)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn();
        self.updates.updating = false;
        if started.is_err() {
            self.problem(
                "Updated, but Guesthouse couldn't start again by itself. Open it again from your apps.",
            );
            return;
        }
        self.quit();
    }
}

/// The banner for a newer release, as the GTK app's said it, with its Update button.
pub fn offer(version: &str) -> String {
    format!("Guesthouse {version} is out. You have {VERSION}.")
}

/// The banner's button while it offers the newer release: not while it updates, nor once the banner
/// says something else.
pub fn offer_button(app: &App) -> Option<String> {
    let newer = app.updates.newer.as_deref()?;
    (!app.updates.updating && app.news.as_deref() == Some(offer(newer).as_str())).then(|| "Update".to_owned())
}

fn manager_body(version: &str, manager: &str) -> String {
    format!(
        "This updates Guesthouse from {VERSION} to {version} with {manager}, and nothing else on this PC. Your \
         machines and settings stay as they are. A window asks for your password. Then Guesthouse starts again."
    )
}
