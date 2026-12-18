//! Enrol one existing local CUPS share through the selected Windows VM's agent.
//! The host never creates a share, starts a listener or forwards its CUPS socket.
use super::{App, DevicesMsg, Message};
use guesthouse_app_core::machine::Kind;
use guesthouse_app_core::process_stat::Seen;
use guesthouse_app_core::tasks::{State, slot_of, status};
use std::process::Command;

#[derive(Debug, Default)]
pub struct Printers {
    pub panel: Option<Panel>,
    next: u64,
}

#[derive(Debug)]
pub struct Panel {
    pub machine: String,
    process: Seen,
    pub generation: u64,
    pub queues: Vec<String>,
    pub busy: bool,
    pub message: String,
}

#[derive(Debug)]
pub enum Reply {
    List(Vec<String>),
    Added,
}

fn label(part: &str) -> bool {
    (1..=63).contains(&part.len())
        && !part.starts_with('-')
        && !part.ends_with('-')
        && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Only a DNS name and one literal CUPS queue. No credentials, query, script, path escape or IP.
fn queue(uri: &str) -> Option<&str> {
    let (server, name) = uri.strip_prefix("ipps://")?.split_once("/printers/")?;
    let host = server.strip_suffix(":631").unwrap_or(server);
    let host = host.strip_suffix('.').unwrap_or(host);
    if host.len() > 253
        || !host.contains('.')
        || !host.split('.').all(label)
        || !host.rsplit('.').next()?.bytes().any(|c| c.is_ascii_alphabetic())
        || host.to_ascii_lowercase().ends_with(".localhost")
        || !(1..=127).contains(&name.len())
        || !name.as_bytes()[0].is_ascii_alphanumeric()
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return None;
    }
    Some(name)
}

fn selected(services: &str, destinations: &str) -> Vec<String> {
    let names: std::collections::BTreeSet<_> = destinations
        .lines()
        .filter_map(|l| l.strip_prefix("device for ")?.split_once(':').map(|(name, _)| name))
        .collect();
    let mut result: Vec<String> = services
        .lines()
        .filter(|uri| queue(uri).is_some_and(|q| names.contains(q)))
        .map(str::to_owned)
        .collect();
    result.sort();
    result.dedup();
    result
}

fn find() -> Result<Vec<String>, String> {
    // DNS-SD advertisements alone do not establish that the queue belongs to this PC.
    let destinations = Command::new("lpstat")
        .env("LC_ALL", "C")
        .args(["-h", "/run/cups/cups.sock", "-r", "-v"])
        .output()
        .map_err(|_| "Install the CUPS client tools to list local printers.")?;
    let local = String::from_utf8_lossy(&destinations.stdout);
    if !local.lines().any(|l| l == "scheduler is running") {
        return Err("The local CUPS service is unavailable.".into());
    }
    if !local.lines().any(|l| l.starts_with("device for ")) {
        return Ok(Vec::new());
    }
    let found = Command::new("ippfind")
        .args(["-T", "2", "_ipps._tcp", "--local", "--print"])
        .output()
        .map_err(|_| "Install ippfind to discover secure CUPS shares.")?;
    if !matches!(found.status.code(), Some(0 | 1)) {
        return Err("Secure printer discovery failed. Check the local DNS-SD service.".into());
    }
    Ok(selected(&String::from_utf8_lossy(&found.stdout), &local))
}

fn script(uri: &str) -> Option<String> {
    queue(uri)?;
    Some(format!(
        r#"$ErrorActionPreference = 'Stop'
try {{
    if (-not (Get-Command Add-Printer).Parameters.ContainsKey('IppURL')) {{ 'unsupported'; return }}
    Add-Printer -IppURL '{uri}' -ErrorAction Stop
    'added'
}} catch {{ 'failed' }}"#
    ))
}

pub fn tick(app: &mut App) {
    if let Some(p) = &app.areas.devices.printers.panel
        && (!app.window.open
            || !app.current().is_some_and(|e| {
                e.machine.id == p.machine
                    && e.status.qemu == Some(p.process)
                    && e.status.state == State::Running
            }))
    {
        app.areas.devices.printers.panel = None;
    }
}

