//! Pure-Rust session D-Bus helpers: single-instance claim & `org.freedesktop.Application.Activate`
//! handoff, XDG Desktop Portal settings (dark/light & window buttons), and Mutter DisplayConfig
//! HDR fallback.

use guesthouse_app_core::display::ScreenHdr;
use guesthouse_app_core::screen::OBJECT_PATH;
use std::collections::HashMap;
use std::env;
use zbus::blocking::Connection;
use zbus::interface;
use zbus::zvariant::{OwnedValue, Value};

const DO_NOT_QUEUE: u32 = 4;
const PRIMARY_OWNER: u32 = 1;
const ALREADY_OWNER: u32 = 4;
const TOKEN_KEYS: [&str; 2] = ["activation-token", "desktop-startup-id"];

/// Result of attempting to claim a machine's unique screen name on the session bus.
pub enum Claim {
    Ours(Connection),
    Theirs(Connection),
    NoBus,
}

/// Claims `name` on the session bus without queuing.
pub fn claim(name: &str) -> Claim {
    let Ok(bus) = Connection::session() else {
        return Claim::NoBus;
    };
    let reply = bus.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "RequestName",
        &(name, DO_NOT_QUEUE),
    );
    match reply.ok().and_then(|msg| msg.body().deserialize::<u32>().ok()) {
        Some(PRIMARY_OWNER | ALREADY_OWNER) => Claim::Ours(bus),
        Some(_) => Claim::Theirs(bus),
        None => Claim::NoBus,
    }
}

/// Reads this start's activation token from the environment (if any).
pub fn start_token() -> Option<String> {
    env::var("XDG_ACTIVATION_TOKEN")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| env::var("DESKTOP_STARTUP_ID").ok().filter(|s| !s.is_empty()))
}

fn platform_data(token: Option<&str>) -> HashMap<String, Value<'_>> {
    let mut map = HashMap::new();
    if let Some(token) = token {
        for key in TOKEN_KEYS {
            map.insert(key.to_owned(), Value::from(token));
        }
    }
    map
}

/// Asks the already-open screen owning `name` to raise its window with our activation token.
pub fn present_there(bus: &Connection, name: &str) -> Result<(), zbus::Error> {
    let token = start_token();
    let data = platform_data(token.as_deref());
    bus.call_method(Some(name), OBJECT_PATH, Some("org.freedesktop.Application"), "Activate", &(data,))?;
    Ok(())
}

struct Activator {
    on_activate: calloop::channel::Sender<Option<String>>,
}

#[interface(name = "org.freedesktop.Application")]
impl Activator {
    fn activate(&self, platform_data: HashMap<String, OwnedValue>) {
        let token = TOKEN_KEYS.iter().find_map(|key| {
            platform_data.get(*key).and_then(|val| String::try_from(val.try_clone().ok()?).ok())
        });
        let _ = self.on_activate.send(token);
    }
}

/// Serves `org.freedesktop.Application.Activate` at `OBJECT_PATH` on the claimed bus connection.
/// Keep the returned `Connection` alive for the lifetime of the window.
pub fn serve_activate(
    bus: Connection,
    on_activate: calloop::channel::Sender<Option<String>>,
) -> Option<Connection> {
    bus.object_server().at(OBJECT_PATH, Activator { on_activate }).ok()?;
    Some(bus)
}

/// Queries the XDG Desktop Portal for `org.freedesktop.appearance` `color-scheme`.
/// Returns `true` for dark (1), `false` for light (2), defaulting to `true` when unavailable.
pub fn portal_prefers_dark() -> bool {
    let Ok(bus) = Connection::session() else { return true };
    let reply = bus.call_method(
        Some("org.freedesktop.portal.Desktop"),
        "/org/freedesktop/portal/desktop",
        Some("org.freedesktop.portal.Settings"),
        "Read",
        &("org.freedesktop.appearance", "color-scheme"),
    );
    let scheme: Option<u32> = reply
        .ok()
        .and_then(|msg| msg.body().deserialize::<OwnedValue>().ok())
        .and_then(|val| match val.downcast_ref::<Value<'_>>() {
            Ok(Value::Value(inner)) => inner.downcast_ref::<u32>().ok(),
            Ok(Value::U32(n)) => Some(n),
            _ => u32::try_from(val).ok(),
        });
    !matches!(scheme, Some(2))
}

/// Queries the XDG Desktop Portal for `org.gnome.desktop.wm.preferences` `button-layout`.
pub fn portal_button_layout() -> Option<String> {
    let bus = Connection::session().ok()?;
    let reply = bus
        .call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.Settings"),
            "Read",
            &("org.gnome.desktop.wm.preferences", "button-layout"),
        )
        .ok()?;
    let outer: OwnedValue = reply.body().deserialize().ok()?;
    if let Ok(s) = String::try_from(outer.try_clone().ok()?) {
        return Some(s);
    }
    if let Ok(Value::Value(inner)) = outer.downcast_ref::<Value<'_>>()
        && let Value::Str(s) = inner.as_ref()
    {
        return Some(s.as_str().to_owned());
    }
    None
}

const MUTTER_BUS: &str = "org.gnome.Mutter.DisplayConfig";
const MUTTER_PATH: &str = "/org/gnome/Mutter/DisplayConfig";
const COLOUR_MODE_BT2100: u32 = 1;

/// Fallback HDR probe via Mutter's `DisplayConfig.GetCurrentState` D-Bus method.
pub fn mutter_hdr_now() -> ScreenHdr {
    let Ok(bus) = Connection::session() else { return ScreenHdr::CantTell };
    let Ok(reply) = bus.call_method(Some(MUTTER_BUS), MUTTER_PATH, Some(MUTTER_BUS), "GetCurrentState", &())
    else {
        return ScreenHdr::CantTell;
    };
    type MutterMode = (String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>);
    type MutterMonitor = ((String, String, String, String), Vec<MutterMode>, HashMap<String, OwnedValue>);
    type MutterState = (u32, Vec<MutterMonitor>, Vec<OwnedValue>, HashMap<String, OwnedValue>);
    let Ok((_serial, monitors, _logical, _props)): Result<MutterState, _> = reply.body().deserialize() else {
        return ScreenHdr::CantTell;
    };
    let mut modes = Vec::new();
    for (_, _, props) in monitors {
        if let Some(val) = props.get("color-mode")
            && let Ok(mode) = u32::try_from(val.try_clone().unwrap_or_else(|_| OwnedValue::from(0u32)))
        {
            modes.push(mode);
        }
    }
    if modes.is_empty() {
        ScreenHdr::CantTell
    } else if modes.contains(&COLOUR_MODE_BT2100) {
        ScreenHdr::Shows
    } else {
        ScreenHdr::Cannot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_data_contains_both_activation_keys_when_present() {
        let data = platform_data(Some("tok-1"));
        assert_eq!(data.len(), 2);
        assert!(data.contains_key("activation-token"));
        assert!(data.contains_key("desktop-startup-id"));
        assert!(platform_data(None).is_empty());
    }
}
