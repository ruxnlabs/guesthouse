//! `share`: how each card with a running machine is shared, in the words of the library page's panel.
//! Engine shares from the kernel need two looks, so it looks twice, a second apart. It only reads.

use super::json_out::Output;
use crate::card_share::look::{CardShare, GpuTime, Looks, MachineShare, Running, look};
use crate::card_share::words::{card_note, machine_line, whole_line};
use crate::context::Context;
use crate::failure::Result;
use crate::machine::load_all;
use crate::tasks::{State, status};
use serde_json::{Value, json};
use std::io::Write;
use std::time::Duration;

const BETWEEN_LOOKS: Duration = Duration::from_secs(1);

/// The panel's text: each card's name and note, the whole card, then each machine's part.
pub(super) fn card_text(cards: &[CardShare]) -> Vec<String> {
    let mut lines = Vec::new();
    for card in cards {
        lines.push(card.name.clone());
        lines.extend(card_note(card).map(str::to_owned));
        lines.push(format!("  Whole card: {}", whole_line(&card.whole)));
        lines.extend(
            card.machines.iter().map(|machine| format!("  {}: {}", machine.name, machine_line(machine))),
        );
    }
    lines
}

fn machine_json(machine: &MachineShare) -> Value {
    let gpu_time = match &machine.time {
        GpuTime::Engines(engines) => json!({"status": "engines", "engines": engines}),
        GpuTime::NoneSeen => json!({"status": "none_seen"}),
        GpuTime::NotRead => json!({"status": "not_read"}),
    };
    let video = machine.video.map(|used| {
        json!({
            "video_bytes": used.video_bytes,
            "spilled_bytes": used.spilled_bytes,
            "cap_bytes": used.cap_bytes,
        })
    });
    json!({
        "name": machine.name,
        "gpu_time": gpu_time,
        "video": video,
        "card_bytes": machine.card_bytes,
    })
}

fn card_json(card: &CardShare) -> Value {
    let machines: Vec<Value> = card.machines.iter().map(machine_json).collect();
    json!({
        "name": card.name,
        "maker": card.card.maker,
        "pci": card.card.pci,
        "per_process": card.per_process,
        "note": card_note(card),
        "whole": {
            "load_percent": card.whole.load_percent,
            "video_percent": card.whole.video_percent,
            "memory_used_bytes": card.whole.memory_used_bytes,
            "memory_total_bytes": card.whole.memory_total_bytes,
        },
        "machines": machines,
    })
}

pub(super) fn run(context: &Context, out: &mut Output<'_>) -> Result<()> {
    let (machines, _) = load_all(context);
    let up = |machine: &crate::machine::Machine| {
        let found = status(context, machine);
        let slot = found.slot.filter(|_| found.state == State::Running)?;
        Some(Running { machine: machine.clone(), slot, qemu: found.qemu.map(|seen| seen.pid) })
    };
    let running: Vec<Running> = machines.iter().filter_map(up).collect();
    let (first, looks) = look(context, &running, &Looks::new(), context.clock.now());
    if first.is_empty() {
        if out.is_json() {
            return out.write_json(&json!({"cards": []}));
        }
        writeln!(out.plain(), "No machine with a GPU is running, so no card is being shared.")?;
        return Ok(());
    }
    context.clock.sleep(BETWEEN_LOOKS);
    let (cards, _) = look(context, &running, &looks, context.clock.now());
    if out.is_json() {
        let items: Vec<Value> = cards.iter().map(card_json).collect();
        return out.write_json(&json!({"cards": items}));
    }
    let mut plain = out.plain();
    for line in card_text(&cards) {
        writeln!(plain, "{line}")?;
    }
    Ok(())
}
