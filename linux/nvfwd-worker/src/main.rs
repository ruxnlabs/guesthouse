// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Command line entry point for the nvfwd worker.
#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use guesthouse_nvfwd_worker::{Config, HELP, WORKER_NAME, run};
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.iter().any(|s| s == "--help") {
        println!("{HELP}");
        return std::process::ExitCode::SUCCESS;
    }
    if args.iter().any(|s| s == "--version") {
        println!("{WORKER_NAME} {}", env!("CARGO_PKG_VERSION"));
        return std::process::ExitCode::SUCCESS;
    }
    let cfg = Config::parse(args).unwrap_or_else(|e| {
        // The app shows the last line.
        eprintln!("{WORKER_NAME}: {e}. See --help.");
        std::process::exit(2)
    });
    run(cfg)
}
#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("guesthouse-nvfwd-worker is only supported on Linux");
    std::process::exit(2)
}
