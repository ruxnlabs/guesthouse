//! guest/windows/virtio-serial.ps1, with Windows' devices and pnputil stood in, and the driver's folder in a
//! scratch folder.

use crate::{Scratch, guest_script, quote, run, shell};
use std::fs;

const FOLDER: &str = r"C:\ProgramData\Guesthouse\virtio-drivers";

/// The script's last line for a controller that says `status` and `service`, and that has the driver from
/// `pnputil` on if `takes_it`. `first` goes before the script.
fn says(scratch: &Scratch, first: &str, [status, service]: [&str; 2], takes_it: bool) -> String {
    let text = fs::read_to_string(guest_script("virtio-serial.ps1")).unwrap();
    assert!(text.contains(FOLDER));
    let script = scratch.path("virtio-serial.ps1");
    fs::write(&script, text.replace(FOLDER, &scratch.path("drivers").display().to_string())).unwrap();
    let after =
        if takes_it { "$global:device.Status = 'OK'; $global:device.Service = 'VirtioSerial'" } else { "" };
    let done = run(
        shell().unwrap(),
        &format!(
            "$global:device = [pscustomobject]@{{ InstanceId = 'PCI\\VEN_1AF4&DEV_1043&SUBSYS_00431AF4&REV_01\\3&0&E8'
                Status = '{status}'; Service = '{service}' }}
            $global:other = [pscustomobject]@{{ InstanceId = 'PCI\\VEN_1AF4&DEV_1042&SUBSYS_00421AF4&REV_01\\3&0&10'
                Status = 'OK'; Service = 'viostor' }}
            function Get-PnpDevice {{ $global:other; $global:device }}
            function Start-Sleep {{ }}
            function pnputil.exe {{ $global:LASTEXITCODE = 259; \"pnputil $args\"; {after} }}
            {first}
            . {}",
            quote(&script)
        ),
    );
    done.last().trim().to_owned()
}

/// Another virtio device's driver is no sign of this one's, and a device whose driver was taken away says OK
/// with no service.
#[test]
fn only_the_controller_with_a_service_has_the_driver() {
    if shell().is_none() {
        return;
    }
    let scratch = Scratch::new();
    for (state, answer) in [
        (["OK", "VirtioSerial"], "serial up"),
        (["OK", ""], "needs the serial driver"),
        (["Error", ""], "needs the serial driver"),
    ] {
        assert_eq!(says(&scratch, "", state, false), answer);
    }
    let none = "$global:device = $global:other";
    assert_eq!(says(&scratch, none, ["Error", ""], false), "no serial controller");
}

/// On QEMU the plugins have a controller of their own, at 0x1c, and the agent's is at 0x1d. The driver can fail
/// on one of them alone.
#[test]
fn a_plugins_controller_says_nothing_about_the_agents() {
    if shell().is_none() {
        return;
    }
    let scratch = Scratch::new();
    let beside = |plugins: &str, place: &str| {
        format!(
            "$global:other = [pscustomobject]@{{ InstanceId = 'PCI\\VEN_1AF4&DEV_1043&SUBSYS_00431AF4&REV_01\\3&0&E0'
                {plugins} }}
            function Get-PnpDeviceProperty {{
                [CmdletBinding()] param([string]$InstanceId, [string]$KeyName)
                if ($KeyName -ne 'DEVPKEY_Device_LocationPaths') {{ throw $KeyName }}
                $slot = if ($InstanceId -like '*&E8') {{ '{place}' }} else {{ '1C00' }}
                [pscustomobject]@{{ Data = @(\"PCIROOT(0)#PCI($slot)\", \"ACPI(_SB_)#ACPI(PCI0)#PCI($slot)\") }}
            }}"
        )
    };
    let [good, bad] =
        ["Status = 'OK'; Service = 'VirtioSerial'", "Status = 'Error'; Service = 'VirtioSerial'"];
    let [up, down] = [["OK", "VirtioSerial"], ["Error", "VirtioSerial"]];
    for (plugins, agents, place, answer) in [
        (good, down, "1D00", "needs the serial driver"),
        (bad, up, "1D00", "serial up"),
        (good, up, "1D00", "serial up"),
        // Nobody knows which is the agent's there.
        (bad, up, "0800", "needs the serial driver"),
        (good, up, "0800", "serial up"),
    ] {
        assert_eq!(
            says(&scratch, &beside(plugins, place), agents, false),
            answer,
            "{plugins} {agents:?} {place}"
        );
    }
}

/// It goes by the controller, whatever pnputil's exit code is, and keeps the files.
#[test]
fn the_driver_is_in_once_the_controller_has_it() {
    if shell().is_none() {
        return;
    }
    let scratch = Scratch::new();
    let files =
        "$driverFiles = @{ 'vioser.inf' = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes('inf')) }";
    let refused = says(&scratch, files, ["Error", ""], false);
    assert!(
        refused.starts_with("FAILED virtio serial: Windows did not put it on the controller"),
        "{refused}"
    );
    assert!(refused.contains("/add-driver"), "{refused}");
    assert_eq!(says(&scratch, files, ["Error", ""], true), "serial up");
    assert_eq!(fs::read_to_string(scratch.path("drivers").join("vioser.inf")).unwrap(), "inf");
}
