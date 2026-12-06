//! guest/windows/guest-rights.ps1, which keeps Guesthouse's folders for SYSTEM and administrators. Its
//! folder functions run on a folder that stands in for C:\gpupv as a guest made before it has it: a folder
//! that takes "Authenticated Users may change" from above, as one made at the top of drive C does, with
//! a file someone else gave rights on, a link out of it and a second name for a file outside it. The
//! folder's owner in the test is the account the test runs as, as the test can't give it to the
//! administrators' group, and so that account may change it as the administrators may in a guest. Answer-file removal runs anywhere, with the setup values made up.

use crate::{Said, Scratch, functions_from, guest_script, quote, run, shell};

fn rights_script() -> std::path::PathBuf {
    guest_script("guest-rights.ps1")
}

fn run_with(shell: &str, functions: &[&str], command: &str) -> Said {
    run(
        shell,
        &format!("$ErrorActionPreference = 'Stop'\n{}{command}", functions_from(&rights_script(), functions)),
    )
}

#[cfg(windows)]
const FOLDER_FUNCTIONS: [&str; 10] = [
    "Get-Sid",
    "Get-Rule",
    "Test-Link",
    "Remove-Link",
    "Set-FolderRules",
    "Test-Inherits",
    "Repair-Inside",
    "Set-TokenRules",
    "Set-KeysRules",
    "Set-GuestFolder",
];

/// What the folder has, after: each item a SID other than SYSTEM's or the administrators' may change,
/// each it may read the token as, whether the folder still takes rules from above, and what became of
/// the link and the file outside.
#[cfg(windows)]
const LOOK: &str = r#"
$changes = [System.Security.AccessControl.FileSystemRights]'WriteData, AppendData, WriteExtendedAttributes, WriteAttributes, Delete, DeleteSubdirectoriesAndFiles, ChangePermissions, TakeOwnership'
$ours = 'S-1-5-18', 'S-1-5-32-544', $me
foreach ($item in @(Get-Item -LiteralPath $root -Force) + @(Get-ChildItem -LiteralPath $root -Recurse -Force)) {
    foreach ($rule in (Get-Acl -LiteralPath $item.FullName).GetAccessRules($true, $true, [System.Security.Principal.SecurityIdentifier])) {
        if ($ours -contains $rule.IdentityReference.Value -or $rule.AccessControlType -ne 'Allow') { continue }
        if ($rule.FileSystemRights -band $changes) { "changes $($item.Name) $($rule.IdentityReference.Value)" }
        if ($item.Name -eq 'token.txt') { "reads token.txt $($rule.IdentityReference.Value)" }
    }
}
"from above $(-not (Get-Acl -LiteralPath $root).AreAccessRulesProtected)"
"link there $(Test-Path -LiteralPath (Join-Path $root 'lean'))"
"outside kept $(Test-Path -LiteralPath (Join-Path $outside 'keep.txt'))"
"second name there $(Test-Path -LiteralPath (Join-Path $root 'second.txt'))"
"outside rules kept $((Get-Acl -LiteralPath (Join-Path $outside 'linked.txt')).Sddl -eq $linkedBefore)"
"#;

/// Gives the test's account its folder back, so the scratch folder can go.
#[cfg(windows)]
const GIVE_BACK: &str = r#"
$me = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
& icacls.exe $root /grant "*${me}:(OI)(CI)F" /T /C /Q | Out-Null
"#;

