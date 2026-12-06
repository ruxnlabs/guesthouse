//! The display driver's take-over script's choice of whose screen it may take: the VM's own, QEMU's
//! VGA or a display with no PCI adapter, and not a real GPU's, as when the guest's Windows is started
//! on the PC itself; and whether its display's device is up for it to wait for. Only those functions
//! are loaded, as the rest of the script changes this PC's displays.

use crate::{functions_from, run, shell};
use std::path::{Path, PathBuf};

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../drivers/windows-display/setup/take-over-display.ps1")
}

/// What `Is-Real-Gpu` says of each adapter's device ID, as EnumDisplayDevices gives it.
fn real(ids: &[&str]) -> Vec<String> {
    let Some(shell) = shell() else { return Vec::new() };
    let list = ids.iter().map(|id| format!("'{id}'")).collect::<Vec<_>>().join(", ");
    let said = run(
        shell,
        &format!(
            "$ErrorActionPreference = 'Stop'\n{}foreach ($id in {list}) {{ \"$(Is-Real-Gpu $id)\" }}",
            functions_from(&script(), &["Is-Real-Gpu"])
        ),
    );
    assert_eq!(said.code, Some(0), "{said}");
    said.lines().into_iter().map(str::to_owned).collect()
}

#[test]
fn the_vms_own_screens_can_be_taken() {
    if shell().is_none() {
        return;
    }
    let ids = [
        r"PCI\VEN_1234&DEV_1111&SUBSYS_11001AF4&REV_02",
        r"ROOT\DISPLAY\0000",
        r"VMBUS\{DA0A7802-E377-4AAC-8E77-0558EB1073F8}",
    ];
    assert_eq!(real(&ids), ["False"; 3]);
}

/// A card's own display, or Basic Display on a card with no driver, which has the card's ID.
#[test]
fn a_real_gpus_screen_is_left_alone() {
    if shell().is_none() {
        return;
    }
    let ids =
        [r"PCI\VEN_10DE&DEV_2704&SUBSYS_00000000&REV_A1", r"PCI\VEN_8086&DEV_A780&SUBSYS_00000000&REV_04"];
    assert_eq!(real(&ids), ["True"; 2]);
}

/// The take-over waits for its monitor only where our display's device is up: with the driver not
/// in, the device turned off, or one Windows couldn't start, it ends at once and says why.
#[test]
fn the_take_over_waits_only_for_a_device_that_is_up() {
    let Some(shell) = shell() else { return };
    let said = run(
        shell,
        &format!(
            "$ErrorActionPreference = 'Stop'
            $hardwareId = 'Root\\GuesthouseDisplay'
            {}
            function Get-CimInstance($ClassName, $Filter, $ErrorAction) {{
                [pscustomobject]@{{ HardwareID = @('PCI\\VEN_1234&DEV_1111'); ConfigManagerErrorCode = 0 }}
                if ($global:code -ge 0) {{ [pscustomobject]@{{ HardwareID = @('Root\\GuesthouseDisplay'); ConfigManagerErrorCode = $global:code }} }}
            }}
            foreach ($global:code in -1, 0, 22, 43) {{ Get-OurDevice }}",
            functions_from(&script(), &["Get-OurDevice"])
        ),
    );
    assert_eq!(said.code, Some(0), "{said}");
    assert_eq!(said.lines(), ["none", "up", "off", "problem 43"], "{said}");
}
