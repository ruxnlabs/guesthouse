//! guest/windows/nv-profiles.ps1's global profile: which values it writes, which it takes back, and what
//! it leaves to the user. NVAPI and the registry can't be reached here, so a table stands in for the
//! driver's global profile and another for the marks, and the script's own lists and functions run
//! against them.

use crate::{Said, functions_from, guest_script, quote, run, shell};

const PRESENT_METHOD: &str = "0x20D690F8";
const GL_ON_ANY_DISPLAY: &str = "0x2065EF11";
const GL_OWN_SURFACE: &str = "0x20324987";
/// What the script writes for each.
const WANTED: [(&str, u32); 3] = [(PRESENT_METHOD, 1), (GL_ON_ANY_DISPLAY, 2), (GL_OWN_SURFACE, 0x102)];
/// The marks this version leaves with what it writes.
const OUR_MARKS: [(&str, Mark); 3] = [
    (PRESENT_METHOD, Mark::Text("0x1")),
    (GL_ON_ANY_DISPLAY, Mark::Text("0x2")),
    (GL_OWN_SURFACE, Mark::Text("0x102")),
];
/// The value earlier versions wrote for GL_OWN_SURFACE, with the driver's own present thread.
const GL_OWN_SURFACE_BEFORE: u32 = 0x100;
/// What a machine from an earlier version has with the setting on: its three values, each marked with 1.
const EARLIER_VALUES: [(&str, u32); 3] =
    [(PRESENT_METHOD, 1), (GL_ON_ANY_DISPLAY, 2), (GL_OWN_SURFACE, GL_OWN_SURFACE_BEFORE)];
const EARLIER_MARKS: [(&str, Mark); 3] =
    [(PRESENT_METHOD, Mark::One), (GL_ON_ANY_DISPLAY, Mark::One), (GL_OWN_SURFACE, Mark::One)];

