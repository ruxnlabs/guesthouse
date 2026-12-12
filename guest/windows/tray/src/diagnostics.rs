//! "Copy diagnostics": everything the window shows, as plain text for a bug report. Names that came
//! from the system have their hidden characters shown as codes, so a pasted report shows what was
//! there and nothing in it moves the text around.

use guesthouse_basics::text::shown;

use crate::facts::{self, Facts, Tools};
use crate::{parse, verdict};

/// The app's own version, the workspace's.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The report, one fact a line, in the window's order.
pub fn text(facts: &Facts) -> String {
    let mut out = String::new();
    push(&mut out, "Guesthouse guest app", VERSION);
    push(&mut out, "Windows", facts.system.as_deref().unwrap_or("unknown"));
    push(&mut out, "Summary", &verdict::headline(facts).text);
    let problems = verdict::notes(facts);
    if !problems.is_empty() {
        out.push_str("\n[To look at]\n");
        for (row, label, advice) in &problems {
            push(&mut out, row.name(), &format!("{}. {}", label.text, advice.line()));
        }
    }

    out.push_str("\n[Connection]\n");
    push(&mut out, "Agent service (GuesthouseAgent)", &facts::service_label(facts.service).text);
    push(&mut out, "Serial controller", &facts::controller_label(facts.controller).text);
    push(&mut out, "Session helper", &facts::running_label(facts.session_helper).text);

    out.push_str("\n[Guesthouse Tools]\n");
    push(&mut out, "Version", &facts::tools_label(facts.tools.as_ref()).text);
    if let Some(Tools::Installed { updated, .. }) = &facts.tools {
        let when = updated.as_ref().map(facts::stamp_text).unwrap_or_else(|| "unknown".to_owned());
        push(&mut out, "Updated", &format!("{when}, by the host"));
    }
    if let Some(pending) = facts.restart_pending {
        push(&mut out, "Restart pending", if pending { "yes" } else { "no" });
    }
    if let Some(Tools::Installed { folder, .. }) = &facts.tools {
        push(&mut out, "Folder", folder.as_deref().unwrap_or("unknown"));
    }

    out.push_str("\n[Graphics]\n");
    push(&mut out, "Guesthouse display driver", &facts::display_driver_label(facts.adapters.as_deref()).text);
    match &facts.adapters {
        Some(adapters) if adapters.is_empty() => push(&mut out, "Adapters", "none"),
        Some(adapters) => {
            for (adapter, title) in adapters.iter().zip(facts::adapter_titles(adapters)) {
                let id = adapter.instance_id.as_deref().unwrap_or("unknown");
                let maker = adapter.manufacturer.as_deref().unwrap_or("unknown");
                let version = adapter.driver_version.as_deref().unwrap_or("unknown");
                let state = facts::device_label(adapter.state).text;
                if parse::is_nvidia(&adapter.name, adapter.manufacturer.as_deref())
                    && let Some(nvidia) = facts
                        .nvidia_driver
                        .clone()
                        .or_else(|| adapter.driver_version.as_deref().and_then(parse::nvidia_version))
                {
                    push(&mut out, "NVIDIA driver", &format!("{nvidia} ({})", adapter.name));
                }
                push(
                    &mut out,
                    "Adapter",
                    &format!(
                        "{title}: device \"{}\", {id}, by {maker}, driver {version}, {state}",
                        adapter.name
                    ),
                );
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
    push(&mut out, "Video encoders", &facts::encoders_text(facts.encoders.as_ref()));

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

/// The machine on one line, for a chat or an issue's title: the headline, Windows, Tools, the GPU
/// and its driver, and the screen.
pub fn summary(facts: &Facts) -> String {
    let mut parts = vec![format!("Guesthouse guest: {}", verdict::headline(facts).text)];
    parts.extend(facts.system.clone());
    if let Some(Tools::Installed { version: Some(version), .. }) = &facts.tools {
        parts.push(format!("Tools {version}"));
    }
    if let Some(gpu) = facts.adapters.as_deref().and_then(facts::gpu_adapter) {
        let driver = facts::gpu_driver_text(gpu, facts.nvidia_driver.as_deref())
            .map(|d| format!(", {d}"))
            .unwrap_or_default();
        parts.push(format!("{}{driver}", gpu.name));
    }
    if let Some(monitor) = facts.monitors.as_deref().and_then(facts::main_monitor) {
        parts.push(facts::mode_text(monitor));
    }
    shown(&parts.join(" · "), false)
}

fn push(out: &mut String, key: &str, value: &str) {
    out.push_str(&format!("{key}: {}\n", shown(value, false)));
}

#[cfg(test)]
mod tests;
