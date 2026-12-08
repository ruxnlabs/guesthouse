//! First-run setup: step one checks this PC (reading only), step two takes NVIDIA's driver for the guest
//! out of the user's own copy of its installer, and the last page leads to New Machine. It is offered
//! once by itself, as the GTK app does, and "Run Setup Again" opens it after.

use super::NewMachineMsg;
use crate::app::{App, Message};
use guesthouse_app_core::gpu_support::{NO_GPU_PART, gpu_ready};
use guesthouse_app_core::settings::driver_folder;
use guesthouse_app_core::setup::cards::remember_card;
use guesthouse_app_core::setup::checks::{
    AMD_NEEDS_NO_SETUP, Check, CheckState, INTEL_NEEDS_NO_SETUP, Part, check_pc, gpu_verdict,
};
use guesthouse_app_core::setup::driver::{Extraction, WINDOWS_DRIVER, check_installer, driver_problem};
use guesthouse_app_core::setup::setup_done;
use guesthouse_app_core::{Failure, Result};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

/// The progress before the first share is copied: the installer is still being read.
pub const READING: u32 = u32::MAX;
const OFFERED: &str = "setup_offered";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Check,
    Driver,
    Done,
}

pub struct Setup {
    pub step: Step,
    /// None while it looks.
    pub checks: Option<Vec<Check>>,
    pub file: Option<String>,
    pub copying: Option<(Arc<Extraction>, Arc<AtomicU32>)>,
    /// How the last copy went, or that the files were already here.
    pub verdict: Option<(CheckState, String, String)>,
    pub ready: bool,
    pub setup_folder: PathBuf,
    /// The page's longer words are open.
    pub more_open: bool,
}

pub enum SetupMsg {
    /// Whether setup is to be offered by itself, or for "Run Setup Again", whether it can run.
    Offer {
        asked: bool,
        open: bool,
    },
    Checked(Vec<Check>),
    FilesHere(bool),
    Copied(Result<PathBuf>),
    Remembered(Result<()>),
}

fn answer(msg: SetupMsg) -> Message {
    Message::NewMachine(NewMachineMsg::Setup(msg))
}

/// After the store is read: setup is offered once, on a PC that can run GPU machines and has none.
pub fn offer(app: &mut App) {
    if app.look_only || !app.machines.is_empty() {
        return;
    }
    if app.prefs().get(OFFERED).is_some_and(|value| value != &Value::Bool(false)) {
        return;
    }
    app.jobs.spawn("offer setup", |context| {
        answer(SetupMsg::Offer { asked: false, open: gpu_ready(context) && !setup_done(context) })
    });
}

/// "Run Setup Again". Setup is all about the GPU, so with no GPU support there's nothing it could finish.
pub fn run_again(app: &mut App) {
    app.more_menu_open = false;
    app.jobs.spawn("ready for setup", |context| {
        answer(SetupMsg::Offer { asked: true, open: gpu_ready(context) })
    });
}

fn open(app: &mut App) {
    let setup_folder = app.context.paths.setup_folder();
    app.areas.new_machine.setup = Some(Setup {
        step: Step::Check,
        checks: None,
        file: None,
        copying: None,
        verdict: None,
        ready: false,
        setup_folder,
        more_open: false,
    });
    check(app);
    app.jobs.spawn("look for driver files", |context| {
        answer(SetupMsg::FilesHere(driver_problem(&driver_folder(context)).is_none()))
    });
}

pub fn check(app: &mut App) {
    if let Some(setup) = app.areas.new_machine.setup.as_mut() {
        setup.checks = None;
    }
    app.jobs.spawn("check this pc", |context| answer(SetupMsg::Checked(check_pc(context))));
}

/// Whether this PC's only cards are AMD's or Intel's, which need no more setup, so Next ends it.
pub fn needs_no_setup(checks: &[Check]) -> bool {
    let verdict = gpu_verdict(checks);
    let has_nvidia = checks.iter().any(|check| check.part == Part::Nvidia);
    // The checks look at Intel's cards only on a PC with neither NVIDIA's nor AMD's.
    (verdict.amd && !has_nvidia) || verdict.intel
}

