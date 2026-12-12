//! What a start does with tools Guesthouse Tools' setup installed: whose entry it is, a later
//! version left alone, and a signed program kept.

use super::*;

/// The entry in Settings > Apps removes the tools with uninstall.ps1, until Guesthouse Tools' setup has
/// installed them: then it is the setup's, and a start keeps it so, with only its version and place.
#[test]
fn the_entry_is_the_setups_once_the_setup_installed_the_tools() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let said = tools.run(&Guest::default(), &FIRST);
    let first = did(&said);
    assert!(first.contains(&"entry DisplayName=Guesthouse guest tools"), "{said}");
    assert!(first.iter().any(|line| line.starts_with("entry UninstallString=powershell.exe ")), "{said}");
    fs::write(tools.program().join("uninstall.exe"), "the setup's").unwrap();
    let said = tools.run(&Guest { service: true, ..Guest::default() }, &FIRST);
    let did = did(&said);
    let uninstaller = tools.program().join("uninstall.exe");
    assert!(did.contains(&"entry DisplayName=Guesthouse Tools"), "{said}");
    assert!(did.contains(&"entry Publisher=RUXN LLC"), "{said}");
    let uninstall = format!("entry UninstallString=\"{}\" --uninstall", uninstaller.display());
    assert!(did.contains(&uninstall.as_str()), "{said}");
    let quiet = format!("entry QuietUninstallString=\"{}\" --uninstall --silent", uninstaller.display());
    assert!(did.contains(&quiet.as_str()), "{said}");
    assert!(did.contains(&"entry DisplayVersion=9.9.9"), "{said}");
    assert!(!did.iter().any(|line| line.contains("powershell.exe")), "{said}");
}

/// The order of builds the hosts tell later ones by (update-check's later_build), which the script
/// holds to as well.
#[test]
fn a_later_build_is_told_as_the_hosts_tell_it() {
    let Some(shell) = shell() else { return };
    let cases = [
        ("0.20.0", "0.19.2", true),
        ("0.10.0", "0.9.9", true),
        ("0.19.2", "0.19.2", false),
        ("0.19.1", "0.19.2", false),
        ("0.20.0-dev", "0.19.2", true),
        ("0.20.0", "0.20.0-dev", true),
        ("0.20.0-dev", "0.20.0", false),
        ("0.20.0-dev", "0.20.0-dev", false),
        ("0.20.0-rc.10", "0.20.0-rc.9", true),
        ("0.20.0-rc", "0.20.0-dev", true),
        ("0.20.0-rc.1", "0.20.0-rc", true),
        ("0.20.0-1", "0.20.0-rc", false),
        ("0.20.0+abc", "0.20.0+def", false),
        ("", "0.19.2", false),
        ("0.20", "0.19.2", false),
        ("0.20.0-", "0.19.2", false),
        ("0.20.0", "tools", false),
    ];
    let calls: String =
        cases.iter().map(|(build, than, _)| format!("Test-LaterBuild '{build}' '{than}'\n")).collect();
    let functions = crate::functions_from(&guest_script("guest-tools.ps1"), &["Test-LaterBuild"]);
    let said = run(shell, &format!("$ErrorActionPreference = 'Stop'\n{functions}{calls}"));
    assert_eq!(said.code, Some(0), "{said}");
    let told: Vec<bool> = said.lines().iter().map(|line| *line == "True").collect();
    let wanted: Vec<bool> = cases.iter().map(|(_, _, later)| *later).collect();
    assert_eq!(told, wanted, "{said}");
    for (build, than, later) in cases {
        assert_eq!(guesthouse_update_check::later_build(build, than), later, "{build} {than}");
    }
}

/// Tools of a later version than the host's, as the setup run by hand installs, are left as they are,
/// and the answer says which version they are.
#[test]
fn later_tools_are_left_as_they_are() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    let guest = Guest { entry_version: Some("0.21.0"), host_version: Some("0.20.0-dev"), ..Guest::default() };
    let said = tools.run(&guest, &FIRST);
    assert!(answer(&said).starts_with("tools newer 0.21.0 (agent "), "{said}");
    assert!(did(&said).is_empty(), "{said}");
    assert!(!tools.program().join("guesthouse-guest.exe").exists(), "{said}");
    // The same version, or an older one, is brought up to date as ever.
    for entry in ["0.20.0-dev", "0.19.2"] {
        let guest =
            Guest { entry_version: Some(entry), host_version: Some("0.20.0-dev"), ..Guest::default() };
        let said = tools.run(&guest, &FIRST);
        assert!(
            ["tools installed", "tools current"].iter().any(|start| answer(&said).starts_with(start)),
            "{entry}: {said}"
        );
    }
}

/// A program the setup installed signed stays where a start sends one of the same version that isn't,
/// and the service's copies are made from it. A later version replaces it, as does a signed one.
#[test]
fn a_signed_program_is_only_replaced_by_a_later_version_or_a_signed_one() {
    if shell().is_none() {
        return;
    }
    let tools = Tools::new();
    fs::create_dir_all(tools.program()).unwrap();
    let program = tools.program().join("guesthouse-guest.exe");
    fs::write(&program, "signed program").unwrap();
    let same = Guest { entry_version: Some("0.20.0"), host_version: Some("0.20.0"), ..Guest::default() };
    let said = tools.run(&same, &FIRST);
    assert!(answer(&said).starts_with("tools installed; kept the signed guesthouse-guest.exe"), "{said}");
    assert_eq!(fs::read_to_string(&program).unwrap(), "signed program");
    let copies = made(&tools, "guesthouse-agent");
    assert_eq!(fs::read_to_string(tools.program().join(&copies[0])).unwrap(), "signed program", "{copies:?}");
    // Another signed build of the same version takes its place.
    let mut files = FIRST;
    files[0].1 = "signed program 2";
    let service = Guest { service: true, ..same };
    tools.run(&service, &files);
    assert_eq!(fs::read_to_string(&program).unwrap(), "signed program 2");
    // A later version takes its place, signed or not.
    let later = Guest {
        entry_version: Some("0.20.0"),
        host_version: Some("0.20.1-dev"),
        service: true,
        ..Guest::default()
    };
    let said = tools.run(&later, &FIRST);
    assert!(!answer(&said).contains("kept the signed"), "{said}");
    assert_eq!(fs::read_to_string(&program).unwrap(), "program 1");
}
