use super::super::minidump::{DumpModule, ParsedMinidump};
use super::super::pe_debug::sanitize_pdb_basename;
use super::*;
use guesthouse_lens_capture::{first_own_frame, is_system_frame};
use std::collections::HashMap;

/// Four bytes from its end is in the middle of a character.
const CUT_IN_A_CHARACTER: &str = "a\u{4e2d}\u{4e2d}";

#[test]
fn a_name_s_ending_is_told_from_its_stem_in_any_case() {
    assert_eq!(stem_before("Game.PDB", ".pdb"), Some("Game"));
    assert_eq!(stem_before("\u{4e2d}.pdb", ".pdb"), Some("\u{4e2d}"));
    for other in ["", ".pdb", "pdb", "game.exe", CUT_IN_A_CHARACTER] {
        assert_eq!(stem_before(other, ".pdb"), None, "{other}");
    }
}

#[test]
fn no_name_of_a_file_or_a_module_breaks_what_reads_it() {
    assert!(!is_pdb_file_name(CUT_IN_A_CHARACTER));
    assert_eq!(sanitize_pdb_basename(CUT_IN_A_CHARACTER), None);
    let module = DumpModule { base: 0x1000, size: 0x100, image_name: CUT_IN_A_CHARACTER.to_owned() };
    let dump = ParsedMinidump { modules: vec![module], ..ParsedMinidump::default() };
    assert_eq!(dump.primary_proc_name().as_deref(), Some(CUT_IN_A_CHARACTER));
}

#[test]
fn one_pdb_path_that_can_t_be_used_does_not_cost_the_others() {
    let [good, network] = [r"C:\game\pdb", r"\\server\share"].map(str::to_owned);
    assert_eq!(usable_pdb_paths(&[good.clone(), network]), (vec![good.clone()], false));
    assert_eq!(usable_pdb_paths(std::slice::from_ref(&good)), (vec![good], true));
    assert_eq!(usable_pdb_paths(&[]), (vec![], true));
}

#[test]
fn module_map_and_first_own_frame_fail_closed_cleanly() {
    let mut map = ModuleMap::default();
    map.insert(0x7FF7_0000_0000, 0x20_0000, r"\Device\HarddiskVolume3\game\game.exe");
    map.insert(0x7FFA_1000_0000, 0x10_0000, r"C:\Windows\System32\ntdll.dll");
    assert_eq!(map.format_offset(0x7FF7_0000_1234), "game.exe+0x1234");
    assert_eq!(map.format_offset(0x1234), "0x1234");

    assert!(is_system_frame("ntdll.dll!NtWaitForSingleObject+0x14"));
    assert!(is_system_frame("d3d11.dll+0x4400"));
    assert!(!is_system_frame("game.exe!PhysicsStep+0x80"));

    let stack = vec![
        "ntdll.dll!ZwWaitForSingleObject".into(),
        "KERNELBASE.dll!WaitForSingleObjectEx".into(),
        "game.exe!RenderWait+0x42".into(),
    ];
    assert_eq!(first_own_frame(&stack).as_deref(), Some("game.exe!RenderWait+0x42"));
}

