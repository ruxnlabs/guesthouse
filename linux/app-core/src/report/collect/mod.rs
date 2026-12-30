//! Gathers what goes into a report, each part from a list of its own. Nothing is taken by looking
//! through a folder for whatever is there, so nothing gets in that nobody chose.
//!
//! One thing that can't be read never stops the rest. It goes in the manifest instead, with why, and
//! the command that would get it if there is one.

mod app_files;
mod card_memory;
mod card_memory_amd;
mod command;
mod crashes;
mod extras;
mod guest_logs;
mod host_checks;
mod host_facts;
mod kernel_log;
mod machine_files;
mod run_logs;
mod running;
mod test_report;

pub use machine_files::{chosen_machine, latest_machine};

use super::kind::ProblemKind;
use super::summary::{self, Summary};
use crate::context::Context;
use crate::machine::Machine;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

/// The most of a file that's read. The bundle trims each to far less, keeping its start and its end,
/// so this only saves reading a huge log whole each time a choice in the dialog changes.
const MOST_READ_BYTES: u64 = 64 << 20;
/// Of that, how much comes from the start.
const READ_START_BYTES: u64 = 8 << 20;

/// What the tester chose about a report.
#[derive(Debug, Clone, Default)]
pub struct Request {
    /// The machine the report is about. None is one with no machine, such as an app that won't open.
    pub machine: Option<Machine>,
    pub kind: ProblemKind,
    /// What the guest wrote to its serial port. The app's own log also quotes some of the guest's
    /// answers to its scripts, and those stay.
    pub guest_serial: bool,
    /// What the guest's agent can say about it, which needs the machine running.
    pub guest_logs: bool,
    /// Facts only the running app knows, such as the GTK and libadwaita it loaded.
    pub app_facts: Vec<(String, String)>,
}

/// A file of the report, as text, before it's scrubbed or trimmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// Its path in the bundle.
    pub name: String,
    pub text: String,
}

/// Something that would have gone in, and didn't.
/// A part that isn't in the report, why, and how to get it by hand, as every host's manifest says.
pub use guesthouse_report_core::manifest::Missing;

#[derive(Debug, Clone, Default)]
pub struct Collection {
    pub items: Vec<Item>,
    pub missing: Vec<Missing>,
    /// Lines for the manifest that explain what's there and what isn't.
    pub notes: Vec<String>,
    pub summary: Summary,
    /// The ID of the machine it's about, which is taken out of every file as `<machine>`.
    pub machine: Option<String>,
    /// Whether it has any logs of the machine running, from a run folder or the kept copy.
    pub has_run_logs: bool,
    /// Whether the machine was running when the report was gathered.
    pub machine_running: bool,
}

impl Collection {
    pub fn add(&mut self, name: &str, text: String) {
        self.items.push(Item { name: name.to_owned(), text });
    }

    pub fn miss(&mut self, name: &str, reason: &str, how: Option<&str>) {
        self.missing.push(Missing {
            name: name.to_owned(),
            reason: reason.to_owned(),
            how: how.map(str::to_owned),
        });
    }

    /// A file that should be there, so its absence goes in the manifest.
    fn add_file(&mut self, name: &str, path: &Path) {
        match read_bounded(path) {
            Ok(text) => self.add(name, text),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                self.miss(name, "there is no such file", None)
            }
            Err(error) => self.miss(name, &format!("it could not be read: {error}"), None),
        }
    }

    /// A file of a run folder, if it's there: only a plain file, and no link is followed at any component.
    fn add_run_file_in(&mut self, name: &str, folder: &Path, rel: &str) {
        match crate::run_files::open_run_file_in(folder, rel).and_then(read_bounded_from) {
            Ok(text) => self.add(name, text),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => self.miss(name, &format!("it could not be read: {error}"), None),
        }
    }

    /// A file that's only there in some runs, so it being missing says nothing.
    fn add_file_if_there(&mut self, name: &str, path: &Path) {
        if path.exists() {
            self.add_file(name, path);
        }
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.items.iter().map(|item| item.name.as_str())
    }
}

/// Everything the request asks for. It reads and runs only things that change nothing.
pub fn collect(context: &Context, request: &Request) -> Collection {
    let mut found = Collection::default();
    found.summary.set(summary::VERSION, crate::updates::VERSION);
    found.machine = request.machine.as_ref().map(|machine| machine.id.clone());
    found.summary.set(summary::KIND, request.kind.word());
    app_files::collect(context, &mut found);
    if let Some(machine) = &request.machine {
        found.summary.set(summary::MACHINE, machine.kind_name());
        machine_files::collect(context, machine, &mut found);
        run_logs::collect(context, machine, request, &mut found);
        guest_logs::collect(context, machine, request, &mut found);
        test_report::collect(context, machine, &mut found);
    } else {
        found
            .notes
            .push("No machine was chosen, so no machine's files or logs are in this report.".to_owned());
    }
    host_facts::collect(context, request, &mut found);
    host_checks::collect(context, &mut found);
    card_memory::collect(&mut found);
    card_memory_amd::collect(&mut found);
    kernel_log::collect(&mut found);
    crashes::collect(request.kind, &mut found);
    running::collect(context, request.machine.as_ref(), &mut found);
    extras::collect(context, request, &mut found);
    found
}

/// A file as text, or its start and its end if it's bigger than `MOST_READ_BYTES`.
fn read_bounded(path: &Path) -> io::Result<String> {
    read_bounded_from(File::open(path)?)
}

fn read_bounded_from(mut file: File) -> io::Result<String> {
    let size = file.metadata()?.len();
    if size <= MOST_READ_BYTES {
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;
        return Ok(String::from_utf8_lossy(&data).into_owned());
    }
    let mut start = vec![0; READ_START_BYTES as usize];
    file.read_exact(&mut start)?;
    let end_bytes = MOST_READ_BYTES - READ_START_BYTES;
    file.seek(SeekFrom::Start(size - end_bytes))?;
    let mut end = Vec::new();
    file.read_to_end(&mut end)?;
    let left_out = size - MOST_READ_BYTES;
    Ok(format!(
        "{}\n[{left_out} bytes left out here]\n{}",
        String::from_utf8_lossy(&start),
        String::from_utf8_lossy(&end)
    ))
}
