// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Command Palette items (`Cmd+K`) mirroring `shared/ui` `PaletteVm` entries.

use guesthouse_ui::{MachineStatus, MachineVm, PaletteEntryVm, PaletteShows, PaletteVm, TabId};

/// The commands that are about the window itself, by the keys `actions::run_palette_command` takes.
pub const ALL_MACHINES: &str = "cmd:all-machines";
pub const MACHINE_BAR: &str = "cmd:machine-bar";

/// Context passed into `build_palette` so each item reflects current app/machine state.
pub struct PaletteInput<'a> {
    pub query: &'a str,
    pub open: bool,
    pub selected: usize,
    pub machines: &'a [MachineVm],
    pub active_machine: Option<&'a MachineVm>,
    /// The active machine's pages, in the title bar's order.
    pub tabs: &'a [TabId],
    /// Whether the machine bar is on: its entry offers the other.
    pub machine_bar: bool,
}

/// Builds filtered command palette entries for `AppModel::palette`.
pub fn build_palette(input: PaletteInput<'_>) -> PaletteVm {
    if !input.open {
        return PaletteVm::default();
    }
    let mut entries = Vec::new();
    if let Some(m) = input.active_machine {
        let id = m.key();
        let name = &m.name;
        let power = match m.status {
            MachineStatus::Paused => Some(("continue", "Continue", "")),
            MachineStatus::Running => Some(("toggle", "Shut Down", "Cmd+Shift+Q")),
            _ if m.can_start => Some(("toggle", "Start", "Cmd+Return")),
            _ => None,
        };
        if let Some((key, act, shortcut)) = power {
            entries.push(entry(
                &format!("{key}:{id}"),
                "Active Machine",
                &format!("{act} {name}"),
                "",
                shortcut,
                PaletteShows::Nothing,
            ));
        }
        if m.can_screen {
            entries.push(entry(
                &format!("screen:{id}"),
                "Active Machine",
                &format!("Open Screen: {name}"),
                "Standalone Metal viewer",
                "Cmd+Shift+O",
                PaletteShows::Nothing,
            ));
        }
    }
    // The pages next: the window lists only the first entries until something is typed.
    for m in input.machines {
        let key = format!("machine:{}", m.key());
        entries.push(entry(&key, "Machines", &m.name, &m.status.label(), "", PaletteShows::Page));
    }
    if !input.machines.is_empty() {
        let about = "Every machine with its picture and state";
        entries.push(entry(ALL_MACHINES, "Machines", "All Machines", about, "", PaletteShows::AllMachines));
    }
    if input.active_machine.is_some() {
        for tab in input.tabs {
            let key = format!("tab:{}", tab.label());
            entries.push(entry(&key, "Tabs", tab.label(), "Switch tab", "", PaletteShows::Page));
        }
    }
    for (id, title, sub, sc) in [
        ("cmd:new", "New Machine…", "Install Windows, Linux, or open disk", "Cmd+N"),
        ("cmd:settings", "Settings…", "Appearance, updates, files and tools", "Cmd+,"),
        (
            MACHINE_BAR,
            if input.machine_bar { "Hide Machine Bar" } else { "Show Machine Bar" },
            "The bar at the bottom of a machine's page",
            "",
        ),
        ("cmd:report", "Send Bug Report…", "Create diagnostic report bundle", ""),
        ("cmd:shortcuts", "Keyboard Shortcuts", "View all shortcuts", "Cmd+?"),
        ("cmd:kosm-monitor", "Kosmodrom Monitor", "Show profiling tools in Finder", ""),
        ("cmd:log", "App Log", "Show agent & app events", ""),
        ("cmd:about", "About Guesthouse", "Build and version info", ""),
    ] {
        // The app's menu leaves the bar's entry out too while there is no machine to have one.
        if id == MACHINE_BAR && input.machines.is_empty() {
            continue;
        }
        let shows = if id == "cmd:settings" { PaletteShows::Page } else { PaletteShows::Nothing };
        entries.push(entry(id, "Commands", title, sub, sc, shows));
    }

    let q = input.query.trim().to_lowercase();
    if !q.is_empty() {
        entries.retain(|e| {
            e.title.to_lowercase().contains(&q)
                || e.subtitle.to_lowercase().contains(&q)
                || e.group.to_lowercase().contains(&q)
        });
    }
    let selected = if entries.is_empty() { 0 } else { input.selected.min(entries.len() - 1) };

    PaletteVm { open: true, query: input.query.to_string(), selected, entries }
}

fn entry(
    key: &str,
    group: &str,
    title: &str,
    subtitle: &str,
    shortcut: &str,
    shows: PaletteShows,
) -> PaletteEntryVm {
    PaletteEntryVm {
        key: key.to_string(),
        group: group.to_string(),
        title: title.to_string(),
        subtitle: subtitle.to_string(),
        shortcut: shortcut.to_string(),
        enabled: true,
        shows,
    }
}
