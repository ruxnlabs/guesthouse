//! `idle`: reads how busy a running machine is and says whether it would count as idle. It only reads.

use super::json_out::Output;
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::idle::{
    Busy, GuestKind, IdleReading, Input, Limits, PowerKind, Verdict, describe, judge, limits_text, take,
};
use crate::machine::{Kind, Machine};
use crate::tasks::{State, status};
use serde_json::{Value, json};
use std::io::Write;

/// How the machine is called in the lines for what can't be read.
fn guest_name(machine: &Machine) -> &'static str {
    match machine.kind {
        Kind::Windows => "a Windows guest",
        Kind::Linux => "an Ubuntu guest",
        Kind::Plain if machine.macos() => "a macOS guest",
        Kind::Plain => "a plain VM",
    }
}

fn power_kind_word(kind: PowerKind) -> &'static str {
    match kind {
        PowerKind::Display => "display",
        PowerKind::System => "system",
        PowerKind::AwayMode => "away_mode",
        PowerKind::Execution => "execution",
    }
}

fn busy_json(busy: &Busy) -> Value {
    match busy {
        Busy::Input { seconds } => json!({"signal": "input", "seconds": seconds}),
        Busy::RemoteSessions(count) => json!({"signal": "remote_sessions", "count": count}),
        Busy::PowerRequest(req) => {
            json!({"signal": "power_request", "kind": power_kind_word(req.kind), "who": req.who})
        }
        Busy::VcpuTime { cores } => json!({"signal": "vcpu", "cores": cores}),
        Busy::Network { bytes } => json!({"signal": "network", "bytes_per_second": bytes}),
    }
}

fn reading_json(machine: &Machine, reading: &IdleReading, limits: &Limits) -> Value {
    let guest = guest_name(machine);
    let unsupported = || json!({"status": "unsupported", "reason": format!("cannot be read for {guest}")});
    let (input, remote_sessions, power_requests, network) = if reading.kind == GuestKind::Other {
        (unsupported(), unsupported(), unsupported(), Value::Null)
    } else {
        let input = match &reading.input {
            Ok(Input::Seconds(seconds)) => json!({"status": "seconds", "seconds": seconds}),
            Ok(Input::NobodyLoggedIn) => json!({"status": "nobody_logged_in"}),
            Err(why) => json!({"status": "unread", "reason": why.0}),
        };
        let remote_sessions = match &reading.remote_sessions {
            Ok(count) => json!({"status": "ok", "count": count}),
            Err(why) => json!({"status": "unread", "reason": why.0}),
        };
        let power_requests = match &reading.power_requests {
            Ok(requests) => {
                let items: Vec<Value> = requests
                    .iter()
                    .map(|req| json!({"kind": power_kind_word(req.kind), "who": req.who}))
                    .collect();
                json!({"status": "ok", "requests": items})
            }
            Err(why) => json!({"status": "unread", "reason": why.0}),
        };
        let network = match &reading.network {
            Some(Ok(bytes)) => json!({"status": "ok", "bytes_per_second": bytes}),
            Some(Err(why)) => json!({"status": "unread", "reason": why.0}),
            None => Value::Null,
        };
        (input, remote_sessions, power_requests, network)
    };
    let vcpu = match &reading.vcpu_cores {
        Ok(cores) => json!({"status": "ok", "cores": cores, "window_seconds": reading.vcpu_window_seconds}),
        Err(why) => json!({"status": "unread", "reason": why.0}),
    };
    let (verdict, busy, cannot_tell) = match judge(reading, limits) {
        Verdict::Idle => ("idle", Vec::new(), Vec::new()),
        Verdict::Busy(reasons) => ("busy", reasons.iter().map(busy_json).collect(), Vec::new()),
        Verdict::CannotTell(open) => ("cannot_tell", Vec::new(), open),
    };
    json!({
        "id": machine.id,
        "name": machine.name,
        "verdict": verdict,
        "busy": busy,
        "cannot_tell": cannot_tell,
        "signals": {
            "input": input,
            "remote_sessions": remote_sessions,
            "power_requests": power_requests,
            "network": network,
            "vcpu": vcpu,
        },
        "limits": {
            "input_quiet_seconds": limits.input_quiet_seconds,
            "vcpu_cores": limits.vcpu_cores,
            "network_bytes_per_second": limits.network_bytes,
        },
    })
}

pub(super) fn run(
    context: &Context,
    machine: &Machine,
    minutes: Option<&str>,
    out: &mut Output<'_>,
) -> Result<()> {
    let limits = match minutes {
        None => Limits::default(),
        Some(text) => match text.parse::<u64>() {
            Ok(minutes) if minutes > 0 => Limits::new(minutes),
            _ => return Err(Failure(format!("--minutes is a number of minutes, not {text}."))),
        },
    };
    let name = &machine.name;
    let found = status(context, machine);
    let (Some(slot), Some(qemu)) = (found.slot, found.qemu) else {
        return Err(Failure(format!("{name} is not running, so there is nothing to read.")));
    };
    crate::pause::refuse(found.state)?;
    if found.state != State::Running {
        let text = format!("{name} is {}, so wait for it to be running.", found.state.name().to_lowercase());
        return Err(Failure(text));
    }
    {
        let mut progress = out.progress();
        writeln!(progress, "Reading {name}, which takes a few seconds.")?;
        progress.flush()?;
    }
    let reading = take(context, machine, slot, qemu.pid);
    if out.is_json() {
        return out.write_json(&reading_json(machine, &reading, &limits));
    }
    let mut plain = out.plain();
    for line in describe(&reading, &limits, guest_name(machine)) {
        writeln!(plain, "{line}")?;
    }
    writeln!(plain, "\n{}", limits_text(&limits))?;
    Ok(())
}
