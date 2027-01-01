//! Guest command runner speaking the wire format of `guesthouse-guest-exec`: version 1 on stdin and stdout,
//! and version 2 on the port of the host's broker.
//!
//! It is the end that serves streams. Each command runs in a cgroup of its own, so what it started ends with
//! it, whatever that did to get away.
//!
//! - [`args`] is the command line.
//! - [`account`] is who a command runs as, and what that account's environment is.
//! - [`cgroup`] holds a command's processes together, and ends them.
//! - [`desktop`] finds the desktop session that the guest's user is signed in to, and its environment.
//! - [`child`] starts the command's program inside its cgroup.
//! - [`exec`] sees one command through, from its OPEN to its RESULT.
//! - [`copy`] does so with the copy of a file or directory, whose own process is [`copy_worker`], as the
//!   guest's user; [`place`] opens single files without following links and [`dir_copy`] streams
//!   recursive PAX tar directory copies.
//! - [`link`] is what the threads share: the session, its streams, and the frames to be written.
//! - [`wire`] is the two versions of the protocol, which nothing else has to tell apart.
//! - [`serve`] reads and writes the frames, over anything that reads and writes bytes.
//! - [`port`] opens the port, and again whenever the host's end or the port itself was gone.
//! - [`sys`] is the calls into the system that std doesn't have, and all of their `unsafe`.
//!
//! What an OPEN holds can be a secret, so none of it is ever written to the log, which is stderr.

#[cfg(target_os = "linux")]
mod account;
#[cfg(target_os = "linux")]
mod args;
#[cfg(target_os = "linux")]
mod cgroup;
#[cfg(target_os = "linux")]
mod child;
#[cfg(target_os = "linux")]
mod copy;
#[cfg(target_os = "linux")]
mod copy_worker;
#[cfg(target_os = "linux")]
mod desktop;
#[cfg(target_os = "linux")]
mod dir_copy;
#[cfg(target_os = "linux")]
mod exec;
#[cfg(any(target_os = "linux", test))]
mod lens;
#[cfg(target_os = "linux")]
mod link;
#[cfg(target_os = "linux")]
mod place;
#[cfg(target_os = "linux")]
mod port;
#[cfg(target_os = "linux")]
mod serve;
#[cfg(target_os = "linux")]
mod sys;
#[cfg(all(test, target_os = "linux"))]
mod test_host;
#[cfg(all(test, target_os = "linux"))]
mod test_host_v2;
#[cfg(target_os = "linux")]
mod wire;

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use std::process::ExitCode;
    /// What a program answers to a command line it can't read.
    const USAGE_ERROR: u8 = 2;

    // Before anything else, as this is the guest's user already and not the agent.
    if let Some(code) = copy_worker::run(std::env::args_os().skip(1)) {
        return code;
    }
    let args = match args::parse(std::env::args_os().skip(1)) {
        Ok(args) => args,
        Err(problem) => {
            log(format_args!("{problem}\n{}", args::USAGE));
            return ExitCode::from(USAGE_ERROR);
        }
    };
    /// What the service starts the program again for, which is a newer one by then.
    const GAVE_WAY: u8 = 75;
    match run(args) {
        Ok(End::Done) => ExitCode::SUCCESS,
        Ok(End::GaveWay) => ExitCode::from(GAVE_WAY),
        Err(error) => {
            log(format_args!("the connection to the host is over: {error}"));
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "linux")]
enum End {
    Done,
    GaveWay,
}

#[cfg(target_os = "linux")]
fn run(args: args::Args) -> std::io::Result<End> {
    let runner = exec::Runner::new(args.cgroup_root, args.default_user);
    if let Err(problem) = runner.check() {
        // It still answers, so whoever asks for a command is told the same.
        log(format_args!("no command can run here: {problem}"));
    }
    let run = move |ticket: link::Ticket, open| runner.serve_any(ticket, &open);
    if let Some(path) = args.port {
        let asked = sys::Asked::by_signals()?;
        port::serve(&path, args.protocol, args.max_streams, &asked, run)?;
        return Ok(if asked.stop.is_raised() { End::Done } else { End::GaveWay });
    }
    // Not std's own handles, which hold bytes back in a buffer, and never close.
    let (input, output) = sys::take_input_and_output()?;
    serve::serve(input, output, args.protocol, args.max_streams, run).map(|()| End::Done)
}

/// Unlike `eprintln`, this doesn't end the program when nobody reads its stderr any more.
#[cfg(target_os = "linux")]
fn log(what: std::fmt::Arguments<'_>) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "guesthouse-exec-agent: {what}");
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("guesthouse-exec-agent only runs on Linux.");
    std::process::exit(1);
}
