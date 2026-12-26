//! The small JSON files: what setup left behind, and what the app remembers between runs.

use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::gpu_maker::GpuMaker;
use crate::locked_file;
use crate::machine::Machine;
use serde::Serialize;
use serde_json::{Map, Value};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Where the driver's files go until setup has found them.
const DRIVER_FOLDER: &str = "setup/driver";
const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;
/// Beside the preferences, the file that versions up to 0.24.0 lock while they write them.
const OLD_PREFS_LOCK_EXTENSION: &str = "json.lock";
/// What a file ends in that made no sense, as it was before it was written anew.
const DAMAGED_SUFFIX: &str = ".damaged";
/// The card's memory in MiB, in `setup.json`.
pub const CARD_MEMORY_FIELD: &str = "card_memory_mib";
/// Every NVIDIA card's memory in MiB, by its address, in `setup.json`. A setup from before machines
/// had their own NVIDIA card has none.
pub const CARD_MEMORIES_FIELD: &str = "card_memories";
/// The host keeps an eighth of the card, and at least 2 GiB, for its desktop, but never more than
/// half of it. The daemon's own budget, in guesthouse-core's `config.rs`, is the same.
const HOST_SHARE: u64 = 8;
const HOST_MINIMUM_GIB: u64 = 2;
const HOST_MOST_PART: u64 = 2;
/// amdgpu's files in an AMD card's PCI folder: its video memory, the system memory its GART
/// reaches, and the maker of its memory chips, which an APU's carve-out of system RAM has none of.
const AMD_VIDEO_MEMORY: &str = "mem_info_vram_total";
const AMD_GART_MEMORY: &str = "mem_info_gtt_total";
const AMD_MEMORY_MAKER: &str = "mem_info_vram_vendor";

pub type Fields = Map<String, Value>;

pub use guesthouse_basics::json_file::with_suffix;

/// Replaces the file in one step, so a crash can't leave half of it. Every host shares how, in
/// `guesthouse_basics::json_file`; an error's words are the same as they were here.
pub fn write_json<T: Serialize + std::any::Any>(path: &Path, fields: &T) -> Result<()> {
    Ok(guesthouse_basics::json_file::write_json(path, fields)?)
}

/// A file of fields, which is empty when missing or bad. None of what these hold can stop the app.
fn read_fields(path: &Path) -> Fields {
    fields_in(fs::read_to_string(path))
}

fn fields_in(text: std::io::Result<String>) -> Fields {
    match serde_json::from_str(&text.unwrap_or_default()) {
        Ok(Value::Object(fields)) => fields,
        _ => Fields::new(),
    }
}

/// What setup left behind, which is empty until it has run. The daemon reads this file too.
pub fn read_setup(context: &Context) -> Fields {
    read_fields(&context.paths.setup_file())
}

pub fn write_setup(context: &Context, changes: Fields) -> Result<()> {
    change_setup(context, |fields| fields.extend(changes))
}

/// The same for a change that goes by what setup found so far.
pub fn change_setup(context: &Context, change: impl FnOnce(&mut Fields)) -> Result<()> {
    change_fields(context, &context.paths.setup_file(), |fields| {
        fields.insert("version".into(), 1.into());
        change(fields);
    })
}

/// Changes a file of fields as it is then, with its lock held, so a change another process makes at the same
/// moment stays too: the app, each machine's screen and `guesthouse-vm` are processes of their own. One that
/// can't be read is left as it is, and one that makes no sense is kept beside the new one.
fn change_fields(context: &Context, path: &Path, change: impl FnOnce(&mut Fields)) -> Result<()> {
    let locked = locked_file::lock_or_first(context, path)?;
    let text = match locked_file::read(locked.as_ref(), path) {
        Err(why) if why.kind() == ErrorKind::NotFound => String::new(),
        text => text.map_err(|why| Failure(format!("{} can't be read: {why}.", path.display())))?,
    };
    if !text.trim().is_empty() && !matches!(serde_json::from_str(&text), Ok(Value::Object(_))) {
        fs::copy(path, with_suffix(path, DAMAGED_SUFFIX))?;
    }
    let mut fields = fields_in(Ok(text));
    change(&mut fields);
    write_json(path, &fields)
}

