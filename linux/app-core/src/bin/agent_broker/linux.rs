use guesthouse_app_core::agent_broker::{self, CLIENT_SOCKET};
use guesthouse_app_core::vm_args::AGENT_V2_SOCKET;
use guesthouse_relay::signal;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

pub fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (guest_socket, client_socket) = match parse_args(&args) {
        Ok(pair) => pair,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };
    if let Err(error) = signal::watch_for_end() {
        eprintln!("guesthouse-agent-broker: {error}");
        return ExitCode::FAILURE;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let stop_watch = Arc::clone(&stop);
    thread::spawn(move || {
        while !signal::asked_to_end() {
            thread::sleep(Duration::from_millis(100));
        }
        stop_watch.store(true, Ordering::SeqCst);
    });
    match agent_broker::run_bridge(&guest_socket, &client_socket, &stop) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("guesthouse-agent-broker: {error}");
            ExitCode::FAILURE
        }
    }
}

fn parse_args(args: &[String]) -> Result<(PathBuf, PathBuf), &'static str> {
    if let [run_dir] = args {
        let dir = PathBuf::from(run_dir);
        return Ok((dir.join(AGENT_V2_SOCKET), dir.join(CLIENT_SOCKET)));
    }
    let mut guest = None;
    let mut client = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--guest-socket" if i + 1 < args.len() => {
                guest = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--client-socket" if i + 1 < args.len() => {
                client = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            _ => {
                return Err(
                    "usage: guesthouse-agent-broker <RUN_DIR> | --guest-socket PATH --client-socket PATH",
                );
            }
        }
    }
    match (guest, client) {
        (Some(g), Some(c)) => Ok((g, c)),
        _ => Err("usage: guesthouse-agent-broker <RUN_DIR> | --guest-socket PATH --client-socket PATH"),
    }
}
