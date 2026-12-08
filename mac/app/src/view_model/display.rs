// SPDX-License-Identifier: GPL-2.0-or-later
//! Display & Viewer cards (`DisplayArea`) backed by `ScreenPrefs`, `driver_update`, and `guest_graphics`.

use guesthouse_ui::areas::display::{
    ButtonVm, CardVm, ChoiceVm, DisplayAction, DisplayArea, DisplayChoice, DisplayRow, DisplaySwitch, NoteVm,
    RateVm, ScreenSizeVm, SwitchVm,
};

use crate::app::{App, MachineEntry};
use crate::shell::prefs::{PRESET_REFRESH_RATES, PRESET_RESOLUTIONS, Prefs};

const DRIVER_PS_CMD: &str = "powershell -ExecutionPolicy Bypass -File D:\\install.ps1";

pub fn fill(app: &App, entry: &MachineEntry, area: &mut DisplayArea) {
    let m = &entry.machine;
    let off = !entry.is_busy();
    let sp = Prefs::machine_screen(app.shell.as_ref(), app.custom_support_dir, &m.id);
    area.explained = app.areas.display.explained.clone();

    let sizes: Vec<String> = PRESET_RESOLUTIONS.iter().map(|s| (*s).to_string()).collect();
    let size_idx = sizes.iter().position(|s| *s == sp.fixed_resolution).unwrap_or(0);
    area.screen = Some(ScreenSizeVm { sizes, chosen: size_idx, can_edit: !sp.follows_window });

    let mut labels: Vec<String> = PRESET_REFRESH_RATES.iter().map(|hz| format!("{hz} Hz")).collect();
    labels.push("Custom".to_string());
    let custom_open = app.areas.display.custom_rate.as_ref().is_some_and(|(id, _)| id == &m.id);
    let rate_idx = if custom_open {
        labels.len() - 1
    } else {
        PRESET_REFRESH_RATES.iter().position(|hz| *hz == sp.fixed_refresh_hz).unwrap_or(labels.len() - 1)
    };
    let custom_text = app
        .areas
        .display
        .custom_rate
        .as_ref()
        .filter(|(id, _)| id == &m.id)
        .map(|(_, val)| val.clone())
        .or_else(|| custom_open.then(|| sp.fixed_refresh_hz.to_string()));
    area.rate = Some(RateVm {
        labels,
        chosen: rate_idx,
        subtitle: if sp.follows_window {
            "Used for fixed resolution or initial window boot".into()
        } else {
            format!("{} @ {} Hz", sp.fixed_resolution, sp.fixed_refresh_hz)
        },
        info: "Host screen refresh rate cap sent to the guest graphics device (30–240 Hz).".into(),
        can_edit: true,
        custom: custom_text,
        note: Some("Range: 30–240 Hz".into()),
        note_is_error: false,
    });

    let mut drv_rows = Vec::new();
    if m.kind == "windows" {
        let cached = app.driver_cache.get(&m.id);
        let is_current = cached.is_some_and(|c| c.is_current);
        let subtitle =
            cached.map(|c| c.subtitle.clone()).unwrap_or_else(|| "Checking driver status…".to_string());
        drv_rows.push(DisplayRow::Note(NoteVm {
            id: "mac_driver".into(),
            title: "Guesthouse Graphics Driver".into(),
            subtitle,
            info: "If automatic update does not complete, run the command below as Administrator in Windows."
                .into(),
            block: Some(DRIVER_PS_CMD.into()),
            buttons: vec![ButtonVm {
                label: if is_current { "Reinstall Driver".into() } else { "Install / Update Driver".into() },
                action: DisplayAction::InstallDriver,
                enabled: entry.is_running(),
                destructive: false,
            }],
        }));
    }
    area.display_rows = drv_rows;

    let mut monitors = vec!["Automatic (Window Screen)".to_string()];
    monitors.extend(app.shell.screen_names());
    let mon_idx = monitors.iter().position(|n| *n == app.prefs.fullscreen_monitor).unwrap_or(0);

    area.viewer = Some(CardVm {
        title: "Viewer".into(),
        note: "Shared live with the standalone Metal screen window.".into(),
        rows: vec![
            switch_row(
                DisplaySwitch::MatchWindow,
                "Match Window Size",
                "Resize guest resolution as you drag the viewer window",
                "When off, guest uses the fixed resolution above.",
                sp.follows_window,
                true,
            ),
            switch_row(
                DisplaySwitch::SharpRetina,
                "Sharp Retina Scaling",
                "Render at native 2x Retina pixels (200% DPI)",
                "Standard (1x) uses less GPU memory if needed.",
                sp.sharp,
                true,
            ),
            switch_row(
                DisplaySwitch::Fullscreen,
                "Open Fullscreen",
                "Start this machine's screen in macOS Fullscreen",
                "Takes a full Space or chosen external display.",
                sp.opens_fullscreen,
                true,
            ),
            switch_row(
                DisplaySwitch::HideBar,
                "Auto-Hide Top Bar",
                "Hide viewer toolbar unless pointer rests near the top edge",
                "",
                sp.hide_bar,
                true,
            ),
            switch_row(
                DisplaySwitch::Overlay,
                "Show Screen Statistics",
                "Display FPS, resolution, and transport status in viewer",
                "",
                app.prefs.show_screen_statistics,
                true,
            ),
            DisplayRow::Choice(ChoiceVm {
                key: DisplayChoice::FullscreenMonitor,
                title: "Fullscreen Display".into(),
                subtitle: "Which Mac monitor fullscreen windows open on".into(),
                info: String::new(),
                labels: monitors,
                chosen: mon_idx,
                can_edit: true,
            }),
        ],
    });

    let mut gpu_rows = vec![DisplayRow::Choice(ChoiceVm {
        key: DisplayChoice::GraphicsMode,
        title: "Graphics Path".into(),
        subtitle: "Guarded Metal / PVG runs GPU acceleration in an isolated helper process".into(),
        info: String::new(),
        labels: vec!["Guarded (PVG)".into(), "QEMU Built-in".into()],
        chosen: usize::from(m.graphics == "qemu"),
        can_edit: off,
    })];
    if m.kind == "linux" {
        gpu_rows.push(DisplayRow::Choice(ChoiceVm {
            key: DisplayChoice::LinuxGpuWay,
            title: "Linux Guest GPU".into(),
            subtitle: "Choose Paravirtual GPU (PVG) or Kosmodrom".into(),
            info: String::new(),
            labels: vec!["PVG".into(), "Kosmodrom".into()],
            chosen: usize::from(m.guest_graphics.as_deref() == Some("kosm")),
            can_edit: off,
        }));
    }
    area.gpu = Some(CardVm {
        title: "Graphics".into(),
        note: if off { String::new() } else { "Shut the VM down to change graphics device.".into() },
        rows: gpu_rows,
    });
}

fn switch_row(
    key: DisplaySwitch,
    title: &str,
    subtitle: &str,
    info: &str,
    on: bool,
    can_edit: bool,
) -> DisplayRow {
    DisplayRow::Switch(SwitchVm {
        key,
        title: title.to_string(),
        subtitle: subtitle.to_string(),
        info: info.to_string(),
        on,
        can_edit,
    })
}
