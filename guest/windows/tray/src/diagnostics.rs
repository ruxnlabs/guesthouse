//! "Copy diagnostics": everything the window shows, as plain text for a bug report. Names that came
//! from the system have their hidden characters shown as codes, so a pasted report shows what was
//! there and nothing in it moves the text around.

use guesthouse_basics::text::shown;

use crate::facts::{self, Facts, Tools};

/// The app's own version, the workspace's.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The report, one fact a line, in the window's order.
pub fn text(facts: &Facts) -> String {
    let mut out = String::new();
    push(&mut out, "Guesthouse guest app", VERSION);
    push(&mut out, "Windows", facts.system.as_deref().unwrap_or("unknown"));
    push(&mut out, "Summary", &facts::connection_label(facts).text);

    out.push_str("\n[Connection]\n");
    push(&mut out, "Agent service (GuesthouseAgent)", &facts::service_label(facts.service).text);
    push(&mut out, "Serial controller", &facts::controller_label(facts.controller).text);
    push(&mut out, "Session helper", &facts::running_label(facts.session_helper).text);

    out.push_str("\n[Guesthouse Tools]\n");
    push(&mut out, "Version", &facts::tools_label(facts.tools.as_ref()).text);
    if let Some(Tools::Installed { folder, .. }) = &facts.tools {
        push(&mut out, "Folder", folder.as_deref().unwrap_or("unknown"));
    }

    out.push_str("\n[Graphics]\n");
    push(&mut out, "Guesthouse display driver", &facts::display_driver_label(facts.adapters.as_deref()).text);
    match &facts.adapters {
        Some(adapters) if adapters.is_empty() => push(&mut out, "Adapters", "none"),
        Some(adapters) => {
            for adapter in adapters {
                let version = adapter.driver_version.as_deref().unwrap_or("unknown");
                let state = facts::device_label(adapter.state).text;
                push(&mut out, "Adapter", &format!("{}, driver {version}, {state}", adapter.name));
            }
        }
        None => push(&mut out, "Adapters", "unknown"),
    }
    match &facts.monitors {
        Some(monitors) if monitors.is_empty() => push(&mut out, "Monitors", "none"),
        Some(monitors) => {
            for monitor in monitors {
                let name = monitor.name.as_deref().unwrap_or("unnamed");
                let primary = if monitor.primary { ", primary" } else { "" };
                push(
                    &mut out,
                    "Monitor",
                    &format!("{} ({name}), {}{primary}", monitor.device, facts::mode_text(monitor)),
                );
            }
        }
        None => push(&mut out, "Monitors", "unknown"),
    }

    out.push_str("\n[Sharing]\n");
    push(&mut out, "Shared folder", &facts::share_label(facts.shares.as_deref()).text);
    for share in facts.shares.iter().flatten() {
        push(&mut out, "Drive", &format!("{} = {}", share.drive, share.remote));
    }
    let helper = |running: fn(&facts::Helpers) -> bool| facts.helpers.as_ref().map(running);
    push(&mut out, "Clipboard helper", &facts::running_label(helper(|h| h.clipboard)).text);
    push(&mut out, "Files helper", &facts::running_label(helper(|h| h.files)).text);
    push(&mut out, "Window size helper", &facts::running_label(helper(|h| h.window_size)).text);

    out.push_str("\n[Logs]\n");
    for log in &facts.logs {
        let readable = if log.readable { "readable" } else { "not readable" };
        push(&mut out, log.name, &format!("{} ({readable})", log.path));
    }
    out
}

fn push(out: &mut String, key: &str, value: &str) {
    out.push_str(&format!("{key}: {}\n", shown(value, false)));
}

#[cfg(test)]
mod tests;