pub fn read_prefs(context: &Context) -> Fields {
    read_fields(&context.paths.prefs_file())
}

pub fn write_prefs(context: &Context, changes: Fields) -> Result<()> {
    // An app or a screen from before the file itself was locked has this one, and can still be open after an
    // update.
    let path = context.paths.prefs_file().with_extension(OLD_PREFS_LOCK_EXTENSION);
    let _old = locked_file::lock_beside(context, &path)?;
    change_fields(context, &context.paths.prefs_file(), |fields| fields.extend(changes))
}

/// The Windows driver's files, which setup took from the installer.
pub fn driver_folder(context: &Context) -> PathBuf {
    let setup = read_setup(context);
    let folder = setup.get("driver_folder").and_then(Value::as_str).map(PathBuf::from);
    folder.unwrap_or_else(|| context.paths.store.join(DRIVER_FOLDER))
}

/// The card's size in whole GiB, less what the host keeps.
fn video_budget_gib(dedicated: u64) -> u64 {
    let card = dedicated.div_ceil(GIB);
    card - (card / HOST_SHARE).max(HOST_MINIMUM_GIB).min(card / HOST_MOST_PART)
}

/// The same for a card of this many MiB, as a Linux guest's device has to be told.
pub(crate) fn video_budget_gib_of(card_mib: u64) -> u32 {
    video_budget_gib(card_mib * MIB) as u32
}

/// What the daemon offers with no cap: the host's desktop needs the rest. 0 until setup knows the card.
pub fn max_vram_gib(context: &Context) -> u32 {
    let mib = read_setup(context).get(CARD_MEMORY_FIELD).and_then(Value::as_u64).unwrap_or(0);
    video_budget_gib(mib * MIB) as u32
}

/// The same for this machine's card. A Windows machine given an NVIDIA card by its address has that
/// card's, and 0 until setup knows it. One on an AMD card has what amdgpu says that card has, as
/// the daemon offers it. Every other machine has setup's card's, as it always had.
pub fn max_vram_gib_for(context: &Context, machine: &Machine) -> u32 {
    match (machine.windows_maker(), machine.windows_card_address()) {
        (Some(GpuMaker::Nvidia), Some(pci)) => video_budget_gib(card_memory_mib(context, pci) * MIB) as u32,
        (Some(GpuMaker::Amd), Some(pci)) => {
            video_budget_gib(amd_video_memory(&context.pci_devices.join(pci))) as u32
        }
        (Some(GpuMaker::Intel), Some(pci)) => {
            let total = crate::linux::xe::xe_card(context, pci)
                .and_then(|card| crate::card_share::whole_card::intel_vram(&card.render_node))
                .map_or(0, |(_, total)| total);
            video_budget_gib(total) as u32
        }
        _ => max_vram_gib(context),
    }
}

/// The video memory the daemon offers a guest on this AMD card, in bytes, from its PCI folder: the
/// card's own, or an APU's carve-out and what its GART reaches together. 0 if amdgpu doesn't say.
fn amd_video_memory(device: &Path) -> u64 {
    let number = |file: &str| fs::read_to_string(device.join(file)).ok()?.trim().parse::<u64>().ok();
    let own = number(AMD_VIDEO_MEMORY).unwrap_or(0);
    let carved_out = own > 0 && !device.join(AMD_MEMORY_MAKER).exists();
    if carved_out { own.saturating_add(number(AMD_GART_MEMORY).unwrap_or(0)) } else { own }
}

