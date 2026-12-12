//! The install disc's scripts: setup.ps1, which Windows setup runs and which runs Guesthouse Tools'
//! setup, and check.ps1, which the host runs once the install is done. A setup that failed is what the
//! check says first.

use crate::{Scratch, guest_script, quote, run, shell};

/// Both parse, in the shell the guest runs them with.
#[test]
fn its_scripts_parse() {
    let Some(shell) = shell() else { return };
    for name in ["setup.ps1", "check.ps1"] {
        let command = format!(
            "$errors = $null; [void][System.Management.Automation.Language.Parser]::ParseFile({}, [ref]$null, [ref]$errors); \
             if ($errors.Count -gt 0) {{ $errors | ForEach-Object {{ $_.Message }}; exit 1 }}; 'parsed'",
            quote(&guest_script(name))
        );
        let said = run(shell, &command);
        assert_eq!(said.last(), "parsed", "{name}: {said}");
    }
}

/// check.ps1's lines about Guesthouse Tools' setup, reading what setup.ps1 wrote from `result`.
fn tools_check(result: &std::path::Path) -> String {
    let check = std::fs::read_to_string(guest_script("check.ps1")).unwrap();
    let start = check.find("$missing = @()").unwrap();
    let end = check.find("$store = ").unwrap();
    let lines = check[start..end].replace(r"'C:\ProgramData\Guesthouse\tools-setup.txt'", &quote(result));
    assert!(lines.contains(&quote(result)), "check.ps1 reads tools-setup.txt");
    format!("{lines}\n\"missing: $($missing -join '|')\"")
}

/// What setup.ps1 writes of the setup is in check.ps1's answer when it failed or isn't there, and
/// nothing is when it was done.
#[test]
fn the_check_says_a_failed_tools_setup() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let result = scratch.path("tools-setup.txt");
    let check = |written: Option<&str>| {
        if let Some(text) = written {
            std::fs::write(&result, text).unwrap();
        }
        let said = run(shell, &tools_check(&result));
        assert_eq!(said.code, Some(0), "{said}");
        said.last().to_owned()
    };
    assert_eq!(check(None), "missing: Guesthouse Tools' setup: setup.ps1 said nothing of it");
    assert_eq!(
        check(Some("FAILED: Guesthouse Tools' setup: it ended with 1, and tools-setup.log says why\r\n")),
        "missing: Guesthouse Tools' setup: it ended with 1, and tools-setup.log says why"
    );
    assert_eq!(check(Some("Guesthouse Tools' setup: done\r\n")), "missing:");
    // setup.ps1 writes those same lines.
    let setup = std::fs::read_to_string(guest_script("setup.ps1")).unwrap();
    assert!(setup.contains("\"FAILED: Guesthouse Tools' setup: $toolsFailure\""));
    assert!(setup.contains("\"Guesthouse Tools' setup: done\""));
    assert!(setup.contains("it ended with $($run.ExitCode), and tools-setup.log says why"));
}
