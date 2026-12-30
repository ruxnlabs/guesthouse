//! `guesthouse-agent-broker`: bridges `agent-guest.sock` to the multi-client `agent.sock`.

#[cfg(target_os = "linux")]
#[path = "agent_broker/linux.rs"]
mod platform;

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    platform::main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("guesthouse-agent-broker runs on Linux only.");
    std::process::exit(1);
}