/// A mark as the registry holds it: the number 1 an earlier version wrote, or the text of the value.
#[derive(Clone, Copy)]
enum Mark {
    One,
    Text(&'static str),
}

/// The script's lists and its Set-Profile, run with `on` against a profile holding `values` and these
/// marks. Says what Set-Profile said, then each value and each mark left, in the order of the script's list.
fn set_profile(shell: &str, on: bool, values: &[(&str, u32)], marks: &[(&str, Mark)]) -> Said {
    let script = guest_script("nv-profiles.ps1");
    let values =
        values.iter().map(|(id, value)| format!("$values[[uint32]{id}] = [long]{value}")).collect::<Vec<_>>();
    let marks = marks
        .iter()
        .map(|(id, mark)| match mark {
            Mark::One => format!("$marks['{id}'] = [int]1"),
            Mark::Text(text) => format!("$marks['{id}'] = '{text}'"),
        })
        .collect::<Vec<_>>();
    run(
        shell,
        &format!(
            "{functions}
            {lists}
            $values = @{{}}; $marks = @{{}}
            {values}
            {marks}
            function Read-Setting([uint32]$Id) {{ if ($values.ContainsKey($Id)) {{ $values[$Id] }} else {{ -1 }} }}
            function Write-Setting([uint32]$Id, [uint32]$Value) {{ $values[$Id] = [long]$Value }}
            # As NVAPI, which can't take out a setting the profile doesn't have.
            function Remove-Setting([uint32]$Id) {{ if (-not $values.ContainsKey($Id)) {{ throw 'no such setting' }}; $values.Remove($Id) }}
            function Read-Mark([string]$Name) {{ $marks[$Name] }}
            function Set-Mark([string]$Name, [uint32]$Value) {{ $marks[$Name] = '0x{{0:X}}' -f $Value }}
            function Clear-Mark([string]$Name) {{ $marks.Remove($Name) }}
            $on = ${on}
            Set-Profile
            $ids = $settings | ForEach-Object {{ [uint32]$_[0] }}
            $ids | Where-Object {{ $values.ContainsKey($_) }} | ForEach-Object {{ 'value 0x{{0:X8}} = 0x{{1:X}}' -f $_, $values[$_] }}
            $ids | ForEach-Object {{ '0x{{0:X8}}' -f $_ }} | Where-Object {{ $marks.ContainsKey($_) }} |
                ForEach-Object {{ 'mark {{0}} = {{1}} ({{2}})' -f $_, $marks[$_], $marks[$_].GetType().Name }}",
            functions = functions_from(&script, &["Read-Written", "Plan-Setting", "Set-Profile"]),
            lists = lists_from(&script),
            values = values.join("\n"),
            marks = marks.join("\n"),
        ),
    )
}

/// PowerShell that sets the script's lists, `$settings` and `$markedWithOne`, as the script does.
fn lists_from(script: &std::path::Path) -> String {
    format!(
        "$parsed = [System.Management.Automation.Language.Parser]::ParseFile({path}, [ref]$null, [ref]$null)
        foreach ($list in 'settings', 'markedWithOne') {{
            $found = $parsed.Find({{ param($node) $node -is [System.Management.Automation.Language.AssignmentStatementAst] -and $node.Left.VariablePath.UserPath -eq $list }}, $false)
            if (-not $found) {{ throw \"no list $list\" }}
            . ([scriptblock]::Create($found.Extent.Text))
        }}",
        path = quote(script),
    )
}

/// The values and marks a start with the setting on leaves on a machine that had nothing.
fn all_ours() -> Vec<String> {
    let values = WANTED.iter().map(|(id, value)| format!("value {id} = 0x{value:X}"));
    let marks = WANTED.iter().map(|(id, value)| format!("mark {id} = 0x{value:X} (String)"));
    values.chain(marks).collect()
}

#[test]
fn a_new_machine_gets_every_value_marked_with_it() {
    let Some(shell) = shell() else { return };
    let said = set_profile(shell, true, &[], &[]);
    let mut expected = vec![format!(
        "profile: set {PRESENT_METHOD} = 1, set {GL_ON_ANY_DISPLAY} = 2, set {GL_OWN_SURFACE} = 258"
    )];
    expected.extend(all_ours());
    assert_eq!(said.lines(), expected, "{said}");
}

#[test]
fn an_earlier_versions_value_moves_to_the_new_one_with_the_setting_on() {
    let Some(shell) = shell() else { return };
    let said = set_profile(shell, true, &EARLIER_VALUES, &EARLIER_MARKS);
    assert_eq!(
        said.lines(),
        [
            format!("profile: kept {PRESENT_METHOD}, kept {GL_ON_ANY_DISPLAY}, set {GL_OWN_SURFACE} = 258")
                .as_str(),
            &format!("value {PRESENT_METHOD} = 0x1"),
            &format!("value {GL_ON_ANY_DISPLAY} = 0x2"),
            &format!("value {GL_OWN_SURFACE} = 0x102"),
            // The two it didn't write keep the 1 they had, which still says their value.
            &format!("mark {PRESENT_METHOD} = 1 (Int32)"),
            &format!("mark {GL_ON_ANY_DISPLAY} = 1 (Int32)"),
            &format!("mark {GL_OWN_SURFACE} = 0x102 (String)"),
        ],
        "{said}"
    );
    // And the start after that changes nothing.
    let marks =
        [(PRESENT_METHOD, Mark::One), (GL_ON_ANY_DISPLAY, Mark::One), (GL_OWN_SURFACE, Mark::Text("0x102"))];
    let again = set_profile(
        shell,
        true,
        &[(PRESENT_METHOD, 1), (GL_ON_ANY_DISPLAY, 2), (GL_OWN_SURFACE, 0x102)],
        &marks,
    );
    assert_eq!(again.lines()[0], "kept the profile", "{again}");
}

#[test]
fn an_earlier_versions_values_are_taken_back_with_the_setting_off() {
    let Some(shell) = shell() else { return };
    let said = set_profile(shell, false, &EARLIER_VALUES, &EARLIER_MARKS);
    assert_eq!(
        said.lines(),
        [format!(
            "profile: took back {PRESENT_METHOD}, took back {GL_ON_ANY_DISPLAY}, took back {GL_OWN_SURFACE}"
        )
        .as_str()],
        "nothing left{said}"
    );
}

#[test]
fn a_value_the_user_changed_stays() {
    let Some(shell) = shell() else { return };
    // The first was marked by an earlier version and the second by this one, and the user changed both since.
    let said = set_profile(
        shell,
        true,
        &[(PRESENT_METHOD, 1), (GL_ON_ANY_DISPLAY, 6), (GL_OWN_SURFACE, 0x101)],
        &[(PRESENT_METHOD, Mark::One), (GL_ON_ANY_DISPLAY, Mark::One), (GL_OWN_SURFACE, Mark::Text("0x102"))],
    );
    assert_eq!(
        said.lines(),
        [
            "kept the profile",
            &format!("value {PRESENT_METHOD} = 0x1"),
            &format!("value {GL_ON_ANY_DISPLAY} = 0x6"),
            &format!("value {GL_OWN_SURFACE} = 0x101"),
            &format!("mark {PRESENT_METHOD} = 1 (Int32)"),
        ],
        "the marks go{said}"
    );
    // With the setting off they stay too.
    let off = set_profile(shell, false, &[(GL_ON_ANY_DISPLAY, 6), (GL_OWN_SURFACE, 0x101)], &[]);
    assert_eq!(
        off.lines(),
        [
            "kept the profile",
            &format!("value {GL_ON_ANY_DISPLAY} = 0x6"),
            &format!("value {GL_OWN_SURFACE} = 0x101")
        ],
        "{off}"
    );
}

#[test]
fn the_new_value_set_by_the_user_stays_theirs() {
    let Some(shell) = shell() else { return };
    // Set by hand on a new machine, or over an earlier version's 0x100, which drops its mark.
    for marks in [&[][..], &[(GL_OWN_SURFACE, Mark::One)][..]] {
        let on = set_profile(
            shell,
            true,
            &[(PRESENT_METHOD, 1), (GL_ON_ANY_DISPLAY, 2), (GL_OWN_SURFACE, 0x102)],
            marks,
        );
        assert!(on.lines().contains(&format!("value {GL_OWN_SURFACE} = 0x102").as_str()), "{on}");
        assert!(!on.stdout.contains(&format!("mark {GL_OWN_SURFACE}")), "no mark of ours{on}");
        let off = set_profile(shell, false, &[(GL_OWN_SURFACE, 0x102)], marks);
        assert_eq!(off.lines()[1..], [format!("value {GL_OWN_SURFACE} = 0x102").as_str()], "{off}");
    }
}

#[test]
fn with_the_setting_off_nothing_unmarked_is_touched() {
    let Some(shell) = shell() else { return };
    let said =
        set_profile(shell, false, &[(PRESENT_METHOD, 1), (GL_OWN_SURFACE, GL_OWN_SURFACE_BEFORE)], &[]);
    assert_eq!(
        said.lines(),
        [
            "kept the profile",
            &format!("value {PRESENT_METHOD} = 0x1"),
            &format!("value {GL_OWN_SURFACE} = 0x100")
        ],
        "{said}"
    );
    let off = set_profile(shell, false, &WANTED, &OUR_MARKS);
    assert_eq!(off.lines().len(), 1, "everything of ours goes{off}");
}

#[test]
fn a_second_start_changes_nothing() {
    let Some(shell) = shell() else { return };
    let said = set_profile(shell, true, &WANTED, &OUR_MARKS);
    let mut expected = vec!["kept the profile".to_owned()];
    expected.extend(all_ours());
    assert_eq!(said.lines(), expected, "{said}");
    let off = set_profile(shell, false, &[], &[]);
    assert_eq!(off.lines(), ["kept the profile"], "{off}");
}

#[test]
fn a_mark_with_the_value_follows_a_later_change_of_it() {
    let Some(shell) = shell() else { return };
    // As a version after this one would find it if it wanted another value: the mark says what was
    // written, so the value is still ours, whatever number it is, and 1 is read as 1.
    let said = set_profile(
        shell,
        true,
        &[(PRESENT_METHOD, 1), (GL_ON_ANY_DISPLAY, 1), (GL_OWN_SURFACE, 0x302)],
        &[
            (PRESENT_METHOD, Mark::Text("0x1")),
            (GL_ON_ANY_DISPLAY, Mark::Text("0x1")),
            (GL_OWN_SURFACE, Mark::Text("0x302")),
        ],
    );
    assert_eq!(
        said.lines()[0],
        format!("profile: kept {PRESENT_METHOD}, set {GL_ON_ANY_DISPLAY} = 2, set {GL_OWN_SURFACE} = 258"),
        "{said}"
    );
    assert_eq!(said.lines()[1..], all_ours(), "{said}");
    // A mark this can't read says nothing, so the value is the user's, and the mark stays as it is.
    let odd = set_profile(shell, true, &[(GL_OWN_SURFACE, 0x302)], &[(GL_OWN_SURFACE, Mark::Text("ours"))]);
    assert!(odd.lines()[0].contains(&format!("kept {GL_OWN_SURFACE} = 770, the user's")), "{odd}");
    assert!(odd.lines().contains(&format!("mark {GL_OWN_SURFACE} = ours (String)").as_str()), "{odd}");
}

#[test]
fn a_marked_value_the_user_took_out_is_theirs() {
    let Some(shell) = shell() else { return };
    // Taken out by hand, under a mark of an earlier version's or this one's. With the setting on it's
    // written again and marked anew; with it off only the mark goes, as there's nothing to take out.
    for mark in [Mark::One, Mark::Text("0x102")] {
        let on = set_profile(
            shell,
            true,
            &[(PRESENT_METHOD, 1), (GL_ON_ANY_DISPLAY, 2)],
            &[(GL_OWN_SURFACE, mark)],
        );
        assert_eq!(
            on.lines()[0],
            format!("profile: kept {PRESENT_METHOD}, kept {GL_ON_ANY_DISPLAY}, set {GL_OWN_SURFACE} = 258"),
            "{on}"
        );
        assert!(on.lines().contains(&format!("value {GL_OWN_SURFACE} = 0x102").as_str()), "{on}");
        assert!(on.lines().contains(&format!("mark {GL_OWN_SURFACE} = 0x102 (String)").as_str()), "{on}");
        let off = set_profile(shell, false, &[], &[(GL_OWN_SURFACE, mark)]);
        assert_eq!(off.lines(), ["kept the profile"], "{off}");
    }
}

#[test]
fn a_mark_of_zero_or_one_this_cant_read_is_read_as_it_says() {
    let Some(shell) = shell() else { return };
    // 0 is a value like any other: written as 0x0, it's still ours.
    let zero = set_profile(shell, true, &[(GL_OWN_SURFACE, 0)], &[(GL_OWN_SURFACE, Mark::Text("0x0"))]);
    assert!(zero.lines()[0].contains(&format!("set {GL_OWN_SURFACE} = 258")), "{zero}");
    // A mark this can't read leaves the value and the mark alone with the setting off too.
    let odd = set_profile(shell, false, &[(GL_OWN_SURFACE, 0x302)], &[(GL_OWN_SURFACE, Mark::Text("ours"))]);
    assert_eq!(
        odd.lines(),
        [
            "kept the profile",
            &format!("value {GL_OWN_SURFACE} = 0x302"),
            &format!("mark {GL_OWN_SURFACE} = ours (String)")
        ],
        "{odd}"
    );
}

/// The marks in the registry itself, under a key of the test's own in the current user's hive: an
/// earlier version's DWORD 1 is read as its value, a mark written over it becomes text an earlier
/// version doesn't take for its 1, and it can be taken out again.
#[cfg(windows)]
#[test]
fn marks_in_the_registry() {
    let Some(shell) = shell() else { return };
    let script = guest_script("nv-profiles.ps1");
    let said = run(
        shell,
        &format!(
            "$ErrorActionPreference = 'Stop'
            {functions}
            {lists}
            $markKey = 'HKCU:\\Software\\GuesthouseTest-nv-profiles-' + $PID
            try {{
                New-Item -Path $markKey -Force | Out-Null
                New-ItemProperty -LiteralPath $markKey -Name '{GL_OWN_SURFACE}' -PropertyType DWord -Value 1 | Out-Null
                'earlier ' + (Read-Written '{GL_OWN_SURFACE}' (Read-Mark '{GL_OWN_SURFACE}'))
                Set-Mark '{GL_OWN_SURFACE}' 0x102
                $mark = Read-Mark '{GL_OWN_SURFACE}'
                'kind ' + (Get-Item -LiteralPath $markKey).GetValueKind('{GL_OWN_SURFACE}')
                'now ' + (Read-Written '{GL_OWN_SURFACE}' $mark)
                'an earlier version takes it for its own ' + ($mark -eq 1)
                Clear-Mark '{GL_OWN_SURFACE}'
                'gone ' + ($null -eq (Read-Mark '{GL_OWN_SURFACE}'))
                Remove-Item -LiteralPath $markKey
                Set-Mark '{PRESENT_METHOD}' 1
                'made anew ' + (Read-Mark '{PRESENT_METHOD}')
            }} finally {{
                Remove-Item -LiteralPath $markKey -Recurse -Force -ErrorAction SilentlyContinue
            }}",
            functions = functions_from(&script, &["Read-Written", "Read-Mark", "Set-Mark", "Clear-Mark"]),
            lists = lists_from(&script),
        ),
    );
    assert_eq!(
        said.lines(),
        [
            "earlier 256",
            "kind String",
            "now 258",
            "an earlier version takes it for its own False",
            "gone True",
            "made anew 0x1"
        ],
        "{said}"
    );
}
