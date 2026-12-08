//! The Display area's preview stages: each a name for `GUESTHOUSE_APP_PREVIEW` and what it does to
//! the app with the made-up machines (`preview/mod.rs`). The preview runs no job, so what the area
//! reads from files is made up here as well.

use super::{Stage, on};
use crate::actions::display::facts::{DisplayFacts, WindowsCards};
use crate::app::App;
use guesthouse_app_core::card_choice::CardChoice;
use guesthouse_app_core::display::{Driver, RunningScreen, ScreenHdr};
use guesthouse_app_core::gpu_maker::GpuMaker;
use guesthouse_app_core::tasks::State;
use guesthouse_ui::areas::placement::CardId;

pub const STAGES: &[Stage] = &[
    ("display", |app| {
        app.tab = on(CardId::Screen);
        made_up(app, "w11");
    }),
    ("display-busy", |app| {
        app.tab = on(CardId::Screen);
        if let Some(entry) = app.entry_mut("w11") {
            entry.status.busy = true;
            entry.status.step = "Installing the display driver".into();
        }
    }),
    ("display-running", |app| {
        app.tab = on(CardId::Screen);
        made_up(app, "w11");
        if let Some(facts) = app.areas.display.facts.as_mut() {
            facts.package = true;
            facts.driver.running =
                Some(RunningScreen { on_driver: false, width: 1920, height: 1080, hz: 60, hdr: false });
        }
        app.areas.display.custom = Some(("w11".into(), "500".into()));
        app.areas.display.refused = Some(("w11".into(), "A refresh rate is from 30 to 360 Hz.".into()));
        app.areas.display.explained = Some("refresh-rate".into());
        if let Some(entry) = app.entry_mut("w11") {
            entry.status.state = State::Running;
            entry.status.slot = Some(1);
            entry.status.screen = "1920x1080 at 60 Hz on the basic display".into();
        }
    }),
    ("display-gpu", |app| {
        app.tab = on(CardId::Gpu);
        made_up(app, "w11");
    }),
    ("display-gpu-ubuntu", |app| {
        app.tab = on(CardId::Gpu);
        app.selected = Some("ubuntu".into());
        made_up(app, "ubuntu");
    }),
    ("display-gpu-plain", |app| {
        app.tab = on(CardId::Gpu);
        app.selected = Some("plain".into());
        made_up(app, "plain");
        app.areas.display.explained = Some("linux-gpu-setup".into());
        if let Some(entry) = app.entry_mut("plain") {
            entry.status.state = State::Running;
            entry.status.slot = Some(1);
        }
    }),
    ("display-gpu-macos", |app| {
        app.tab = on(CardId::Gpu);
        app.selected = Some("plain".into());
        made_up(app, "plain");
        if let Some(entry) = app.entry_mut("plain") {
            entry.machine.name = "macOS".into();
            entry.machine.opencore = "OpenCore.qcow2".into();
        }
    }),
    ("display-gpu-android", |app| {
        app.tab = on(CardId::Gpu);
        app.selected = Some("plain".into());
        made_up(app, "plain");
        if let Some(entry) = app.entry_mut("plain") {
            entry.machine.name = "Android".into();
            entry.machine.android_data = "android-data.qcow2".into();
            entry.machine.android_play = true;
        }
        if let Some(facts) = app.areas.display.facts.as_mut() {
            facts.render_cards = vec![
                ("0000:01:00.0".into(), "NVIDIA GeForce RTX 5090 at 0000:01:00.0".into()),
                ("0000:0c:00.0".into(), "Radeon AI PRO R9700 at 0000:0c:00.0".into()),
            ];
        }
    }),
    ("display-advanced", |app| {
        app.tab = on(CardId::GraphicsTuning);
        made_up(app, "w11");
        app.areas.display.explained = Some("DirectFrames".into());
    }),
];

/// What the facts job would have read on a PC with two NVIDIA cards and an AMD one.
pub(super) fn made_up(app: &mut App, id: &str) {
    let card = |pci: &str, label: &str| CardChoice {
        maker: GpuMaker::Nvidia,
        pci: pci.into(),
        address: pci.into(),
        label: label.into(),
        device: 0,
    };
    let mut facts = DisplayFacts::unknown(id);
    facts.hdr = ScreenHdr::ToolkitCant;
    facts.driver.driver = Driver::Absent;
    facts.amd_cards = vec![("0000:0c:00.0".into(), "Radeon AI PRO R9700 at 0000:0c:00.0".into())];
    facts.windows = Some(WindowsCards {
        choices: vec![
            card("", "NVIDIA GeForce RTX 5090 at 0000:01:00.0"),
            card("0000:02:00.0", "NVIDIA GeForce RTX 3080 Ti at 0000:02:00.0"),
        ],
        offered: 3,
        own_card_here: true,
    });
    app.areas.display.facts = Some(facts);
}