pub fn open(app: &mut App) {
    let Some(entry) = app
        .current()
        .filter(|e| e.machine.kind == Kind::Windows && e.status.state == State::Running && !e.status.busy)
    else {
        return;
    };
    let Some(process) = entry.status.qemu else { return };
    let machine = entry.machine.id.clone();
    let state = &mut app.areas.devices.printers;
    if state.panel.take().is_some() {
        return;
    }
    state.next = state.next.wrapping_add(1);
    let generation = state.next;
    state.panel = Some(Panel {
        machine,
        process,
        generation,
        queues: vec![],
        busy: true,
        message: "Looking for shared printers…".into(),
    });
    app.jobs.spawn("local CUPS printers", move |_| {
        Message::Devices(DevicesMsg::Printers(generation, find().map(Reply::List)))
    });
}

pub fn add(app: &mut App, generation: u64, uri: String) {
    let Some(entry) = app
        .current()
        .filter(|e| e.machine.kind == Kind::Windows && e.status.state == State::Running && !e.status.busy)
    else {
        return;
    };
    let machine = entry.machine.clone();
    let qemu = entry.status.qemu;
    let Some(panel) = app.areas.devices.printers.panel.as_mut().filter(|p| {
        p.machine == machine.id
            && p.generation == generation
            && Some(p.process) == qemu
            && !p.busy
            && p.queues.contains(&uri)
    }) else {
        return;
    };
    let Some(command) = script(&uri) else { return };
    panel.busy = true;
    panel.message = "Adding the selected printer in Windows…".into();
    app.jobs.spawn("add shared printer", move |context| {
        let result = (|| {
            if !find()?.contains(&uri) {
                return Err("The printer changed. Open the list again.".into());
            }
            let run = status(context, &machine);
            if run.qemu != qemu || run.state != State::Running || run.busy {
                return Err("The VM changed. Open the list again.".into());
            }
            let result = context.ask_guest(&machine, &command, 35, slot_of(context, &machine));
            match result.trim() {
                "added" => Ok(Reply::Added),
                "unsupported" => {
                    Err("This Windows installation does not support adding IPP printers.".into())
                }
                "failed" => {
                    Err("Windows could not add the queue. Check reachability, trust and printer permissions."
                        .into())
                }
                _ => Err("Windows did not confirm. Check Printers & scanners before retrying.".into()),
            }
        })();
        Message::Devices(DevicesMsg::Printers(generation, result))
    });
}

pub fn received(app: &mut App, generation: u64, result: Result<Reply, String>) {
    tick(app);
    let Some(panel) = app.areas.devices.printers.panel.as_mut().filter(|p| p.generation == generation) else {
        return;
    };
    panel.busy = false;
    panel.queues.clear();
    panel.message = match result {
        Ok(Reply::List(list)) if list.is_empty() => "No secure CUPS shares found on this PC.".into(),
        Ok(Reply::List(list)) => {
            panel.queues = list;
            "Select one queue to add in Windows.".into()
        }
        Ok(Reply::Added) => "Printer added. Manage it in Windows under Printers & scanners.".into(),
        Err(message) => message,
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn printer_picker_only_offers_local_queues_and_literal_ipps_addresses() {
        let local = "device for Office_1: usb://Hidden\ndevice for Desk: ipp://internal";
        let uri = "ipps://host.local:631/printers/Office_1";
        assert_eq!(selected(&format!("{uri}\n{uri}\nipps://host.local/printers/Elsewhere"), local), [uri]);
        assert!(script(uri).unwrap().contains(&format!("-IppURL '{uri}'")));
        for bad in [
            "ipp://host.local/printers/Desk",
            "ipps://host.local:22/printers/Desk",
            "ipps://user@host.local/printers/Desk",
            "ipps://host.local/printers/../Desk",
            "ipps://host.local/printers/D%2fesk",
            "ipps://host.local/printers/..",
            "ipps://host.local/printers/A';exit",
            "ipps://127.0.0.1/printers/Desk",
            "ipps://host.local/printers/A\nB",
            "ipps://host.local/admin/Desk",
        ] {
            assert!(script(bad).is_none(), "{bad}");
        }
    }
}
