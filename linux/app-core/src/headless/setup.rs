//! First-run setup, step by step as the wizard does it: what this PC has, NVIDIA's driver for the guest,
//! and the card.

use super::json_out::Output;
use crate::context::Context;
use crate::failure::Result;
use crate::linux::amd::amd_cards;
use crate::settings::driver_folder;
use crate::setup::cards::{chosen_card, find_cards, remember_card, remember_card_at};
use crate::setup::checks::{
    AMD_NEEDS_NO_SETUP, Check, CheckState, INTEL_NEEDS_NO_SETUP, Part, check_pc, gpu_verdict,
};
use crate::setup::driver::{Extraction, WINDOWS_DRIVER, check_installer, driver_problem};
use serde_json::{Map, Value, json};
use std::cell::{Cell, RefCell};
use std::io::Write;
use std::path::PathBuf;

const CANNOT_RUN: &str = "Windows with GPU-PV cannot run yet. Fix what is marked failed, then run setup again. \
                          Plain VMs and Ubuntu do not need any of this.";
/// The copy says how far it is at each step of this many percent.
const PERCENT_STEP: u32 = 10;

fn state_word(state: CheckState) -> &'static str {
    match state {
        CheckState::Ok => "ok",
        CheckState::Warning => "warning",
        CheckState::Failed => "failed",
    }
}

fn part_word(part: Part) -> &'static str {
    match part {
        Part::Pc => "pc",
        Part::Nvidia => "nvidia",
        Part::Amd => "amd",
        Part::Intel => "intel",
    }
}

fn checks_json(checks: &[Check]) -> Value {
    let items: Vec<Value> = checks
        .iter()
        .map(|check| {
            json!({
                "title": check.title,
                "state": state_word(check.state),
                "text": check.text,
                "fix": check.fix,
                "part": part_word(check.part),
            })
        })
        .collect();
    Value::Array(items)
}

pub(super) fn setup(
    context: &Context,
    driver: Option<&str>,
    card: Option<&str>,
    out: &mut Output<'_>,
) -> Result<()> {
    setup_after_out(context, &check_pc(context), driver, card, out)
}

/// The steps once the PC has been looked at, so a test can say what was found.
#[cfg(test)]
pub(super) fn setup_after(
    context: &Context,
    checks: &[Check],
    driver: Option<&str>,
    card: Option<&str>,
    out: &mut dyn Write,
) -> Result<()> {
    setup_after_out(context, checks, driver, card, &mut Output::text(out))
}

pub(super) fn setup_after_out(
    context: &Context,
    checks: &[Check],
    driver: Option<&str>,
    card: Option<&str>,
    out: &mut Output<'_>,
) -> Result<()> {
    if !out.is_json() {
        let mut plain = out.plain();
        for check in checks {
            writeln!(plain, "{:<8} {}: {}", state_word(check.state), check.title, check.text)?;
            if check.state != CheckState::Ok && !check.fix.is_empty() {
                writeln!(plain, "         {}", check.fix)?;
            }
        }
    }
    // An AMD card that can't run Windows doesn't stop setup for the NVIDIA card beside it.
    let stopped = checks.iter().any(|check| check.state == CheckState::Failed && check.part != Part::Amd);
    let amd_only = find_cards(context).is_empty() && !amd_cards(context).is_empty();
    // The checks look at Intel's cards only where there is neither maker's, so a check about one says so.
    let intel_only = checks.iter().any(|check| check.part == Part::Intel);
    let verdict = gpu_verdict(checks);
    if stopped || (amd_only && !verdict.amd) || (intel_only && !verdict.intel) {
        let mut fields = Map::new();
        fields.insert("checks".to_owned(), checks_json(checks));
        return out.fail_with(fields, CANNOT_RUN.to_owned());
    }
    if amd_only {
        if out.is_json() {
            return out.write_json(&json!({
                "ready": true,
                "checks": checks_json(checks),
                "driver": Value::Null,
                "card": Value::Null,
                "note": AMD_NEEDS_NO_SETUP,
            }));
        }
        return Ok(writeln!(out.plain(), "{AMD_NEEDS_NO_SETUP}")?);
    }
    if intel_only {
        if out.is_json() {
            return out.write_json(&json!({
                "ready": true,
                "checks": checks_json(checks),
                "driver": Value::Null,
                "card": Value::Null,
                "note": INTEL_NEEDS_NO_SETUP,
            }));
        }
        return Ok(writeln!(out.plain(), "{INTEL_NEEDS_NO_SETUP}")?);
    }
    let driver_path = if let Some(installer) = driver {
        copy_driver(context, installer, &mut out.progress())?
    } else if driver_problem(&driver_folder(context)).is_none() {
        if !out.is_json() {
            writeln!(out.plain(), "Driver {WINDOWS_DRIVER} is ready. Its files are already here.")?;
        }
        driver_folder(context)
    } else {
        let mut fields = Map::new();
        fields.insert("checks".to_owned(), checks_json(checks));
        return out.fail_with(
            fields,
            format!(
                "NVIDIA's driver {WINDOWS_DRIVER} for Windows is needed. Download it from NVIDIA and run setup with \
                 --driver PATH, the installer's .exe."
            ),
        );
    };
    match card {
        Some(pci) => remember_card_at(context, pci)?,
        None => remember_card(context)?,
    }
    let chosen = chosen_card(context);
    if out.is_json() {
        return out.write_json(&json!({
            "ready": true,
            "checks": checks_json(checks),
            "driver": {
                "version": WINDOWS_DRIVER,
                "folder": driver_path.display().to_string(),
            },
            "card": chosen.map(|card| json!({"name": card.name, "pci": card.pci})),
            "note": Value::Null,
        }));
    }
    let mut plain = out.plain();
    if let Some(chosen) = chosen {
        writeln!(plain, "The card is the {} at {}.", chosen.name, chosen.pci)?;
    }
    Ok(writeln!(
        plain,
        "Guesthouse is ready. All that is left is a Windows 11 ISO, or an Ubuntu server ISO."
    )?)
}

fn copy_driver(context: &Context, installer: &str, out: &mut dyn Write) -> Result<PathBuf> {
    check_installer(installer)?;
    writeln!(out, "Copying the driver's files")?;
    let (said, out) = (Cell::new(0), RefCell::new(out));
    let folder = Extraction::new(installer).run(context, &|percent| {
        let step = percent / PERCENT_STEP;
        if step > said.get() {
            said.set(step);
            let _ = writeln!(out.borrow_mut(), "{percent}%");
        }
    })?;
    writeln!(out.borrow_mut(), "The files are in {}.", folder.display())?;
    Ok(folder)
}
