//! The GTK app of 0.16 and before, still running when this one starts, as after an upgrade with the
//! old window open. It is one GApplication: its name on the session bus, `io.github.xnixy.Guesthouse`,
//! was its lock, and a second start of it asked the first to show itself and ended. This app keeps
//! its lock elsewhere (`instance.rs`) and never takes that name, so without this both ran side by
//! side, each driving the same machines. So a start that finds the name owned asks the owner to show
//! its window, as the old second start did, says so in one line, and ends.

use crate::shell::login::APP_ID;
use std::collections::HashMap;
use zbus::blocking::Connection;
use zbus::zvariant::Value;

/// Where a GApplication answers on the bus: its id as a path.
const OBJECT_PATH: &str = "/io/github/xnixy/Guesthouse";
/// The standard interface every GApplication has, whose `Activate` is what its second start called.
const INTERFACE: &str = "org.freedesktop.Application";
pub const SAID: &str = "guesthouse: the earlier Guesthouse app is still running, so its window was asked to show. \
    Quit it from its menu, then start Guesthouse again to use this version.";
const NOT_ASKED: &str = "guesthouse: the earlier Guesthouse app is still running and didn't answer. Quit it, \
    then start Guesthouse again to use this version.";

/// What `Activate` is given: the desktop's token for the window to take the focus with, under the
/// names GApplication reads, when this start has one.
pub fn platform_data(token: Option<&str>) -> HashMap<&'static str, Value<'static>> {
    let mut data = HashMap::new();
    if let Some(token) = token {
        data.insert("activation-token", Value::from(token.to_owned()));
        data.insert("desktop-startup-id", Value::from(token.to_owned()));
    }
    data
}

/// Whether the old app is running on `bus`: something owns its name. This app never does.
pub fn running(bus: &Connection) -> bool {
    let Ok(dbus) = zbus::blocking::fdo::DBusProxy::new(bus) else { return false };
    let Ok(name) = zbus::names::BusName::try_from(APP_ID) else { return false };
    dbus.name_has_owner(name).unwrap_or(false)
}

/// If the old app is running, asks it to show its window, says so on stderr and returns true: this
/// start then ends. False, and nothing said, when there is no session bus or no old app.
pub fn hand_over(token: Option<&str>) -> bool {
    let Ok(bus) = Connection::session() else { return false };
    if !running(&bus) {
        return false;
    }
    let asked =
        bus.call_method(Some(APP_ID), OBJECT_PATH, Some(INTERFACE), "Activate", &(platform_data(token),));
    eprintln!("{}", if asked.is_ok() { SAID } else { NOT_ASKED });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_goes_under_both_names_gapplication_reads() {
        let data = platform_data(Some("t-1"));
        assert_eq!(data.get("activation-token"), Some(&Value::from("t-1")));
        assert_eq!(data.get("desktop-startup-id"), Some(&Value::from("t-1")));
        assert!(platform_data(None).is_empty());
    }

    #[test]
    fn the_path_is_the_old_apps_id() {
        assert_eq!(OBJECT_PATH, format!("/{}", APP_ID.replace('.', "/")));
    }
}
