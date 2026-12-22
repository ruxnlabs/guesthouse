//! guest/windows/nv-profiles.ps1, which writes the driver's present settings to its global profile and
//! takes back only its own. NVAPI and the registry are stood in for, the rest of the script runs whole.

use crate::{Said, Scratch, guest_script, quote, run, shell};
use std::fs;
use std::path::PathBuf;

const PRESENT_METHOD: &str = "0x20D690F8";
const CHAIN: &str = "0x2065EF11";
const SURFACE: &str = "0x20324987";

/// The profile and the marks as two tables, with the cmdlets the script reaches them by. The script
/// makes no NVAPI class of its own once there is one by that name.
const STAND_INS: &str = r#"
Add-Type -TypeDefinition @'
using System.Collections.Generic;
public static class GuesthouseDrs {
    public static Dictionary<uint, uint> Profile = new Dictionary<uint, uint>();
    public static List<string> Calls = new List<string>();
    public static long Read(uint id) { return Profile.ContainsKey(id) ? (long)Profile[id] : -1; }
    public static void Write(uint id, uint value) { Profile[id] = value; Calls.Add("write"); }
    public static void Remove(uint id) {
        if (!Profile.Remove(id)) throw new System.Exception("removed what isn't there");
        Calls.Add("remove");
    }
}
'@
$registry = @{}
function Get-ItemProperty { param($LiteralPath, $ErrorAction) [pscustomobject]$registry }
function New-Item { param($ItemType, $Path, [switch]$Force, $ErrorAction) }
function New-ItemProperty { param($LiteralPath, $Name, $PropertyType, $Value, [switch]$Force, $ErrorAction) $registry[$Name] = $Value }
function Remove-ItemProperty {
    param($LiteralPath, $Name, $ErrorAction)
    if (-not $registry.ContainsKey($Name)) { throw "no mark $Name" }
    $registry.Remove($Name)
}
"#;

/// A guest whose settings store is there already, so only the profile is at stake.
struct Guest {
    shell: &'static str,
    data: PathBuf,
    _scratch: Scratch,
}

impl Guest {
    fn new(shell: &'static str) -> Self {
        let scratch = Scratch::new();
        let data = scratch.path("ProgramData");
        let store = data.join("NVIDIA Corporation").join("Drs");
        fs::create_dir_all(&store).unwrap();
        for name in ["nvdrsdb0.bin", "nvdrsdb1.bin"] {
            fs::write(store.join(name), "profiles").unwrap();
        }
        Self { shell, data, _scratch: scratch }
    }

    /// Runs the script once for each of `starts`, the setting on or off, over a profile with these
    /// values and these marks. What it says comes first, and then a line for the profile, one for the
    /// marks and one for the calls that changed the profile.
    fn starts(&self, starts: &[bool], profile: &[(&str, u32)], marked: &[&str]) -> Said {
        let mut command = format!("$env:ProgramData = $env:windir = {}\n{STAND_INS}", quote(&self.data));
        for (id, value) in profile {
            command += &format!("[GuesthouseDrs]::Profile[{id}] = {value}\n");
        }
        for id in marked {
            command += &format!("$registry['{id}'] = 1\n");
        }
        for on in starts {
            command += &format!("$on = ${on}; & {}\n", quote(&guest_script("nv-profiles.ps1")));
        }
        command += "'profile: ' + (([GuesthouseDrs]::Profile.GetEnumerator() | Sort-Object Key | \
                    ForEach-Object { '0x{0:X8}=0x{1:X}' -f $_.Key, $_.Value }) -join ' ')\n\
                    'marks: ' + (($registry.Keys | Sort-Object) -join ' ')\n\
                    'calls: ' + ([GuesthouseDrs]::Calls -join ' ')\n";
        run(self.shell, &command)
    }
}

/// The last three lines: the profile, the marks and the calls.
fn left(said: &Said) -> [String; 3] {
    let lines = said.lines();
    assert!(lines.len() > 3 && !said.stdout.contains("FAILED"), "{said}");
    let end = &lines[lines.len() - 3..];
    ["profile:", "marks:", "calls:"]
        .into_iter()
        .zip(end)
        .map(|(name, line)| line.strip_prefix(name).unwrap_or_else(|| panic!("{said}")).trim().to_owned())
        .collect::<Vec<_>>()
        .try_into()
        .unwrap()
}

const OURS_NOW: &str = "0x20324987=0x102 0x2065EF11=0x2 0x20D690F8=0x1";
const ALL_MARKS: &str = "0x20324987 0x2065EF11 0x20D690F8";

#[test]
fn a_new_machine_gets_the_three_values_and_a_second_start_changes_nothing() {
    let Some(shell) = shell() else { return };
    let said = Guest::new(shell).starts(&[true, true], &[], &[]);
    assert_eq!(left(&said), [OURS_NOW, ALL_MARKS, "write write write"], "{said}");
    assert!(said.lines().contains(&"kept the profile"), "the second start{said}");
}

/// 0.14 to 0.22 wrote 0x100, and the mark doesn't say which value is ours.
#[test]
fn an_earlier_versions_value_moves_to_the_one_that_does_not_hang() {
    let Some(shell) = shell() else { return };
    let before = [(PRESENT_METHOD, 1), (CHAIN, 2), (SURFACE, 0x100)];
    let said = Guest::new(shell).starts(&[true], &before, &[PRESENT_METHOD, CHAIN, SURFACE]);
    assert_eq!(left(&said), [OURS_NOW, ALL_MARKS, "write"], "{said}");
    assert!(said.stdout.contains("set 0x20324987 = 258"), "{said}");
}

#[test]
fn with_the_setting_off_an_earlier_versions_value_is_taken_back_like_todays() {
    let Some(shell) = shell() else { return };
    for ours in [0x100, 0x102] {
        let before = [(PRESENT_METHOD, 1), (CHAIN, 2), (SURFACE, ours)];
        let said = Guest::new(shell).starts(&[false], &before, &[PRESENT_METHOD, CHAIN, SURFACE]);
        assert_eq!(left(&said), ["", "", "remove remove remove"], "{ours:#x}{said}");
    }
}

/// With no mark the value is the user's, whichever it is, and with a mark so is one we never wrote.
#[test]
fn a_value_the_user_set_stays_with_the_setting_on_and_off() {
    let Some(shell) = shell() else { return };
    let guest = Guest::new(shell);
    for on in [true, false] {
        for (theirs, marked) in [(0x100, false), (0x102, false), (0, false), (0x101, true), (0, true)] {
            let marks: &[&str] = if marked { &[SURFACE] } else { &[] };
            let said = guest.starts(&[on], &[(SURFACE, theirs)], marks);
            let [profile, marks, _] = left(&said);
            assert!(profile.contains(&format!("0x20324987=0x{theirs:X}")), "on {on}, {theirs:#x}{said}");
            assert!(!marks.contains(SURFACE), "on {on}, {theirs:#x}{said}");
        }
    }
}

/// A user who took our value out gets it again only while the setting is on, as before.
#[test]
fn a_marked_value_that_is_gone_is_written_again_only_with_the_setting_on() {
    let Some(shell) = shell() else { return };
    let guest = Guest::new(shell);
    let said = guest.starts(&[true], &[], &[SURFACE]);
    assert_eq!(left(&said)[..2], [OURS_NOW, ALL_MARKS], "{said}");
    let said = guest.starts(&[false], &[], &[SURFACE]);
    assert_eq!(left(&said), ["", "", ""], "{said}");
}
