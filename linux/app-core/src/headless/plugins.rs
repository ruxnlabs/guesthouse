//! `plugins`: the plugins on this PC, adding one from a folder, turning one on or off for a machine,
//! setting one of its settings, removing one and reading its program's log, by the calls the app's
//! Plugins card makes. Turning a
//! plugin on says what it asks for first, with the SHA-256 of the folder that is so, and goes ahead
//! only with `--yes` and that SHA-256, as the card asks first: a plugin that changed in between asks
//! again.
//! A running machine starts or ends the plugin at once.

use super::args::PluginsChange;
use super::json_out::Output;
use super::pick::find;
use crate::context::Context;
use crate::failure::Result;
use crate::machine::Machine;
use crate::plugins::{
    self, Enabling, OnMachine, PluginRun, disable, enable, install, listing, log_file, on_machine,
    read_state, set_setting, socket_path,
};
use crate::processes::running_machine;
use crate::slots;
use guesthouse_plugins_core::{Entry, Run, Scope, SettingValue, and_list};
use serde_json::{Map, Value, json};
use std::fs;
use std::io::Write;

/// How much of a plugin's log `logs` prints.
const LOG_LINES: usize = 40;

pub(super) fn run(context: &Context, change: &PluginsChange<'_>, out: &mut Output<'_>) -> Result<()> {
    match *change {
        PluginsChange::List { machine } => {
            let machine = machine.map(|name| find(context, name)).transpose()?;
            list(context, machine.as_ref(), out)
        }
        PluginsChange::Install { folder } => add(context, folder, out),
        PluginsChange::Enable { machine, plugin, yes } => {
            turn_on(context, &find(context, machine)?, plugin, yes, out)
        }
        PluginsChange::Disable { machine, plugin } => {
            let machine = find(context, machine)?;
            disable(context, &machine, plugin)?;
            if out.is_json() {
                return out.write_json(&json!({
                    "machine_id": machine.id,
                    "machine_name": machine.name,
                    "plugin": plugin,
                    "enabled": false,
                }));
            }
            Ok(writeln!(out.plain(), "{plugin} is off for {}.", machine.name)?)
        }
        PluginsChange::Set { machine, plugin, key, value } => {
            let machine = find(context, machine)?;
            let (value, scope) = set_setting(context, &machine, plugin, key, value)?;
            if out.is_json() {
                let scope_word = match scope {
                    Scope::Machine => "machine",
                    Scope::App => "app",
                };
                return out.write_json(&json!({
                    "machine_id": machine.id,
                    "machine_name": machine.name,
                    "plugin": plugin,
                    "key": key,
                    "value": value,
                    "scope": scope_word,
                }));
            }
            let whose = match scope {
                Scope::Machine => machine.name.clone(),
                Scope::App => "every machine".to_owned(),
            };
            Ok(writeln!(out.plain(), "{plugin}'s {key} is {} on {whose}.", said_value(&value))?)
        }
        PluginsChange::Remove { plugin, yes } => remove(context, plugin, yes, out),
        PluginsChange::Logs { machine, plugin } => {
            logs(context, &find(context, machine)?, plugin, &mut out.plain())
        }
    }
}

/// A value as a person types it for `set`.
fn said_value(value: &SettingValue) -> String {
    match value {
        SettingValue::Toggle(true) => "on".to_owned(),
        SettingValue::Toggle(false) => "off".to_owned(),
        SettingValue::Number(number) => number.to_string(),
        SettingValue::Text(text) => format!("\"{}\"", guesthouse_basics::text::shown(text, false)),
    }
}

fn run_word(entry: &Entry) -> &'static str {
    match entry.manifest.run() {
        Run::Program(_) => "program",
        Run::External => "external",
        Run::Nothing => "none",
    }
}

/// How each plugin runs on a running machine, by its host's note, with the socket's folder.
fn running(context: &Context, machine: &Machine) -> Option<(std::path::PathBuf, plugins::HostState)> {
    let (number, _) = running_machine(context, machine)?;
    let slot = Some(slots::number(number));
    plugins::pid(context, slot)?;
    let notes = context.notes_folder(slot);
    let state = read_state(&notes);
    Some((notes, state))
}

