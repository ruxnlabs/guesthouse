//! What runs by itself changes nothing: the jobs the app starts with and each tick's looks, on every
//! tab of every machine, off and running, leave every file and folder of the scratch store, the
//! machines' folders and the configuration as they were. A look-only start too; a full start may
//! do only what GTK's did as it started, and the ticks after it nothing.

use super::{app_with, machines};
use crate::app::{App, Message};
use guesthouse_app_core::tasks::State;
use guesthouse_app_core::testing::Scratch;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Every file and folder under the scratch root, but the log's and the runtime folders: its size,
/// mode and modification time.
fn every_file(scratch: &Scratch, app: &App) -> BTreeMap<PathBuf, (u64, u32, i64, i64)> {
    let skipped = [&app.context.paths.state, &app.context.paths.runtime];
    let mut found = BTreeMap::new();
    let mut folders = vec![scratch.root().to_path_buf()];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if skipped.iter().any(|skip| path.starts_with(skip)) {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
            if meta.is_dir() {
                folders.push(path.clone());
            }
            let key = path.strip_prefix(scratch.root()).unwrap_or(&path).to_path_buf();
            found.insert(key, (meta.len(), meta.mode(), meta.mtime(), meta.mtime_nsec()));
        }
    }
    found
}

/// What differs between two lists, for the failure's message.
fn changes(
    before: &BTreeMap<PathBuf, (u64, u32, i64, i64)>,
    after: &BTreeMap<PathBuf, (u64, u32, i64, i64)>,
) -> Vec<String> {
    let mut said = Vec::new();
    for (path, was) in before {
        match after.get(path) {
            None => said.push(format!("gone: {}", path.display())),
            Some(now) if now != was => said.push(format!("changed: {}", path.display())),
            Some(_) => {}
        }
    }
    said.extend(
        after
            .keys()
            .filter(|path| !before.contains_key(*path))
            .map(|path| format!("made: {}", path.display())),
    );
    said
}

/// Runs the held jobs, and what they asked for in turn, but not the update check, which asks the
/// network and writes nothing.
fn run_all(app: &mut App) -> Vec<String> {
    let mut ran = Vec::new();
    for _ in 0..4 {
        let jobs = app.jobs.take();
        if jobs.is_empty() {
            break;
        }
        for job in jobs {
            if job.what == "look for an update" {
                continue;
            }
            ran.push(job.what.clone());
            let answer = (job.run)(&app.context.clone());
            app.update(answer);
        }
    }
    ran
}

/// The two machines with their disks made, so the reads have something to read.
fn with_disks(scratch: &Scratch) -> App {
    let app = app_with(scratch, machines(scratch));
    for entry in &app.machines {
        let disk = &entry.machine.disk;
        std::fs::create_dir_all(Path::new(disk).parent().unwrap()).unwrap();
        let made =
            Command::new("qemu-img").args(["create", "-q", "-f", "qcow2", disk, "1G"]).status().unwrap();
        assert!(made.success());
    }
    app
}

/// Every tab of every machine, off and then running, a few ticks each, every job run.
fn look_everywhere(app: &mut App) -> Vec<String> {
    let mut ran = Vec::new();
    let ids: Vec<String> = app.machines.iter().map(|entry| entry.machine.id.clone()).collect();
    for state in [State::Off, State::Running] {
        for id in &ids {
            if let Some(entry) = app.entry_mut(id) {
                entry.status.state = state;
                entry.status.slot = (state == State::Running).then_some(1);
            }
            app.selected = Some(id.clone());
            for tab in crate::view_model::tabs() {
                app.tab = tab;
                for _ in 0..3 {
                    app.update(Message::Tick);
                    ran.extend(run_all(app));
                }
            }
        }
    }
    ran
}

#[test]
fn a_look_only_start_and_every_tick_after_it_change_no_file() {
    let scratch = Scratch::new();
    let mut app = with_disks(&scratch);
    app.look_only = true;
    let before = every_file(&scratch, &app);
    app.start();
    let mut ran = run_all(&mut app);
    ran.extend(look_everywhere(&mut app));
    let after = every_file(&scratch, &app);
    assert_eq!(changes(&before, &after), Vec::<String>::new(), "after {ran:?}");
    for asked in ["read the store", "look", "network facts w11", "devices facts w11", "display facts w11"] {
        assert!(ran.iter().any(|what| what == asked), "{asked} never ran: {ran:?}");
    }
}

#[test]
fn after_a_full_start_the_ticks_change_no_file() {
    let scratch = Scratch::new();
    let mut app = with_disks(&scratch);
    // What GTK's start did too: the import of an older store, the HDR probe's answer, pairing left open.
    app.start();
    run_all(&mut app);
    let before = every_file(&scratch, &app);
    let ran = look_everywhere(&mut app);
    let after = every_file(&scratch, &app);
    assert_eq!(changes(&before, &after), Vec::<String>::new(), "after {ran:?}");
}