/// A folder as a guest made before has it: it takes "Authenticated Users may change" from above.
#[cfg(windows)]
const MAKE: &str = r#"
$me = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
New-Item -ItemType Directory -Force $root, (Join-Path $root 'cap'), $outside | Out-Null
$above = Get-Acl -LiteralPath $root
$above.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule (New-Object System.Security.Principal.SecurityIdentifier 'S-1-5-11'), 'Modify', 'ContainerInherit, ObjectInherit', 'None', 'Allow'))
Set-Acl -LiteralPath $root -AclObject $above
'agent' | Set-Content -LiteralPath (Join-Path $root 'agent.ps1')
'token' | Set-Content -LiteralPath (Join-Path $root 'token.txt')
'mode' | Set-Content -LiteralPath (Join-Path $root 'cap\setmode.txt')
$given = Join-Path $root 'given.ps1'
'given' | Set-Content -LiteralPath $given
$rules = Get-Acl -LiteralPath $given
$rules.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule (New-Object System.Security.Principal.SecurityIdentifier 'S-1-1-0'), 'FullControl', 'Allow'))
Set-Acl -LiteralPath $given -AclObject $rules
'keep' | Set-Content -LiteralPath (Join-Path $outside 'keep.txt')
'linked' | Set-Content -LiteralPath (Join-Path $outside 'linked.txt')
New-Item -ItemType Junction -Path (Join-Path $root 'lean') -Target $outside | Out-Null
New-Item -ItemType HardLink -Path (Join-Path $root 'second.txt') -Target (Join-Path $outside 'linked.txt') | Out-Null
$linkedBefore = (Get-Acl -LiteralPath (Join-Path $outside 'linked.txt')).Sddl
"#;

#[cfg(windows)]
#[test]
fn only_system_and_administrators_change_the_guest_folder() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let (root, outside) = (scratch.path("gpupv"), scratch.path("outside"));
    let said = run_with(
        shell,
        &FOLDER_FUNCTIONS,
        &format!(
            "$root = {}\n$outside = {}\n{MAKE}\ntry {{ Set-GuestFolder $root $me | Out-Null\n{LOOK} }} finally {{ {GIVE_BACK} }}",
            quote(&root),
            quote(&outside)
        ),
    );
    assert_eq!(said.code, Some(0), "{said}");
    assert_eq!(
        said.lines(),
        [
            "from above False",
            "link there False",
            "outside kept True",
            "second name there False",
            "outside rules kept True",
        ],
        "{said}"
    );
}

/// The token is rewritten in place when the host moves the guest to a new one, as `Set-Content` does,
/// and it keeps its rules through that.
#[cfg(windows)]
#[test]
fn the_token_keeps_its_rules_when_it_changes() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let (root, outside) = (scratch.path("gpupv"), scratch.path("outside"));
    let said = run_with(
        shell,
        &FOLDER_FUNCTIONS,
        &format!(
            "$root = {}\n$outside = {}\n{MAKE}\ntry {{ Set-GuestFolder $root $me | Out-Null
            Set-Content -LiteralPath (Join-Path $root 'token.txt') -Value 'new token' -ErrorAction Stop
            $rules = Get-Acl -LiteralPath (Join-Path $root 'token.txt')
            \"protected $($rules.AreAccessRulesProtected)\"
            ($rules.GetAccessRules($true, $true, [System.Security.Principal.SecurityIdentifier]) | ForEach-Object {{ $_.IdentityReference.Value }} | Where-Object {{ $_ -ne $me }} | Sort-Object) -join ' '
            }} finally {{ {GIVE_BACK} }}",
            quote(&root),
            quote(&outside)
        ),
    );
    assert_eq!(said.code, Some(0), "{said}");
    assert_eq!(said.lines(), ["protected True", "S-1-5-18 S-1-5-32-544"], "{said}");
}

