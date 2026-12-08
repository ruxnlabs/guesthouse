// SPDX-License-Identifier: GPL-2.0-or-later
//! Display & Viewer action handlers writing `ScreenPrefs`, `guest_graphics`, and `driver_update`.

use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use guesthouse_core::driver_update::{self, offer::Action as DriverAction};
use guesthouse_core::install::{fetch::CurlTransport, stick};
use guesthouse_core::{create, guest_graphics, store};
use guesthouse_ui::areas::display::{DisplayAction, DisplayChoice, DisplayField, DisplaySwitch};

use crate::app::App;
use crate::app::message::AppMsg;
use crate::shell::prefs::{PRESET_REFRESH_RATES, PRESET_RESOLUTIONS, Prefs};

#[derive(Default)]
pub struct DisplayState {
    pub explained: Option<String>,
    pub custom_rate: Option<(String, String)>,
}

pub fn act(app: &mut App, action: DisplayAction) {
    let Some(entry) = app.current().cloned() else {
        return;
    };
    let id = entry.machine.id.clone();

    match action {
        DisplayAction::Explain(row) => {
            app.areas.display.explained =
                if app.areas.display.explained.as_deref() == Some(&row) { None } else { Some(row) };
        }
        DisplayAction::ChooseScreenSize(idx) => {
            if let Some(res) = PRESET_RESOLUTIONS.get(idx) {
                let mut sp = Prefs::machine_screen(app.shell.as_ref(), app.custom_support_dir, &id);
                sp.fixed_resolution = (*res).to_string();
                Prefs::set_machine_screen(app.shell.as_ref(), app.custom_support_dir, &id, &sp);
            }
        }
        DisplayAction::ChooseRate(idx) => {
            if let Some(&hz) = PRESET_REFRESH_RATES.get(idx) {
                app.areas.display.custom_rate = None;
                let mut sp = Prefs::machine_screen(app.shell.as_ref(), app.custom_support_dir, &id);
                sp.fixed_refresh_hz = hz;
                Prefs::set_machine_screen(app.shell.as_ref(), app.custom_support_dir, &id, &sp);
            } else {
                let cur =
                    Prefs::machine_screen(app.shell.as_ref(), app.custom_support_dir, &id).fixed_refresh_hz;
                app.areas.display.custom_rate = Some((id, cur.to_string()));
            }
        }
        DisplayAction::ApplyCustomRate => {
            let typed =
                app.areas.display.custom_rate.as_ref().filter(|(m, _)| m == &id).map(|(_, s)| s.clone());
            if let Some(val) = typed {
                match val.trim().parse::<i64>() {
                    Ok(hz) if (30..=240).contains(&hz) => {
                        let mut sp = Prefs::machine_screen(app.shell.as_ref(), app.custom_support_dir, &id);
                        sp.fixed_refresh_hz = hz;
                        Prefs::set_machine_screen(app.shell.as_ref(), app.custom_support_dir, &id, &sp);
                        app.areas.display.custom_rate = None;
                    }
                    _ => app.set_toast("Refresh rate must be between 30 and 240 Hz", true),
                }
            }
        }
        DisplayAction::Toggle(sw) => toggle(app, &id, sw),
        DisplayAction::Choose(choice, idx) => choose(app, &id, entry.is_busy(), choice, idx),
        DisplayAction::InstallDriver => {
            let support = app.support_dir.clone();
            let machines_dir = app.machines_dir();
            let running = entry.is_running();
            let folder = std::path::PathBuf::from(&entry.machine.folder);
            let run_dir = store::run_folder(&machines_dir, &id);
            let tx = app.tx.clone();
            thread::Builder::new()
                .name("driver-update".into())
                .spawn(move || {
                    let dm =
                        driver_update::Machine { support: &support, folder: &folder, run_folder: &run_dir };
                    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
                    let res = driver_update::ask(
                        &dm,
                        DriverAction::Update,
                        running,
                        &mut CurlTransport,
                        now,
                        &mut stick::make,
                    )
                    .or_else(|_| {
                        driver_update::ask(
                            &dm,
                            DriverAction::Install,
                            running,
                            &mut CurlTransport,
                            now,
                            &mut stick::make,
                        )
                    })
                    .map(|p| Some(format!("Driver {} queued for next start", p.version)));
                    let _ = tx.send(AppMsg::JobFinished {
                        label: "Driver Update".into(),
                        machine: None,
                        install_info: None,
                        result: res,
                    });
                })
                .ok();
        }
    }
}

pub fn set_field(app: &mut App, field: DisplayField, value: String) {
    if field == DisplayField::CustomRate
        && let Some(id) = app.current_id()
    {
        app.areas.display.custom_rate = Some((id, value));
    }
}

fn toggle(app: &mut App, id: &str, sw: DisplaySwitch) {
    if sw == DisplaySwitch::Overlay {
        app.prefs.show_screen_statistics = !app.prefs.show_screen_statistics;
        app.prefs.save(&app.support_dir, app.shell.as_ref(), app.custom_support_dir);
        return;
    }
    let mut sp = Prefs::machine_screen(app.shell.as_ref(), app.custom_support_dir, id);
    match sw {
        DisplaySwitch::MatchWindow => sp.follows_window = !sp.follows_window,
        DisplaySwitch::SharpRetina => sp.sharp = !sp.sharp,
        DisplaySwitch::Fullscreen => sp.opens_fullscreen = !sp.opens_fullscreen,
        DisplaySwitch::HideBar => sp.hide_bar = !sp.hide_bar,
        _ => return,
    }
    Prefs::set_machine_screen(app.shell.as_ref(), app.custom_support_dir, id, &sp);
}

fn choose(app: &mut App, id: &str, busy: bool, choice: DisplayChoice, idx: usize) {
    match choice {
        DisplayChoice::FullscreenMonitor => {
            let mut names = vec![String::new()];
            names.extend(app.shell.screen_names());
            if let Some(name) = names.get(idx) {
                app.prefs.fullscreen_monitor = name.clone();
                app.prefs.save(&app.support_dir, app.shell.as_ref(), app.custom_support_dir);
            }
        }
        DisplayChoice::GraphicsMode if !busy => {
            let mode = if idx == 1 { "qemu" } else { "guarded" };
            let machines_dir = app.machines_dir();
            match create::set_graphics(&machines_dir, id, mode) {
                Ok(()) => app.reload_machines(),
                Err(e) => app.set_toast(e, true),
            }
        }
        DisplayChoice::LinuxGpuWay if !busy => {
            let way = if idx == 1 { "kosm" } else { "pvg" };
            let machines_dir = app.machines_dir();
            match guest_graphics::set(&machines_dir, id, way) {
                Ok(()) => app.reload_machines(),
                Err(e) => app.set_toast(e, true),
            }
        }
        _ => {}
    }
}
