use guesthouse_app_core::headless::run_cli;
use std::env;
use std::process::ExitCode;

pub fn main() -> ExitCode {
    let arguments: Vec<String> = env::args().skip(1).collect();
    ExitCode::from(run_cli(&arguments))
}