/// The memory in MiB setup wrote down for the NVIDIA card at `pci`. A setup from before it wrote down
/// every card's knows only its own card's.
fn card_memory_mib(context: &Context, pci: &str) -> u64 {
    let setup = read_setup(context);
    let own_card = setup.get("card").and_then(|card| card.get("pci")).and_then(Value::as_str) == Some(pci);
    let memories = setup.get(CARD_MEMORIES_FIELD).and_then(|memories| memories.get(pci));
    let memory = memories.or_else(|| setup.get(CARD_MEMORY_FIELD).filter(|_| own_card));
    memory.and_then(Value::as_u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Scratch, scratch_context};
    use serde_json::json;

    fn fields(value: Value) -> Fields {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn what_is_remembered_never_stops_the_app() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        assert!(read_prefs(&context).is_empty());
        write_prefs(&context, fields(json!({"width": 900, "monitor": "DP-1"}))).unwrap();
        write_prefs(&context, fields(json!({"width": 800}))).unwrap();
        assert_eq!(Value::Object(read_prefs(&context)), json!({"width": 800, "monitor": "DP-1"}));
        for bad in ["[1]", "{"] {
            fs::write(context.paths.prefs_file(), bad).unwrap();
            assert!(read_prefs(&context).is_empty());
        }
    }

    /// As the app, a machine's screen and `guesthouse-vm` do, from the first write on.
    #[test]
    fn what_several_programs_write_at_the_same_time_all_stays() {
        const EACH: usize = 25;
        type Write = fn(&Context, Fields) -> Result<()>;
        type Read = fn(&Context) -> Fields;
        for (write, read) in [(write_setup as Write, read_setup as Read), (write_prefs, read_prefs)] {
            let scratch = Scratch::new();
            let context = scratch_context(&scratch);
            std::thread::scope(|scope| {
                for writer in 0..4 {
                    let context = &context;
                    scope.spawn(move || {
                        for number in 0..EACH {
                            write(context, fields(json!({format!("{writer}-{number}"): true}))).unwrap();
                        }
                    });
                }
            });
            let found = read(&context).into_iter().filter(|(_, value)| value == &json!(true)).count();
            assert_eq!(found, 4 * EACH);
        }
    }

    /// A screen from before an update stays open, and writes the size of its window when it is closed.
    #[test]
    fn the_preferences_wait_for_a_program_of_the_version_before() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        write_prefs(&context, Fields::new()).unwrap();
        let path = context.paths.prefs_file();
        let old = fs::File::options().write(true).open(path.with_extension("json.lock")).unwrap();
        old.lock().unwrap();
        let mut before = read_prefs(&context);
        std::thread::scope(|scope| {
            let new = scope.spawn(|| write_prefs(&context, fields(json!({"from_new": true}))));
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert!(!new.is_finished());
            before.insert("from_old".into(), true.into());
            write_json(&path, &before).unwrap();
            drop(old);
            new.join().unwrap().unwrap();
        });
        assert_eq!(Value::Object(read_prefs(&context)), json!({"from_old": true, "from_new": true}));
    }

    #[test]
    fn a_file_that_cannot_be_read_is_not_written_over_and_one_that_makes_no_sense_is_kept() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        write_setup(&context, fields(json!({CARD_MEMORY_FIELD: 16 * 1024}))).unwrap();
        let path = context.paths.setup_file();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        write_setup(&context, fields(json!({"other": 1}))).unwrap_err();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(max_vram_gib(&context), 14);
        fs::write(&path, "{\"card\": ").unwrap();
        write_setup(&context, fields(json!({"other": 1}))).unwrap();
        assert!(read_setup(&context).contains_key("other"));
        assert_eq!(fs::read_to_string(with_suffix(&path, ".damaged")).unwrap(), "{\"card\": ");
    }

    #[test]
    fn the_cap_follows_the_card_setup_found() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        assert_eq!(max_vram_gib(&context), 0, "no card known yet");
        write_setup(&context, fields(json!({CARD_MEMORY_FIELD: 16 * 1024}))).unwrap();
        assert_eq!(max_vram_gib(&context), 14);
        write_setup(&context, fields(json!({CARD_MEMORY_FIELD: 32607}))).unwrap();
        assert_eq!(max_vram_gib(&context), 28, "28 GiB on a 32 GiB card");
    }

    #[test]
    fn a_machine_on_another_nvidia_card_has_that_cards_cap() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let card = json!({"pci": "0000:01:00.0"});
        write_setup(&context, fields(json!({"card": card, CARD_MEMORY_FIELD: 16376}))).unwrap();
        let on_setups = Machine::new("w", "W", "/d", "/v");
        let mut on_second = on_setups.clone();
        on_second.use_windows_card(GpuMaker::Nvidia, "0000:02:00.0");
        let mut on_first = on_setups.clone();
        on_first.use_windows_card(GpuMaker::Nvidia, "0000:01:00.0");
        assert_eq!(max_vram_gib_for(&context, &on_setups), 14);
        assert_eq!(max_vram_gib_for(&context, &on_first), 14, "setup's card by its address");
        assert_eq!(max_vram_gib_for(&context, &on_second), 0, "an old setup doesn't know the card");
        let memories = json!({"0000:01:00.0": 16376, "0000:02:00.0": 6144});
        write_setup(&context, fields(json!({CARD_MEMORIES_FIELD: memories}))).unwrap();
        assert_eq!(max_vram_gib_for(&context, &on_second), 4, "a 6 GiB card keeps 2 for the host");
        assert_eq!(max_vram_gib_for(&context, &on_setups), 14);
    }

    #[test]
    fn a_machine_on_an_amd_card_has_what_amdgpu_says_it_has() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        write_setup(&context, fields(json!({CARD_MEMORY_FIELD: 32607}))).unwrap();
        let mut on_amd = Machine::new("w", "W", "/d", "/v");
        on_amd.use_windows_card(GpuMaker::Amd, "0000:03:00.0");
        assert_eq!(
            max_vram_gib_for(&context, &on_amd),
            0,
            "not setup's NVIDIA card, and amdgpu says nothing"
        );
        let card = context.pci_devices.join("0000:03:00.0");
        fs::create_dir_all(&card).unwrap();
        fs::write(card.join(AMD_VIDEO_MEMORY), "17163091968\n").unwrap();
        fs::write(card.join(AMD_GART_MEMORY), "49082294272\n").unwrap();
        fs::write(card.join(AMD_MEMORY_MAKER), "samsung\n").unwrap();
        assert_eq!(max_vram_gib_for(&context, &on_amd), 14, "a 16 GiB card keeps 2 for the host");
        // A Radeon 610M, as amdgpu reads it on a PC with 91 GiB of RAM: no maker for its carve-out.
        fs::write(card.join(AMD_VIDEO_MEMORY), "2147483648\n").unwrap();
        fs::remove_file(card.join(AMD_MEMORY_MAKER)).unwrap();
        assert_eq!(max_vram_gib_for(&context, &on_amd), 42, "2 GiB and 46 GiB, less 6 for the host");
        fs::write(card.join(AMD_GART_MEMORY), "").unwrap();
        assert_eq!(max_vram_gib_for(&context, &on_amd), 1, "the carve-out alone keeps half for the host");
    }

    #[test]
    fn a_small_card_keeps_half_for_the_host_and_a_bigger_one_never_gives_less() {
        assert_eq!(video_budget_gib(2 * GIB), 1);
        assert_eq!(video_budget_gib(3 * GIB), 2);
        assert_eq!(video_budget_gib(4 * GIB), 2);
        assert_eq!(video_budget_gib(GIB), 1);
        let budgets: Vec<u64> = (0..=64).map(|gib| video_budget_gib(gib * GIB)).collect();
        assert!(budgets.windows(2).all(|pair| pair[0] <= pair[1]), "{budgets:?}");
    }

    #[test]
    fn an_intel_card_does_not_fall_back_to_setups_nvidia_memory() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        write_setup(&context, fields(json!({CARD_MEMORY_FIELD: 16_384}))).unwrap();
        let mut on_intel = Machine::new("i", "Intel", "/d", "/v");
        on_intel.kind = crate::machine::Kind::Windows;
        on_intel.use_windows_card(GpuMaker::Intel, "0000:03:00.0");
        assert_eq!(max_vram_gib_for(&context, &on_intel), 0);
    }

    #[test]
    fn an_i915_intel_card_is_not_queried_as_xe() {
        use crate::linux::amd::stand_in::fake_render_node;
        use crate::linux::xe::stand_in::fake_driver;
        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        context.drm_class = scratch.path("drm");
        let pci = "0000:00:02.0";
        fake_render_node(&scratch, 128, pci, "0x8086", 0x9a49);
        fake_driver(&scratch, pci, "i915");
        let mut on_i915 = Machine::new("i", "Intel", "/d", "/v");
        on_i915.kind = crate::machine::Kind::Windows;
        on_i915.use_windows_card(GpuMaker::Intel, pci);
        assert_eq!(max_vram_gib_for(&context, &on_i915), 0);
    }
}
