//! Manage Windows copies of existing local CUPS shares through the selected Windows VM's agent.
//! The host never creates a share, starts a listener or forwards its CUPS socket.
use super::{App, DevicesMsg, Message};
use guesthouse_app_core::machine::Kind;
use guesthouse_app_core::process_stat::Seen;
use guesthouse_app_core::random::random_hex;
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
    pub(super) process: Seen,
    pub generation: u64,
    pub queues: Vec<String>,
    pub installed: Vec<Installed>,
    pub busy: bool,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub uri: String,
    pub receipt: String,
}

#[derive(Debug)]
pub enum Reply {
    List { local: Result<Vec<String>, String>, installed: Vec<Installed> },
    Added(Installed),
    Removed(String),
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

const CHECK_WINDOWS: &str = "Windows did not confirm. Check Printers & scanners before retrying.";

fn valid_receipt(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

// The agent only returns receipts and IPPS addresses. Never interpolate guest names into PowerShell.
fn installed(answer: &str) -> Option<Vec<Installed>> {
    let mut lines = answer.trim().lines();
    if lines.next()? != "queues" {
        return None;
    }
    let mut result = Vec::new();
    for line in lines {
        let (id, uri) = line.split_once(' ')?;
        queue(uri)?;
        if !valid_receipt(id) || result.iter().any(|p: &Installed| p.receipt == id || p.uri == uri) {
            return None;
        }
        result.push(Installed { uri: uri.into(), receipt: id.into() });
    }
    Some(result)
}

fn script(change: Option<(&Installed, bool)>) -> Option<String> {
    let (operation, uri, id) = match change {
        None => ("list", "", ""),
        Some((item, add)) => {
            queue(&item.uri)?;
            if !valid_receipt(&item.receipt) {
                return None;
            }
            (if add { "add" } else { "remove" }, item.uri.as_str(), item.receipt.as_str())
        }
    };
    let code = include_str!("printers.ps1");
    Some(format!("& {{\n{code}\n}} '{operation}' '{uri}' '{id}'"))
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
    let machine = entry.machine.clone();
    let state = &mut app.areas.devices.printers;
    if state.panel.take().is_some() {
        return;
    }
    state.next = state.next.wrapping_add(1);
    let generation = state.next;
    state.panel = Some(Panel {
        machine: machine.id.clone(),
        process,
        generation,
        queues: vec![],
        installed: vec![],
        busy: true,
        message: "Looking for shared printers…".into(),
    });
    app.jobs.spawn("list shared printers", move |context| {
        let local = find();
        let run = status(context, &machine);
        let result = if run.qemu != Some(process) || run.state != State::Running || run.busy {
            Err("The VM changed. Open the list again.".into())
        } else {
            let command = script(None).expect("fixed list command");
            let answer = context.ask_guest(&machine, &command, 15, slot_of(context, &machine));
            installed(&answer).map(|installed| Reply::List { local, installed }).ok_or_else(|| {
                "Could not check Windows printers. Check the guest agent and print service.".into()
            })
        };
        Message::Devices(DevicesMsg::Printers(generation, result))
    });
}

pub fn add(app: &mut App, generation: u64, uri: String) {
    change(app, generation, Installed { uri, receipt: random_hex::<16>() }, true);
}

pub fn remove(app: &mut App, generation: u64, receipt: &str) {
    let Some(panel) = &app.areas.devices.printers.panel else { return };
    let Some(item) = panel.installed.iter().find(|p| p.receipt == receipt) else { return };
    change(app, generation, item.clone(), false);
}

fn change(app: &mut App, generation: u64, item: Installed, add: bool) {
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
            && if add {
                p.queues.contains(&item.uri) && !p.installed.iter().any(|q| q.uri == item.uri)
            } else {
                p.installed.contains(&item)
            }
    }) else {
        return;
    };
    let Some(command) = script(Some((&item, add))) else { return };
    panel.busy = true;
    panel.message = if add { "Adding printer to Windows…" } else { "Removing printer from Windows…" }.into();
    let job = if add { "add shared printer" } else { "remove shared printer" };
    app.jobs.spawn(job, move |context| {
        let result = (|| {
            if add && !find()?.contains(&item.uri) {
                return Err("The printer changed. Open the list again.".into());
            }
            let run = status(context, &machine);
            if run.qemu != qemu || run.state != State::Running || run.busy {
                return Err("The VM changed. Open the list again.".into());
            }
            let result = context.ask_guest(&machine, &command, 35, slot_of(context, &machine));
            match result.trim() {
                "added" if add => Ok(Reply::Added(item)),
                "removed" if !add => Ok(Reply::Removed(item.receipt)),
                "changed" => Err("The Windows queue changed. Close and reopen the list.".into()),
                "busy" => Err("Finish pending jobs and stop sharing the printer from Windows before removing it.".into()),
                "unsupported" => {
                    Err("This Windows installation does not support adding IPP printers.".into())
                }
                "failed" if add => Err("Check Printers & scanners before retrying. Verify the server, certificate and permissions.".into()),
                _ => Err(CHECK_WINDOWS.into()),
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
    panel.message = match result {
        Ok(Reply::List { local, installed }) => {
            panel.installed = installed;
            match local {
                Err(message) => message,
                Ok(local) if local.is_empty() && panel.installed.is_empty() => {
                    "No secure CUPS shares found on this PC.".into()
                }
                Ok(local) => {
                    panel.queues = local;
                    "Linux keeps the printer. Manage the Windows copy here.".into()
                }
            }
        }
        Ok(Reply::Added(item)) => {
            panel.installed.push(item);
            "Printer added to Windows. Linux can still print.".into()
        }
        Ok(Reply::Removed(id)) => {
            panel.installed.retain(|p| p.receipt != id);
            "Removed from Windows. The Linux queue is unchanged.".into()
        }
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
        let sample = |s: &str| Installed { uri: s.into(), receipt: "a".repeat(32) };
        let printer = sample(uri);
        let response = format!("queues\r\n{} {uri}", printer.receipt);
        assert_eq!(installed(&response), Some(vec![printer.clone()]));
        assert_eq!(installed("queues"), Some(vec![]));
        assert!(installed("failed").is_none());
        assert!(installed(&format!("{response}\n{} {uri}", printer.receipt)).is_none());
        assert!(installed(&format!("queues\nbad {uri}")).is_none());
        for (add, operation) in [(true, "add"), (false, "remove")] {
            let command = script(Some((&printer, add))).unwrap();
            assert!(command.ends_with(&format!("'{operation}' '{uri}' '{}'", printer.receipt)));
        }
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
            assert!(script(Some((&sample(bad), false))).is_none(), "{bad}");
        }
    }
}
