//! Word from the app while its window isn't up: a machine that has started or been installed, one
//! that stopped without being asked to, and a new version. Each goes to the desktop's notification
//! service on the session bus (`org.freedesktop.Notifications`), and a click on one asks for the
//! window. When to say what is the GTK app's `notify.rs`, word for word.
//!
//! The bus is spoken to on a thread of its own, so a slow or missing service holds up nothing.

use super::login::APP_ID;
use guesthouse_app_core::tasks::{State, Status};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::Value;

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
/// The action a click on the notification itself sends.
const DEFAULT_ACTION: &str = "default";
/// The service decides how long one shows.
const ITS_OWN_TIME: i32 = -1;

/// What a machine going from one status to the next is worth saying, if anything.
pub fn of_change(name: &str, before: &Status, now: &Status) -> Option<(String, String)> {
    if !now.error.is_empty() && now.error != before.error {
        return Some((name.to_owned(), now.error.clone()));
    }
    match (before.state, now.state) {
        (State::Installing, State::Running | State::Off) if now.error.is_empty() => {
            Some((format!("{name} is installed"), String::new()))
        }
        (State::Starting, State::Running) => Some((format!("{name} has started"), String::new())),
        _ => None,
    }
}

/// The most of a body that is sent, in characters. A desktop shows a few lines of one.
const BODY_LONGEST: usize = 400;

/// A body as the service takes it: it reads one as markup where it can, so the marks are written out,
/// and it is cut to a length worth showing. Some of what is said comes from a guest.
fn plain(body: &str) -> String {
    let mut out = String::new();
    for mark in body.chars().filter(|mark| !mark.is_control() || *mark == '\n').take(BODY_LONGEST) {
        match mark {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
    out
}

struct Note {
    /// What it's about, so a newer one about the same thing takes the place of the older.
    about: String,
    title: String,
    body: String,
}

/// Sends notifications, and says when one is clicked.
pub struct Notifier(Sender<Note>);

impl Notifier {
    /// `clicked` is called, from the bus's thread, when a notification of this app's is clicked.
    pub fn start(clicked: impl Fn() + Send + 'static) -> Self {
        let (send, notes) = mpsc::channel::<Note>();
        thread::Builder::new()
            .name("app-notify".into())
            .spawn(move || {
                let Ok(bus) = Connection::session() else { return };
                let Ok(proxy) = Proxy::new(&bus, SERVICE, PATH, SERVICE) else { return };
                let ours: Arc<Mutex<BTreeSet<u32>>> = Arc::default();
                listen_for_clicks(&proxy, ours.clone(), clicked);
                let mut shown: BTreeMap<String, u32> = BTreeMap::new();
                for note in notes {
                    let replaces = shown.get(&note.about).copied().unwrap_or(0);
                    let hints: HashMap<&str, Value> = HashMap::from([("desktop-entry", Value::from(APP_ID))]);
                    let actions = [DEFAULT_ACTION, "Show Guesthouse"];
                    let body = (
                        "Guesthouse",
                        replaces,
                        APP_ID,
                        &note.title,
                        &plain(&note.body),
                        &actions[..],
                        hints,
                        ITS_OWN_TIME,
                    );
                    if let Ok(id) = proxy.call::<_, _, u32>("Notify", &body) {
                        shown.insert(note.about, id);
                        if let Ok(mut ours) = ours.lock() {
                            ours.insert(id);
                        }
                    }
                }
            })
            .expect("spawn the notifications thread");
        Self(send)
    }

    pub fn send(&self, about: &str, title: &str, body: &str) {
        let _ = self.0.send(Note { about: about.to_owned(), title: title.to_owned(), body: body.to_owned() });
    }
}

fn listen_for_clicks(
    proxy: &Proxy<'static>,
    ours: Arc<Mutex<BTreeSet<u32>>>,
    clicked: impl Fn() + Send + 'static,
) {
    let Ok(signals) = proxy.receive_signal("ActionInvoked") else { return };
    thread::Builder::new()
        .name("app-notify-clicks".into())
        .spawn(move || {
            for signal in signals {
                let Ok((id, action)) = signal.body().deserialize::<(u32, String)>() else { continue };
                if action == DEFAULT_ACTION && ours.lock().is_ok_and(|ours| ours.contains(&id)) {
                    clicked();
                }
            }
        })
        .expect("spawn the notification clicks thread");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(state: State, error: &str) -> Status {
        Status { state, error: error.to_owned(), ..Status::default() }
    }

    #[test]
    fn a_start_an_install_and_a_new_error_are_worth_saying() {
        let said = |before, now| of_change("W11", &before, &now).map(|(title, _)| title);
        assert_eq!(
            said(status(State::Starting, ""), status(State::Running, "")).as_deref(),
            Some("W11 has started")
        );
        assert_eq!(
            said(status(State::Installing, ""), status(State::Running, "")).as_deref(),
            Some("W11 is installed")
        );
        let stopped = of_change("W11", &status(State::Running, ""), &status(State::Off, "It stopped."));
        assert_eq!(stopped, Some(("W11".to_owned(), "It stopped.".to_owned())));
    }

    #[test]
    fn a_body_is_sent_as_plain_words_and_no_longer_than_is_shown() {
        assert_eq!(
            plain("Windows said: <a href=\"x\">1 & 2</a>\u{1b}[0m"),
            "Windows said: &lt;a href=\"x\"&gt;1 &amp; 2&lt;/a&gt;[0m"
        );
        assert_eq!(plain("two\nlines"), "two\nlines");
        assert_eq!(plain(&"<".repeat(5000)).len(), BODY_LONGEST * 4);
    }

    #[test]
    fn nothing_new_is_nothing_to_say() {
        assert_eq!(of_change("W11", &status(State::Running, ""), &status(State::Running, "")), None);
        assert_eq!(of_change("W11", &status(State::Running, ""), &status(State::Off, "")), None);
        let same = status(State::Off, "It stopped.");
        assert_eq!(of_change("W11", &same, &same), None);
    }
}