/// The folder's repair puts every file under the folder's rules but the token, whose own rules come
/// after it, so the token never has the folder's for a moment, and the copy of it a move cut short
/// left, and the keys' folder, which keeps its own. Windows' rules are stood in.
#[test]
fn the_repair_leaves_the_token_to_its_own_rules() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let root = scratch.path("folder");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(root.join("keys")).unwrap();
    for name in ["token.txt", "token.txt.new", "agent.ps1", "keys/clipboard.key", "keys.txt"] {
        std::fs::write(root.join(name), name).unwrap();
    }
    let said = run_with(
        shell,
        &["Repair-Inside"],
        &format!(
            "function Test-Link {{ $false }}
            function Test-Inherits {{ $false }}
            function Get-Acl {{
                $rules = [pscustomobject]@{{}}
                foreach ($name in 'SetOwner', 'GetAccessRules', 'RemoveAccessRuleSpecific', 'SetAccessRuleProtection') {{
                    $rules | Add-Member -MemberType ScriptMethod -Name $name -Value {{ }}
                }}
                $rules
            }}
            function Set-Acl {{ param($LiteralPath, $AclObject) \"rules of $(Split-Path -Leaf $LiteralPath)\" }}
            $root = {root}
            Repair-Inside $root 'owner' -Leave (Join-Path $root 'token.txt') -LeaveFolder (Join-Path $root 'keys')",
            root = quote(&root)
        ),
    );
    let mut lines = said.lines();
    lines.sort_unstable();
    assert_eq!(lines, ["rules of agent.ps1", "rules of keys.txt"], "{said}");
}

/// A guest from before had the account at the console given the token by a helper's start. Each
/// start's repair takes every grant of the token's own away and gives it SYSTEM's and the
/// administrators' alone. Windows' rules are stood in.
#[test]
fn a_grant_of_the_token_from_before_goes() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let token = scratch.path("token.txt");
    std::fs::write(&token, "token").unwrap();
    let said = run_with(
        shell,
        &["Set-TokenRules"],
        &format!(
            "function Get-Sid([string]$Sid) {{ $Sid }}
            function Get-Rule($Who, [string]$Rights) {{ \"$Who $Rights\" }}
            function Get-Acl {{
                $rules = [pscustomobject]@{{ Rules = [System.Collections.ArrayList]@('S-1-5-21-1-2-3-1001 Read', 'S-1-5-18 FullControl') }}
                $rules | Add-Member -MemberType ScriptMethod -Name SetOwner -Value {{ }}
                $rules | Add-Member -MemberType ScriptMethod -Name SetAccessRuleProtection -Value {{ param($Protect, $Keep) \"protected $Protect, kept $Keep\" }}
                $rules | Add-Member -MemberType ScriptMethod -Name GetAccessRules -Value {{ @($this.Rules) }}
                $rules | Add-Member -MemberType ScriptMethod -Name RemoveAccessRuleSpecific -Value {{ param($Rule) $this.Rules.Remove($Rule) }}
                $rules | Add-Member -MemberType ScriptMethod -Name AddAccessRule -Value {{ param($Rule) [void]$this.Rules.Add($Rule) }}
                $rules
            }}
            function Set-Acl {{ param($LiteralPath, $AclObject) $AclObject.Rules }}
            Set-TokenRules {token} 'S-1-5-32-544'",
            token = quote(&token)
        ),
    );
    assert_eq!(
        said.lines(),
        [
            "protected True, kept False",
            "S-1-5-18 FullControl",
            "S-1-5-32-544 FullControl",
            "S-1-5-32-544 FullControl"
        ],
        "{said}"
    );
}

/// The keys' folder is for SYSTEM and administrators alone, whatever it was given, and what is in it
/// has only what it gives. Windows' rules are stood in.
#[test]
fn the_keys_folder_is_for_system_and_administrators_alone() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let keys = scratch.path("keys");
    std::fs::create_dir_all(&keys).unwrap();
    std::fs::write(keys.join("files.key"), "key").unwrap();
    let said = run_with(
        shell,
        &["Set-KeysRules"],
        &format!(
            "function Get-Sid([string]$Sid) {{ $Sid }}
            function Get-Rule($Who, [string]$Rights, [string]$Inherit) {{ \"$Who $Rights $Inherit\" }}
            function Get-Acl {{
                $rules = [pscustomobject]@{{ Rules = [System.Collections.ArrayList]@('S-1-5-32-545 Read', 'S-1-5-18 FullControl') }}
                $rules | Add-Member -MemberType ScriptMethod -Name SetOwner -Value {{ }}
                $rules | Add-Member -MemberType ScriptMethod -Name SetAccessRuleProtection -Value {{ param($Protect, $Keep) \"protected $Protect, kept $Keep\" }}
                $rules | Add-Member -MemberType ScriptMethod -Name GetAccessRules -Value {{ @($this.Rules) }}
                $rules | Add-Member -MemberType ScriptMethod -Name RemoveAccessRuleSpecific -Value {{ param($Rule) $this.Rules.Remove($Rule) }}
                $rules | Add-Member -MemberType ScriptMethod -Name AddAccessRule -Value {{ param($Rule) [void]$this.Rules.Add($Rule) }}
                $rules
            }}
            function Set-Acl {{ param($LiteralPath, $AclObject) $AclObject.Rules }}
            function Repair-Inside($Folder, $Owner) {{ \"repair inside $(Split-Path -Leaf $Folder)\" }}
            Set-KeysRules {keys} 'S-1-5-32-544'
            Set-KeysRules {missing} 'S-1-5-32-544'",
            keys = quote(&keys),
            missing = quote(&scratch.path("missing")),
        ),
    );
    assert_eq!(
        said.lines(),
        [
            "protected True, kept False",
            "S-1-5-18 FullControl ContainerInherit, ObjectInherit",
            "S-1-5-32-544 FullControl ContainerInherit, ObjectInherit",
            "S-1-5-32-544 FullControl ContainerInherit, ObjectInherit",
            "repair inside keys",
        ],
        "{said}"
    );
}

/// Setup's values as Windows keeps them under HKLM\SYSTEM\Setup, made up, so nothing reads the
/// registry.
fn answer_file_after(setup: &str) -> (Said, bool) {
    let Some(shell) = shell() else { return (run_nothing(), true) };
    let scratch = Scratch::new();
    let file = scratch.path("unattend.xml");
    std::fs::write(&file, "<Password>").unwrap();
    let said = run_with(
        shell,
        &["Remove-AnswerFile"],
        &format!(
            "function Get-ItemProperty {{ param($LiteralPath, $ErrorAction) if ($LiteralPath -eq 'setup') {{ {setup} }} }}
            Remove-AnswerFile {} 'setup'",
            quote(&file)
        ),
    );
    let kept = file.exists();
    (said, kept)
}

fn run_nothing() -> Said {
    Said { stdout: String::new(), stderr: String::new(), code: Some(0), command: String::new() }
}

#[test]
fn the_answer_file_goes_once_setup_has_finished() {
    if shell().is_none() {
        return;
    }
    let (said, kept) =
        answer_file_after("[pscustomobject]@{ SystemSetupInProgress = 0; OOBEInProgress = 0 }");
    assert_eq!(said.code, Some(0), "{said}");
    assert!(!kept, "{said}");
}

#[test]
fn the_answer_file_stays_while_setup_runs() {
    if shell().is_none() {
        return;
    }
    for setup in [
        "[pscustomobject]@{ SystemSetupInProgress = 1; OOBEInProgress = 0 }",
        "[pscustomobject]@{ SystemSetupInProgress = 0; OOBEInProgress = 1 }",
        "$null",
    ] {
        let (said, kept) = answer_file_after(setup);
        assert_eq!(said.code, Some(0), "{said}");
        assert!(kept, "{setup}{said}");
    }
}

/// The Windows host's report has its own copy of the function, run at each of its guests' starts.
#[test]
fn the_windows_hosts_report_removes_the_answer_file_the_same_way() {
    let function = |path: &std::path::Path| {
        let text = std::fs::read_to_string(path).unwrap().replace("\r\n", "\n");
        let start = text.find("function Remove-AnswerFile").unwrap_or_else(|| panic!("{}", path.display()));
        let end = start + text[start..].find("\n}\n").unwrap();
        text[start..end].to_owned()
    };
    let report = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../windows/host/guest/report.ps1");
    assert_eq!(function(&report), function(&rights_script()));
    let text = std::fs::read_to_string(&report).unwrap().replace("\r\n", "\n");
    assert!(text.contains("Remove-AnswerFile 'C:\\Windows\\Panther\\unattend.xml' 'HKLM:\\SYSTEM\\Setup'"));
}

/// Windows' own sign-in from the answer file can leave the password in Winlogon's key, which every
/// account may read. The step every start runs moves it to the LSA secret, with the registry and the
/// LSA stood in, so nothing here reads or writes either.
fn move_left(shell: &str, values: &str, takes: bool) -> Said {
    let takes = if takes { "$true" } else { "$false" };
    run(
        shell,
        &format!(
            "$ErrorActionPreference = 'Stop'
            {}
            $values = @{{ {values} }}
            $given = @{{}}
            function Get-ItemProperty {{ param($LiteralPath, $Name, $ErrorAction)
                if ($LiteralPath -ne 'stand-in') {{ throw \"asked $LiteralPath\" }}
                if ($values.ContainsKey($Name)) {{ [pscustomobject]@{{ $Name = $values[$Name] }} }} }}
            function Remove-ItemProperty {{ param($LiteralPath, $Name, $ErrorAction)
                if ($LiteralPath -ne 'stand-in') {{ throw \"asked $LiteralPath\" }}
                $values.Remove($Name) }}
            function Save-LogonSecret {{ param($Secret) $given['secret'] = $Secret; {takes} }}
            \"answer $(Move-LeftPassword 'stand-in')\"
            foreach ($name in @($values.Keys | Sort-Object)) {{ \"$name=$($values[$name])\" }}
            \"secret $($given['secret'])\"",
            functions_from(&guest_script("logon-secret.ps1"), &["Move-LeftPassword"])
        ),
    )
}

#[test]
fn a_sign_in_password_left_in_the_registry_moves_to_the_secret() {
    let Some(shell) = shell() else { return };
    let values = "AutoAdminLogon = '1'; DefaultUserName = 'guest'; DefaultPassword = 'pw1234'";
    let said = move_left(shell, values, true);
    assert_eq!(said.code, Some(0), "{said}");
    assert_eq!(
        said.lines(),
        ["answer moved", "AutoAdminLogon=1", "DefaultUserName=guest", "secret pw1234"],
        "{said}"
    );
    let refused = move_left(shell, values, false);
    assert_eq!(
        refused.lines(),
        ["answer refused", "AutoAdminLogon=1", "DefaultUserName=guest", "secret pw1234"],
        "{refused}"
    );
    let none = move_left(shell, "AutoAdminLogon = '1'", true);
    assert_eq!(none.lines(), ["answer none", "AutoAdminLogon=1", "secret"], "{none}");
}

/// One copy of the step: the Linux host's start runs it after the folder's rules, and the Windows
/// host's screen script is given the same file in front of it.
#[test]
fn every_host_runs_the_one_copy_of_the_sign_in_step() {
    let read = |path: std::path::PathBuf| std::fs::read_to_string(path).unwrap();
    let shared = read(guest_script("logon-secret.ps1"));
    for function in ["function Save-LogonSecret", "function Move-LeftPassword"] {
        assert_eq!(shared.matches(function).count(), 1, "{function}");
        let screen = read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../shared/remote-view/guest/screen.ps1"),
        );
        assert!(!screen.contains(function), "screen.ps1 has its own {function}");
        assert!(!read(rights_script()).contains(function), "guest-rights.ps1 has its own {function}");
    }
    assert!(
        read(rights_script())
            .contains("Move-LeftPassword 'HKLM:\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Winlogon'")
    );
    let setup = read(guest_script("setup.ps1"));
    let loaded = setup.find(". (Join-Path $PSScriptRoot 'logon-secret.ps1')").unwrap();
    assert!(loaded < setup.find("& (Join-Path $PSScriptRoot 'guest-rights.ps1')").unwrap());
}

/// A recipe's runner writes in the run's folder it is given, in the account's profile in a guest,
/// and in nothing of SYSTEM's: here it runs a script step from a recipe in a stand-in folder.
#[cfg(windows)]
#[test]
fn a_recipe_writes_only_in_its_runs_own_folder() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let runs = scratch.path("runs");
    std::fs::create_dir_all(runs.join("earlier")).unwrap();
    std::fs::write(runs.join("earlier/status.txt"), "end\n").unwrap();
    let data = scratch.path("data.json");
    std::fs::write(
        &data,
        r#"{"winget_seconds": 1, "steps": [{"number": 1, "kind": "script", "value": "exit 0"}]}"#,
    )
    .unwrap();
    let work = runs.join("this");
    let said = run(
        shell,
        &format!(
            "& {} -Work {} -Data {}",
            quote(&guest_script("recipe-run.ps1")),
            quote(&work),
            quote(&data)
        ),
    );
    let status = std::fs::read_to_string(work.join("status.txt")).unwrap_or_default();
    assert_eq!(status.lines().collect::<Vec<_>>(), ["begin", "start 1", "ok 1", "end"], "{said}");
    assert!(work.join("run.pid").is_file() && work.join("step-1.ps1").is_file(), "{said}");
    assert!(!runs.join("earlier").exists(), "an earlier run's folder goes{said}");
    assert_eq!(
        crate::names(scratch.path("").as_path()),
        ["data.json", "runs/this/run.pid", "runs/this/status.txt", "runs/this/step-1.ps1"]
    );
}
