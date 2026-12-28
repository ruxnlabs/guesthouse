// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! macOS main entrypoint for `guesthouse-vm`.

use guesthouse_core::{cli, store};
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

pub fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let machines = guesthouse_core::environment::development("GUESTHOUSE_MACHINES")
        .filter(|s| !s.is_empty() && !guesthouse_core::environment::isolated())
        .map(PathBuf::from)
        .or_else(store::default_folder);
    let Some(machines) = machines else {
        let mut stdout = io::stdout();
        let mut stderr = io::stderr();
        return ExitCode::from(cli::report_missing_machines_folder(&args, &mut stdout, &mut stderr));
    };
    ExitCode::from(cli::run_cli(&machines, &args))
}
