//! guest/windows/uninstall.ps1, with Windows' service, tasks, processes and firewall stood in, and
//! Guesthouse's folders and its Apps & features entry in a scratch folder.

use crate::{Scratch, guest_script, quote, run, shell};
use std::fs;

/// Everything of Guesthouse's goes, and nothing that isn't: the session helper's Run value, where the
/// service named its pipes, the helpers' keys and the helpers running in people's sessions, but not the Mac host's value; a task of someone else's, a process
/// that runs from elsewhere or only names a file in the folders, even after -File as another
/// script's argument, a firewall rule Guesthouse didn't
/// make, and what the Mac host keeps in the same folders, with its task and its running helper. The
/// uninstall runs from Guesthouse's folder too, and neither it nor what started it is stopped.
/// Guesthouse's display driver goes once its take-over is gone: its device, then its package, and a
/// restart Windows asks for is said last. The Mac host's graphics driver and the serial port's stay.
#[test]
fn guesthouses_part_goes_and_nothing_else() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let (program, data, old, key) =
        (scratch.path("pf/Guesthouse"), scratch.path("data"), scratch.path("gpupv"), scratch.path("key"));
    let session = scratch.path("session");
    for folder in [&program, &data, &old.join("cap"), &key, &session, &data.join("keys")] {
        fs::create_dir_all(folder).unwrap();
    }
    fs::write(program.join("agent.ps1"), "agent").unwrap();
    fs::write(data.join("token.txt"), "token").unwrap();
    fs::write(data.join("keys/files.key"), "key").unwrap();
    fs::write(session.join("Pipe"), "Guesthouse-0123").unwrap();
    fs::write(old.join("cap/setmode.txt"), "mode").unwrap();
    fs::write(program.join("guesthouse-clipboard.exe"), "the Mac's helper").unwrap();
    fs::write(data.join("guesthouse-start.ps1"), "the Mac's start task").unwrap();
    let inf = scratch.path("inf");
    fs::create_dir_all(&inf).unwrap();
    fs::write(inf.join("oem3.inf"), "[Version]\nCatalogFile=GuesthouseDisplay.cat\n").unwrap();
    fs::write(inf.join("oem4.inf"), "[Version]\nCatalogFile = ruxnwddm.cat\n").unwrap();
    fs::write(inf.join("oem5.inf"), "[Version]\nCatalogFile=vioser.cat\n").unwrap();
    // The admin check is Windows' own; the test runs as if it said yes.
    let text = fs::read_to_string(guest_script("uninstall.ps1")).unwrap().replace("\r\n", "\n");
    let check = "if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {";
    assert!(text.contains(check));
    let principal = "$principal = New-Object Security.Principal.WindowsPrincipal ([Security.Principal.WindowsIdentity]::GetCurrent())\n";
    assert!(text.contains(principal));
    let script = scratch.path("uninstall.ps1");
    fs::write(&script, text.replace(principal, "").replace(check, "if ($false) {")).unwrap();
    let said = run(
        shell,
        &format!(
            "$env:SystemRoot = {root}
            $global:did = [System.Collections.ArrayList]::new()
            function Note([string]$Text) {{ [void]$global:did.Add($Text) }}
            function Get-Service {{ [CmdletBinding()] param($Name) [pscustomobject]@{{ Name = $Name }} }}
            function Stop-Service {{ [CmdletBinding()] param($Name, [switch]$Force) Note \"stop service $Name\" }}
            function sc.exe {{ Note \"sc $args\" }}
            function Get-ScheduledTask {{
                [CmdletBinding()] param()
                $task = {{ param($Name, $Arguments) [pscustomobject]@{{ TaskName = $Name; TaskPath = '\\'; Actions = @([pscustomobject]@{{ Execute = 'powershell.exe'; Arguments = $Arguments }}) }} }}
                & $task 'gpupv-agent' '-File C:\\gpupv\\agent.ps1'
                & $task 'guesthouse-display' '-File C:\\gpupv\\idd\\take-over-display.ps1'
                & $task 'ghsetmode' ('-File ' + {old_in} + '\\setmode.ps1')
                & $task 'dualboot-guard' '-File C:\\ProgramData\\dualboot\\boot.ps1'
                & $task 'someone-elses' '-File C:\\Tools\\backup.ps1'
                & $task 'GuesthouseStart' ('-File \"' + {data_in} + '\\guesthouse-start.ps1\"')
            }}
            function Stop-ScheduledTask {{ [CmdletBinding()] param($TaskName, $TaskPath) }}
            function Unregister-ScheduledTask {{ [CmdletBinding()] param($TaskName, $TaskPath, [switch]$Confirm) Note \"unregister $TaskName\" }}
            function Get-CimInstance {{
                [CmdletBinding()] param($ClassName)
                [pscustomobject]@{{ ProcessId = 40; ParentProcessId = 500; CommandLine = 'powershell.exe -File \"' + {program_in} + '\\agent.ps1\"' }}
                [pscustomobject]@{{ ProcessId = 41; ParentProcessId = 1; CommandLine = 'notepad.exe C:\\notes.txt' }}
                [pscustomobject]@{{ ProcessId = 43; ParentProcessId = 1; CommandLine = 'notepad.exe ' + {data_in} + '\\handover.log' }}
                [pscustomobject]@{{ ProcessId = 46; ParentProcessId = 1; CommandLine = 'powershell.exe -File C:\\Tools\\copy.ps1 -File \"' + {program_in} + '\\agent.ps1\"' }}
                [pscustomobject]@{{ ProcessId = 44; ParentProcessId = 1; ExecutablePath = {program_in} + '\\guesthouse-clipboard.exe' }}
                [pscustomobject]@{{ ProcessId = 45; ParentProcessId = 1; ExecutablePath = {program_in} + '\\app-windows.exe' }}
                [pscustomobject]@{{ ProcessId = 47; ParentProcessId = 9; ExecutablePath = {program_in} + '\\guesthouse-session-0123456789ab.exe' }}
                [pscustomobject]@{{ ProcessId = 42; ParentProcessId = 1; CommandLine = $null }}
                [pscustomobject]@{{ ProcessId = $PID; ParentProcessId = 39; CommandLine = 'powershell.exe -File \"' + {program_in} + '\\uninstall.ps1\" -Quiet' }}
                [pscustomobject]@{{ ProcessId = 39; ParentProcessId = 1; CommandLine = 'cmd.exe /c powershell.exe -File \"' + {program_in} + '\\uninstall.ps1\" -Quiet' }}
            }}
            function Stop-Process {{ [CmdletBinding()] param($Id, [switch]$Force) Note \"end process $Id\" }}
            function Get-NetFirewallRule {{ [CmdletBinding()] param($DisplayName) if ($DisplayName -ne 'gpupv-files') {{ 'rule' }} }}
            function Remove-NetFirewallRule {{ [CmdletBinding()] param($DisplayName) Note \"remove rule $DisplayName\" }}
            function Get-ItemProperty {{
                [CmdletBinding()] param($LiteralPath, $Name)
                if ($LiteralPath -eq 'run key' -and $Name -in 'GuesthouseSession', 'GuesthouseClipboard') {{ [pscustomobject]@{{ $Name = 'a program' }} }}
            }}
            function Remove-ItemProperty {{ [CmdletBinding()] param($LiteralPath, $Name, [switch]$Force) Note \"remove value $Name\" }}
            function Get-PnpDevice {{
                [CmdletBinding()] param($Class)
                [pscustomobject]@{{ InstanceId = 'ROOT\\DISPLAY\\0000' }}
                [pscustomobject]@{{ InstanceId = 'ROOT\\DISPLAY\\0001' }}
            }}
            function Get-PnpDeviceProperty {{
                [CmdletBinding()] param($InstanceId, $KeyName)
                [pscustomobject]@{{ Data = $(if ($InstanceId -like '*0000') {{ @('Root\\GuesthouseDisplay') }} else {{ @('Root\\RuxnWddm') }}) }}
            }}
            function pnputil {{ Note \"pnputil $args\"; $global:LASTEXITCODE = $(if ($args[0] -eq '/delete-driver') {{ 3010 }} else {{ 0 }}) }}
            & {script} -Quiet -Program {program} -Data {data}, {old} -UninstallKey {key} -RunKey 'run key' -SessionKey {session} -InfFolder {inf}
            $global:did | ForEach-Object {{ \"did: $_\" }}",
            root = quote(&scratch.path("")),
            old_in = quote(&old),
            program_in = quote(&program),
            data_in = quote(&data),
            script = quote(&script),
            program = quote(&program),
            data = quote(&data),
            old = quote(&old),
            key = quote(&key),
            session = quote(&session),
            inf = quote(&inf),
        ),
    );
    let lines = said.lines();
    let did: Vec<_> = lines.iter().filter_map(|line| line.strip_prefix("did: ")).collect();
    assert_eq!(
        did,
        [
            "stop service GuesthouseAgent",
            "sc delete GuesthouseAgent",
            "stop service GuesthouseAgentTrial",
            "sc delete GuesthouseAgentTrial",
            "remove value GuesthouseSession",
            "unregister gpupv-agent",
            "unregister guesthouse-display",
            "unregister ghsetmode",
            "end process 40",
            "end process 45",
            "end process 47",
            "pnputil /remove-device ROOT\\DISPLAY\\0000",
            "pnputil /delete-driver oem3.inf /uninstall /force",
            "remove rule gpupv-agent",
            "remove rule gpupv-app-windows",
        ],
        "{said}"
    );
    for folder in [&old, &key, &session] {
        assert!(!folder.exists(), "{} is still there: {said}", folder.display());
    }
    for (folder, left) in [(&program, "guesthouse-clipboard.exe"), (&data, "guesthouse-start.ps1")] {
        let names: Vec<_> = fs::read_dir(folder).unwrap().flatten().map(|entry| entry.file_name()).collect();
        assert_eq!(names, [left], "{said}");
    }
    assert!(lines.contains(&"Guesthouse guest tools are uninstalled"), "{said}");
    assert!(lines.contains(&"removed the display device ROOT\\DISPLAY\\0000"), "{said}");
    assert!(lines.contains(&"removed the display driver (oem3.inf)"), "{said}");
    let restart = "Windows has to restart to finish taking the display driver out";
    assert_eq!(lines.iter().rfind(|line| !line.starts_with("did: ")), Some(&restart), "{said}");
    // Guesthouse Tools' uninstaller knows the line it exits for a restart with.
    let setup = fs::read_to_string(guest_script("../windows-tools/setup.ps1")).unwrap();
    assert!(setup.contains(&format!("$restartLine = '{restart}'")));
}
