//! How full an AMD card's video memory is, as amdgpu's own files say: what the card has of its own
//! and what is used of it, the part the CPU reaches, and the system memory amdgpu reaches for what
//! doesn't fit. amdgpu moves memory there by itself when a card fills, so a guest on a full card
//! slows down with nothing in any log, and these numbers are what say it was full.

use super::Collection;
use std::fs;
use std::path::{Path, PathBuf};

const NAME: &str = "host/card-memory-amd.txt";
const CARDS_FOLDER: &str = "/sys/class/drm";
/// amdgpu's files in a card's device folder, each one number of bytes. The first is what says the
/// card is amdgpu's.
const FILES: [&str; 6] = [
    "mem_info_vram_total",
    "mem_info_vram_used",
    "mem_info_vis_vram_total",
    "mem_info_vis_vram_used",
    "mem_info_gtt_total",
    "mem_info_gtt_used",
];

pub fn collect(found: &mut Collection) {
    if let Some(text) = text_of(Path::new(CARDS_FOLDER)) {
        found.add(NAME, text);
    }
}

/// Each of amdgpu's cards under its name, or nothing on a host with none.
fn text_of(cards_folder: &Path) -> Option<String> {
    let mut cards: Vec<PathBuf> = fs::read_dir(cards_folder)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_card(path))
        .collect();
    cards.sort();
    let mut text = String::new();
    for card in cards {
        let device = card.join("device");
        if !device.join(FILES[0]).exists() {
            continue;
        }
        text.push_str(&format!("== {}, in bytes\n", card.file_name().unwrap_or_default().to_string_lossy()));
        for file in FILES {
            let value = fs::read_to_string(device.join(file));
            let value = value.as_deref().map_or("(not there)", str::trim);
            text.push_str(&format!("{file}: {value}\n"));
        }
        text.push('\n');
    }
    (!text.is_empty()).then_some(text)
}

/// `card0` and the like, and not a connector such as `card0-DP-1`.
fn is_card(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    name.strip_prefix("card")
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;

    #[test]
    fn each_amd_card_is_listed_with_its_files_and_other_cards_are_left_out() {
        let scratch = Scratch::new();
        scratch.write("card1/device/mem_info_vram_total", "17163091968\n");
        scratch.write("card1/device/mem_info_vram_used", "16905416704\n");
        scratch.write("card1/device/mem_info_gtt_used", "2147483648\n");
        // Another maker's card, and a connector of the AMD one.
        scratch.write("card0/device/vendor", "0x10de\n");
        scratch.write("card1-DP-1/device/mem_info_vram_total", "1\n");
        let text = text_of(&scratch.path("")).unwrap();
        assert!(text.starts_with("== card1, in bytes\nmem_info_vram_total: 17163091968\n"));
        assert!(text.contains("mem_info_vram_used: 16905416704\n"));
        assert!(text.contains("mem_info_vis_vram_total: (not there)\n"));
        assert!(text.contains("mem_info_gtt_used: 2147483648\n"));
        assert!(!text.contains("card0") && !text.contains("DP-1"));
    }

    #[test]
    fn a_host_with_no_amd_card_gets_no_file() {
        let scratch = Scratch::new();
        scratch.write("card0/device/vendor", "0x10de\n");
        assert_eq!(text_of(&scratch.path("")), None);
        assert_eq!(text_of(&scratch.path("no-such-folder")), None);
    }
}