#[test]
fn pdb_search_path_accepts_regular_pdb_files_via_verified_parent_and_rejects_reparse() {
    let attrs: HashMap<&str, PathAttrKind> = HashMap::from([
        (r"C:\game", PathAttrKind::Directory),
        (r"C:\game\pdb", PathAttrKind::Directory),
        (r"C:\game\pdb\app.pdb", PathAttrKind::RegularFile),
        (r"C:\game\pdb\other.pdb", PathAttrKind::RegularFile),
        (r"C:\game\pdb\readme.txt", PathAttrKind::RegularFile),
        (r"C:\game\pdb\link.pdb", PathAttrKind::Reparse),
        (r"C:\linkdir", PathAttrKind::Reparse),
        (r"C:\linkdir\app.pdb", PathAttrKind::RegularFile),
        (r"C:\root.pdb", PathAttrKind::RegularFile),
        (r"Z:\net", PathAttrKind::Directory),
        (r"Z:\net\app.pdb", PathAttrKind::RegularFile),
    ]);
    let dirs = resolve_local_pdb_search_dirs(
        &[
            r"C:\game\pdb\app.pdb".into(),
            r"C:\game\pdb\other.pdb".into(),
            r"C:\game\pdb\readme.txt".into(),
            r"C:\game\pdb\link.pdb".into(),
            r"C:\linkdir\app.pdb".into(),
            r"C:\root.pdb".into(),
            r"Z:\net\app.pdb".into(),
        ],
        |root| root.eq_ignore_ascii_case(r"C:\"),
        |p| attrs.get(p).copied().unwrap_or(PathAttrKind::Missing),
    );
    assert_eq!(dirs, vec![r"C:\game\pdb"]);
}

#[test]
fn only_a_plain_path_on_a_drive_is_local() {
    // Local PE/PDB verification helpers & NT device path translation.
    assert_eq!(
        split_verified_local_file_path(r"C:\bench\lua_cli.exe"),
        Some((r"C:\", vec!["bench", "lua_cli.exe"]))
    );
    for bad in [
        r"\\server\share\a.exe",
        r"C:\bench\..\a.exe",
        r"C:\bench\a.exe:stream",
        "C:/bench/a.exe",
        r"C:\",
        "",
    ] {
        assert!(split_verified_local_file_path(bad).is_none(), "should reject {bad:?}");
    }
    assert_eq!(module_pdb_filename(r"C:\bench\lua_cli.exe").as_deref(), Some("lua_cli.pdb"));
    assert_eq!(module_pdb_filename(r"\Device\HarddiskVolume3\app\game.dll").as_deref(), Some("game.pdb"));
    assert_eq!(module_pdb_filename(r"C:\bench\evil:stream.exe"), None);
    let dos = vec![(r"\Device\HarddiskVolume3".to_owned(), r"C:\".to_owned())];
    assert_eq!(
        translate_nt_device_path(r"\Device\HarddiskVolume3\bench\imgui_vram_d3d11.exe", &dos),
        r"C:\bench\imgui_vram_d3d11.exe"
    );
}

#[test]
fn a_path_without_a_drive_is_looked_for_on_the_fixed_ones() {
    let dos = vec![
        (r"\Device\HarddiskVolume3".to_owned(), r"C:\".to_owned()),
        (r"\Device\HarddiskVolume4".to_owned(), r"D:\".to_owned()),
        (r"\Device\HarddiskVolume5".to_owned(), r"c:\".to_owned()),
    ];
    // Already-local (including PEB/Toolhelp `\.` interior segments) and mapped NT device paths.
    assert_eq!(
        resolve_local_pe_candidates(r"C:\bench\nuklear_hud_sim.exe", &dos),
        vec![r"C:\bench\nuklear_hud_sim.exe"]
    );
    assert_eq!(
        resolve_local_pe_candidates(r"C:\lens-work\src\.\build\nuklear_hud_sim.exe", &dos),
        vec![r"C:\lens-work\src\build\nuklear_hud_sim.exe"]
    );
    assert_eq!(
        resolve_local_pe_candidates(r"\Device\HarddiskVolume3\bench\nuklear_hud_sim.exe", &dos),
        vec![r"C:\bench\nuklear_hud_sim.exe"]
    );
    // Drive-less volume-relative NT paths from ETW Image/Load expand across unique fixed roots.
    assert_eq!(
        resolve_local_pe_candidates(r"\lens-work\src\build\nuklear_hud_sim.exe", &dos),
        vec![r"C:\lens-work\src\build\nuklear_hud_sim.exe", r"D:\lens-work\src\build\nuklear_hud_sim.exe",]
    );
    assert_eq!(
        resolve_local_pe_candidates(r"\lens-work\.\build\nuklear_hud_sim.exe", &dos),
        vec![r"C:\lens-work\build\nuklear_hud_sim.exe", r"D:\lens-work\build\nuklear_hud_sim.exe",]
    );
    // Reject UNC, unmapped \Device\..., \??\..., traversal, trailing dot, ADS, slash, wildcard.
    for bad in [
        r"\\attacker\share\evil.exe",
        r"\Device\HarddiskVolume9\bench\evil.exe",
        r"\device\Mup\server\evil.exe",
        r"\??\C:\bench\evil.exe",
        r"C:\bench\..\Windows\evil.exe",
        r"\bench\..\Windows\evil.exe",
        r"C:\bench\.",
        r"\bench\.",
        r"\bench\evil.exe:ads",
        r"\bench/evil.exe",
        r"\bench\*.exe",
        r"\bench\",
        r"\",
        "bare.exe",
        "",
    ] {
        assert!(
            resolve_local_pe_candidates(bad, &dos).is_empty(),
            "must reject unsafe/unmapped candidate path: {bad:?}"
        );
    }
}

#[test]
fn a_symbol_only_names_what_is_in_it() {
    assert!(is_in_symbol(224, 0) && is_in_symbol(224, 223));
    assert!(!is_in_symbol(224, 224) && !is_in_symbol(224, 0x55F04));
    assert!(is_in_symbol(0, 0x10), "its size isn't known");
}