fn list(context: &Context, machine: Option<&Machine>, out: &mut Output<'_>) -> Result<()> {
    let listing = listing(context);
    let standing: Vec<Option<OnMachine>> = match machine {
        Some(machine) => on_machine(context, machine, &listing).into_iter().map(Some).collect(),
        None => vec![None; listing.entries.len()],
    };
    let host = machine.and_then(|machine| running(context, machine));
    let run_of = |id: &str| host.as_ref().and_then(|(_, state)| state.plugins.get(id));
    if out.is_json() {
        let items: Vec<Value> = listing
            .entries
            .iter()
            .zip(&standing)
            .map(|(entry, on)| {
                let manifest = &entry.manifest;
                let mut item = json!({
                    "id": manifest.id,
                    "name": manifest.name,
                    "version": manifest.version,
                    "source": entry.source.word(),
                    "folder": entry.folder,
                    "run": run_word(entry),
                    "capabilities": manifest.capabilities,
                    "settings": manifest.settings,
                });
                if let Some(description) = &manifest.description {
                    item["description"] = json!(description);
                }
                if let (Some(on), Some(machine)) = (on, machine) {
                    item["machine"] = on_json(
                        context,
                        machine,
                        on,
                        run_of(&manifest.id),
                        host.as_ref().map(|(notes, _)| notes),
                    );
                }
                item
            })
            .collect();
        let all = json!({"plugins": items, "problems": listing.problems});
        return out.write_json(&all);
    }
    let mut plain = out.plain();
    let rows: Vec<[String; 4]> = listing
        .entries
        .iter()
        .zip(&standing)
        .map(|(entry, on)| {
            let manifest = &entry.manifest;
            let said = match (on, run_of(&manifest.id)) {
                (Some(on), Some(run)) if on.enabled && on.waits.is_none() => run.sentence(),
                (Some(on), _) => on.sentence(),
                (None, _) => manifest.name.clone(),
            };
            [manifest.id.clone(), manifest.version.clone(), entry.source.word().to_owned(), said]
        })
        .collect();
    let width = |column: usize| rows.iter().map(|row| row[column].chars().count()).max().unwrap_or(0) + 1;
    let (ids, versions, sources) = (width(0), width(1), width(2));
    for [id, version, source, said] in &rows {
        writeln!(plain, "{id:ids$} {version:versions$} {source:sources$} {said}")?;
    }
    if rows.is_empty() && listing.problems.is_empty() {
        let folder = context.paths.your_plugins();
        writeln!(
            plain,
            "There are no plugins yet. plugins install ZIP_OR_FOLDER adds one to {}.",
            folder.display()
        )?;
    }
    for problem in &listing.problems {
        writeln!(plain, "{}", guesthouse_basics::text::shown(problem, false))?;
    }
    Ok(())
}

fn on_json(
    context: &Context,
    machine: &Machine,
    on: &OnMachine,
    run: Option<&PluginRun>,
    notes: Option<&std::path::PathBuf>,
) -> Value {
    let id = &on.entry.manifest.id;
    let mut item = json!({
        "enabled": on.enabled,
        "waits": on.waits.as_ref().map(|waits| waits.sentence(&on.entry.manifest.name)),
        "unfit": on.unfit,
        "log": log_file(context, &machine.id, id),
        "settings": on.settings,
    });
    if let Some(run) = run {
        item["state"] = json!(run.state);
        item["connected"] = json!(run.connected);
        item["reason"] = json!(run.reason);
        item["status"] = json!(run.said);
        item["socket"] = json!(notes.map(|notes| socket_path(notes, id)));
    }
    item
}

