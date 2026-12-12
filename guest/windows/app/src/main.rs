//! Guesthouse's own program in a Windows guest. `guesthouse-guest agent` is the agent the service
//! runs (see [`agent`]); the service runs it in place of `agent.ps1` once it is installed beside it.

// What has no Windows in it builds and tests everywhere; only the Windows side uses all of it.
#[cfg_attr(not(windows), allow(dead_code))]
mod agent;
#[cfg_attr(not(windows), allow(dead_code))]
mod broker;
#[cfg_attr(not(windows), allow(dead_code))]
mod helper;

fn main() {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let code = match words.first().map(String::as_str) {
        Some("agent") => match agent::Options::parse(&words[1..]) {
            Ok(options) => run_agent(options),
            Err(why) => {
                eprintln!("{why}");
                64
            }
        },
        Some("--version") => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            0
        }
        _ => {
            eprintln!(
                "usage: guesthouse-guest agent [--token-file FILE] [--port N] [--restart-on-change] [--any-machine]"
            );
            64
        }
    };
    std::process::exit(code);
}

#[cfg(windows)]
fn run_agent(options: agent::Options) -> i32 {
    agent::windows::run(&options)
}

#[cfg(not(windows))]
fn run_agent(_options: agent::Options) -> i32 {
    eprintln!("the agent runs in a Windows guest");
    1
}