/// The line over the checks, and the whole of it where there's more.
pub fn verdict_line(checks: &[Check]) -> (&'static str, Option<&'static str>) {
    let verdict = gpu_verdict(checks);
    let has_nvidia = checks.iter().any(|check| check.part == Part::Nvidia);
    if verdict.nvidia {
        ("This PC can run Windows with GPU-PV. Nothing has been changed.", None)
    } else if verdict.amd && !has_nvidia {
        ("This PC's AMD card needs no setup.", Some(AMD_NEEDS_NO_SETUP))
    } else if verdict.intel {
        ("This PC's Intel card needs no setup.", Some(INTEL_NEEDS_NO_SETUP))
    } else if verdict.amd {
        (
            "Fix what has a red mark for the NVIDIA card, then check again.",
            Some(
                "Windows can run on the AMD card, which needs no setup. The NVIDIA card can't yet: fix what has a \
                 red mark, then check again.",
            ),
        )
    } else {
        (
            "Fix what has a red mark, then check again.",
            Some(
                "Windows with GPU-PV cannot run yet. Fix what has a red mark, then check again. Plain VMs and \
                 Ubuntu do not need any of this.",
            ),
        )
    }
}

pub fn next(app: &mut App) {
    let Some(setup) = app.areas.new_machine.setup.as_mut() else { return };
    match setup.step {
        Step::Check => {
            let Some(checks) = &setup.checks else { return };
            if needs_no_setup(checks) {
                setup.step = Step::Done;
            } else if gpu_verdict(checks).nvidia {
                setup.step = Step::Driver;
            }
        }
        Step::Driver if setup.ready && setup.copying.is_none() => {
            app.jobs
                .spawn("remember the card", |context| answer(SetupMsg::Remembered(remember_card(context))));
        }
        _ => {}
    }
}

/// The installer chosen: it doesn't run, its driver files are copied out of it.
pub fn copy(app: &mut App, path: String) {
    let Some(setup) = app.areas.new_machine.setup.as_mut() else { return };
    if setup.copying.is_some() {
        return;
    }
    let extraction = Arc::new(Extraction::new(&path));
    let progress = Arc::new(AtomicU32::new(READING));
    setup.file = Some(path.clone());
    setup.verdict = None;
    setup.copying = Some((extraction.clone(), progress.clone()));
    app.jobs.spawn("copy the driver", move |context| {
        let copied = check_installer(&path).and_then(|()| {
            if extraction.cancelled() {
                return Err(Failure::new("Stopped."));
            }
            extraction.run(context, &|percent| progress.store(percent, Ordering::Relaxed))
        });
        answer(SetupMsg::Copied(copied))
    });
}

pub fn stop(app: &mut App) {
    if let Some((extraction, _)) =
        app.areas.new_machine.setup.as_ref().and_then(|setup| setup.copying.as_ref())
    {
        extraction.cancel();
    }
}

pub fn close(app: &mut App) {
    stop(app);
    app.areas.new_machine.setup = None;
}

fn files_ready(setup: &mut Setup, text: String) {
    setup.ready = true;
    setup.verdict = Some((CheckState::Ok, format!("Driver {WINDOWS_DRIVER} is ready"), text));
}

pub fn took(app: &mut App, msg: SetupMsg) {
    if let SetupMsg::Offer { asked, open: can } = msg {
        if !asked && can {
            app.remember(json!({ OFFERED: true }).as_object().cloned().unwrap_or_default());
        }
        match (asked, can) {
            (_, true) => open(app),
            (true, false) => app.problem(NO_GPU_PART),
            (false, false) => {}
        }
        return;
    }
    let Some(setup) = app.areas.new_machine.setup.as_mut() else { return };
    match msg {
        SetupMsg::Offer { .. } => {}
        SetupMsg::Checked(checks) => setup.checks = Some(checks),
        SetupMsg::FilesHere(true) => files_ready(
            setup,
            "These files are already here. Go on, or choose the installer to copy them again.".to_owned(),
        ),
        SetupMsg::FilesHere(false) => {}
        SetupMsg::Copied(copied) => {
            setup.copying = None;
            match copied {
                Ok(folder) => files_ready(setup, format!("The files are in {}.", folder.display())),
                Err(failure) => {
                    setup.verdict =
                        Some((CheckState::Failed, "Driver Files Not Copied".to_owned(), failure.0))
                }
            }
        }
        SetupMsg::Remembered(Ok(())) => setup.step = Step::Done,
        SetupMsg::Remembered(Err(failure)) => app.problem(failure.0),
    }
}
