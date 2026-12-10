//! How full the NVIDIA card's video memory is, as `nvidia-smi` says: the total and the used memory of
//! each card, and which processes hold it. A guest that runs a card out of video memory fails in ways
//! that look like other faults, so a report says how full the card was when it was gathered. A host
//! with no `nvidia-smi` has no such card to ask, and gets no file and no note.

use super::Collection;
use super::command::output_of;

const NAME: &str = "host/card-memory.txt";
const PROGRAM: &str = "nvidia-smi";
const SECONDS: u32 = 15;
/// What `output_of` says when the program isn't there.
const NOT_INSTALLED: &str = "isn't installed";
const CARDS: [&str; 2] =
    ["--query-gpu=timestamp,index,name,pci.bus_id,memory.total,memory.used,memory.free", "--format=csv"];
/// The processes that hold memory for compute. `--query-compute-apps` lists nothing else.
const COMPUTE: [&str; 2] = ["--query-compute-apps=gpu_bus_id,pid,process_name,used_memory", "--format=csv"];
/// The plain listing, whose table of processes has the graphics ones too, with a `G` for their type, as
/// no query lists those.
const TABLE: [&str; 0] = [];

pub fn collect(found: &mut Collection) {
    let cards = output_of(PROGRAM, &CARDS, SECONDS);
    match &cards {
        Err(reason) if reason.ends_with(NOT_INSTALLED) => return,
        Err(reason) => return found.miss(NAME, reason, Some("nvidia-smi")),
        Ok(_) => {}
    }
    let compute = output_of(PROGRAM, &COMPUTE, SECONDS);
    let table = output_of(PROGRAM, &TABLE, SECONDS);
    found.add(NAME, text_of(&cards, &compute, &table));
}

/// The file: each answer under a line that says what it is, or why there is none.
fn text_of(
    cards: &Result<String, String>,
    compute: &Result<String, String>,
    table: &Result<String, String>,
) -> String {
    let mut text = String::new();
    for (title, answer) in [
        ("memory of each card, in MiB (nvidia-smi --query-gpu)", cards),
        ("processes holding memory for compute (nvidia-smi --query-compute-apps)", compute),
        ("nvidia-smi's own listing, whose process table has graphics processes too (type G)", table),
    ] {
        text.push_str(&format!("== {title}\n"));
        match answer {
            Ok(said) if said.trim().is_empty() => text.push_str("(nothing listed)\n"),
            Ok(said) => text.push_str(said.trim_end()),
            Err(reason) => text.push_str(&format!("(not available: {reason})")),
        }
        text.push_str("\n\n");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_answer_comes_under_its_title() {
        let cards = Ok("timestamp, index, name\n2026/12/09 00:48:33.142, 0, RTX 3070\n".to_owned());
        let compute = Ok("\n".to_owned());
        let table = Err("nvidia-smi failed: no devices".to_owned());
        let text = text_of(&cards, &compute, &table);
        assert!(text.starts_with(
            "== memory of each card, in MiB (nvidia-smi --query-gpu)\ntimestamp, index, name\n"
        ));
        assert!(
            text.contains("2026/12/09 00:48:33.142, 0, RTX 3070\n\n== processes holding memory for compute")
        );
        assert!(text.contains("(nothing listed)\n"));
        assert!(text.contains("(not available: nvidia-smi failed: no devices)"));
    }

    #[test]
    fn with_no_nvidia_smi_the_report_has_no_file_and_no_note() {
        // A CI image or a PC with another maker's card has none. If this one has it, the file is there.
        let mut found = Collection::default();
        collect(&mut found);
        let installed = output_of(PROGRAM, &["--version"], SECONDS).is_ok();
        if !installed {
            assert!(found.items.is_empty() && found.missing.is_empty() && found.notes.is_empty());
        }
    }
}
