//! guest/windows/serial-driver.ps1, with Windows' devices and pnputil stood in, and the driver's
//! folder in a scratch folder.

use crate::{Scratch, guest_script, quote, run, shell};
use std::fs;

/// Setup copies the driver from the install disc, which leaves its files read-only, and a start that
/// sends the driver again, as when its install failed, still puts the new files in their place.
#[test]
fn files_setup_left_read_only_are_replaced() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let folder = scratch.path("serial-driver");
    fs::create_dir_all(&folder).unwrap();
    for name in ["vioser.inf", "vioser.sys"] {
        let file = folder.join(name);
        fs::write(&file, "from the disc").unwrap();
        let mut permissions = fs::metadata(&file).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&file, permissions).unwrap();
    }
    let text = fs::read_to_string(guest_script("serial-driver.ps1")).unwrap();
    assert!(text.contains("'C:\\ProgramData\\Guesthouse\\serial-driver'"));
    let script = scratch.path("serial-driver.ps1");
    fs::write(
        &script,
        text.replace("C:\\ProgramData\\Guesthouse\\serial-driver", &folder.display().to_string()),
    )
    .unwrap();
    let said = run(
        shell,
        &format!(
            "function Get-PnpDevice {{
                [pscustomobject]@{{ InstanceId = 'PCI\\VEN_1AF4&DEV_1043&SUBSYS_11001AF4&REV_01\\3&0&E8'; Status = 'Error' }}
            }}
            function pnputil.exe {{ $global:LASTEXITCODE = 0; \"pnputil $args\" }}
            $new = {{ param($text) [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($text)) }}
            $driverFiles = @{{ 'vioser.inf' = (& $new 'new inf'); 'vioser.sys' = (& $new 'new sys') }}
            . {}
            foreach ($name in 'vioser.inf', 'vioser.sys') {{ [IO.File]::ReadAllText((Join-Path {} $name)) }}
            @(Get-ChildItem {} -Filter '*.new').Count",
            quote(&script),
            quote(&folder),
            quote(&folder),
        ),
    );
    assert_eq!(said.lines(), ["serial driver installed", "new inf", "new sys", "0"], "{said}");
}

/// A device counts as having the driver only when it is working and has a driver's service: one
/// whose driver pnputil took away comes back OK with no driver at all, and is sent it again.
#[test]
fn a_device_counts_as_driven_only_with_a_service() {
    let Some(shell) = shell() else { return };
    let script = quote(&guest_script("serial-driver.ps1"));
    for (status, service, says) in [
        ("OK", "VirtioSerial", "serial driver in"),
        ("OK", "", "needs the serial driver"),
        ("Error", "", "needs the serial driver"),
    ] {
        let said = run(
            shell,
            &format!(
                "function Get-PnpDevice {{
                    [pscustomobject]@{{ InstanceId = 'PCI\\VEN_1AF4&DEV_1003&SUBSYS_00031AF4&REV_00\\3&0&E8'; Status = '{status}'; Service = '{service}' }}
                }}
                . {script}"
            ),
        );
        assert_eq!(said.last(), says, "{said}");
    }
}