fn add(context: &Context, folder: &str, out: &mut Output<'_>) -> Result<()> {
    let had = listing(context);
    let entry = install(context, std::path::Path::new(folder))?;
    let manifest = &entry.manifest;
    let replaced = had.find(&manifest.id).is_some_and(|before| before.source == entry.source);
    if out.is_json() {
        return out.write_json(&json!({
            "id": manifest.id,
            "name": manifest.name,
            "version": manifest.version,
            "folder": entry.folder,
            "replaced": replaced,
            "capabilities": manifest.capabilities,
        }));
    }
    let mut plain = out.plain();
    writeln!(plain, "Added {} {} as {}.", manifest.name, manifest.version, manifest.id)?;
    if replaced {
        writeln!(plain, "It takes the place of the copy before, so a machine that had that on asks again.")?;
    }
    let asks: Vec<String> = manifest.capabilities.clone();
    if !asks.is_empty() {
        writeln!(plain, "It asks for {}.", and_list(&asks))?;
    }
    Ok(writeln!(plain, "plugins enable MACHINE {} turns it on for a machine.", manifest.id)?)
}

fn turn_on(
    context: &Context,
    machine: &Machine,
    plugin: &str,
    yes: Option<&str>,
    out: &mut Output<'_>,
) -> Result<()> {
    match enable(context, machine, plugin, yes)? {
        Enabling::Done => {
            if out.is_json() {
                return out.write_json(&json!({
                    "machine_id": machine.id,
                    "machine_name": machine.name,
                    "plugin": plugin,
                    "enabled": true,
                }));
            }
            Ok(writeln!(out.plain(), "{plugin} is on for {}.", machine.name)?)
        }
        Enabling::Asks { why, sentences, sha256 } => {
            let name = plugin_name(context, plugin);
            let reason = why.sentence(&name);
            let mut said = reason.clone();
            for sentence in &sentences {
                said.push('\n');
                said.push_str(sentence);
            }
            if yes.is_some() {
                said.insert_str(0, "Its folder isn't the one --sha256 names any more, so it asks again.\n");
            }
            let message = format!("{said}\nRun it again with --yes --sha256 {sha256} to turn it on.");
            let mut fields = Map::new();
            fields.insert("machine_id".to_owned(), json!(machine.id));
            fields.insert("machine_name".to_owned(), json!(machine.name));
            fields.insert("plugin".to_owned(), json!(plugin));
            fields.insert("plugin_name".to_owned(), json!(name));
            fields.insert("reason".to_owned(), json!(reason));
            fields.insert("permissions".to_owned(), json!(sentences));
            fields.insert("sha256".to_owned(), json!(sha256));
            fields.insert("changed_since_sha256".to_owned(), json!(yes.is_some()));
            out.confirm(fields, message)
        }
    }
}

fn plugin_name(context: &Context, plugin: &str) -> String {
    listing(context).find(plugin).map_or_else(|| plugin.to_owned(), |entry| entry.manifest.name.clone())
}

fn remove(context: &Context, plugin: &str, yes: bool, out: &mut Output<'_>) -> Result<()> {
    if !yes {
        let name = plugin_name(context, plugin);
        let message = format!(
            "This takes {name} off every machine and deletes your copy of it. Run it again with --yes to go on."
        );
        let mut fields = Map::new();
        fields.insert("plugin".to_owned(), json!(plugin));
        fields.insert("plugin_name".to_owned(), json!(name));
        return out.confirm(fields, message);
    }
    let entry = plugins::remove(context, plugin)?;
    if out.is_json() {
        return out.write_json(&json!({
            "plugin": entry.manifest.id,
            "plugin_name": entry.manifest.name,
            "removed": true,
        }));
    }
    Ok(writeln!(out.plain(), "Removed {}.", entry.manifest.name)?)
}

fn logs(context: &Context, machine: &Machine, plugin: &str, out: &mut dyn Write) -> Result<()> {
    let file = log_file(context, &machine.id, plugin);
    writeln!(out, "Log: {}", file.display())?;
    let text = fs::read_to_string(&file).unwrap_or_default();
    if text.is_empty() {
        return Ok(writeln!(out, "Its program has written nothing on {} yet.", machine.name)?);
    }
    let lines: Vec<&str> = text.lines().collect();
    for line in &lines[lines.len().saturating_sub(LOG_LINES)..] {
        writeln!(out, "{}", guesthouse_basics::text::shown(line, false))?;
    }
    Ok(())
}
