// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;

#[test]
fn windows_install_waits_for_retirement_and_checks_the_new_instance() {
    let steps = [
        "$prior.Stop(0)",
        "while ($prior.State -eq 4 -or $prior.GetInstances(0).Count)",
        "throw 'Previous helper did not stop'",
        "[IO.File]::Replace($new, $dst, $old)",
        "Register-ScheduledTask",
        "$installed.Run($null)",
        "while ($installed.State -ne 4 -or !$installed.GetInstances(0).Count)",
        "throw 'Helper task did not start'",
        "throw 'Helper task exited during startup'",
        "[IO.File]::Replace($old, $dst, $new)",
        "'guesthouse: agent installed ok'",
    ];
    let mut tail = WIN_INSTALL_SCRIPT;
    for step in steps {
        tail = tail.split_once(step).unwrap_or_else(|| panic!("missing step {step}")).1;
    }
}

#[test]
fn windows_install_rejects_an_early_exit_before_discarding_the_backup() {
    let (_, start) = WIN_INSTALL_SCRIPT.split_once("$watch.Restart()").unwrap();
    let (monitor, rollback) = start.split_once("} catch {").unwrap();
    assert!(monitor.contains("$installed.State -ne 4 -or !$installed.GetInstances(0).Count"));
    assert!(monitor.contains("'guesthouse: agent failed startup-' + $installed.LastTaskResult"));
    assert!(monitor.contains("GetLastWriteTimeUtc($log) -ne $before"));
    assert!(monitor.contains(r"^\[.+\] agent starting$"));
    assert!(monitor.contains("$watch.Elapsed.TotalSeconds -lt 10"));
    let (restore, success) = rollback.split_once("finally { [IO.File]::Delete($new) }").unwrap();
    assert!(restore.contains("Replace($old, $dst, $new)") && restore.contains("Move($old, $dst)"));
    assert!(restore.contains("Start-ScheduledTask") && restore.contains("throw"));
    assert!(success.contains("[IO.File]::Delete($old)"));
}

#[test]
fn the_agents_folder_is_locked_before_anything_is_copied_into_it() {
    // Users may add files and folders to a new folder under ProgramData; SYSTEM runs this one's.
    let lock = WIN_INSTALL_SCRIPT.find("icacls.exe $dir /inheritance:r").expect("the folder is locked");
    assert!(lock > WIN_INSTALL_SCRIPT.find("New-Item -ItemType Directory").unwrap());
    assert!(lock < WIN_INSTALL_SCRIPT.find("Copy-Item").unwrap());
    for rule in ["'*S-1-5-18:(OI)(CI)F'", "'*S-1-5-32-544:(OI)(CI)F'", "'*S-1-5-32-545:(OI)(CI)RX'"] {
        assert!(WIN_INSTALL_SCRIPT.contains(rule), "{rule}");
        assert!(WIN_LOCK_FOLDER.contains(rule), "{rule}");
    }
    assert!(WIN_INSTALL_SCRIPT.contains(WIN_LOCK_FOLDER));
}

#[test]
fn lean_scripts_are_never_written_to_a_folder_someone_else_made() {
    // apply_lean writes a script and runs it as SYSTEM. The check comes before both.
    let lean = WIN_AGENT_SCRIPT
        .split("'apply_lean' {")
        .nth(1)
        .unwrap()
        .split("'set_scan_exclusions' {")
        .next()
        .unwrap();
    let check = lean.find("$leanOwner -notin @('S-1-5-18', 'S-1-5-32-544')").expect("the owner is checked");
    assert!(lean.contains("[IO.FileAttributes]::ReparsePoint"), "a link is refused too");
    assert!(check < lean.find("Set-Content -Path $dataFile").unwrap());
    assert!(check < lean.find("Set-Content -Path $ps").unwrap());
    assert!(check < lean.find("& powershell").unwrap());
}

#[test]
fn windows_logs_are_plain_strings_and_read_while_they_are_written() {
    let logs = WIN_AGENT_SCRIPT.split("'logs' {").nth(1).unwrap().split("'report' {").next().unwrap();
    assert!(logs.contains("[IO.File]::Open($p, 'Open', 'Read', 'ReadWrite')"));
    assert!(logs.contains("text = [string]$txt"));
    assert!(!logs.contains("Get-Content -Raw"));
}

#[test]
fn windows_agent_tries_both_bus_port_names_and_handles_idle_eof() {
    assert!(WIN_AGENT_SCRIPT.contains(r"$portName = '\\.\Global\com.ruxn.guesthouse.agent'"));
    assert!(WIN_AGENT_SCRIPT.contains(r"$busPortName = '\\.\GuesthouseAgent'"));
    assert!(WIN_AGENT_SCRIPT.contains(r"$legacyKosmPortName = '\\.\KosmAgent'"));
    assert!(
        WIN_AGENT_SCRIPT.contains("[GhVioPort]::OpenAny(@($portName, $busPortName, $legacyKosmPortName))")
    );
    let grants = WIN_AGENT_SCRIPT
        .split("void GrantSessionPorts()")
        .nth(1)
        .unwrap()
        .split("public static FileStream")
        .next()
        .unwrap();
    assert!(grants.contains(r#"new string[] { "clipboard", "apps", "vdec" }"#));
    assert!(grants.contains(r#"@"\\.\Global\com.ruxn.guesthouse." + name"#));
    assert!(grants.contains(r#""GuesthouseClipboard", "GuesthouseApps", "GuesthouseVdec""#));
    assert!(grants.contains(r#""KosmClipboard", "KosmApps", "KosmVdec""#));
    assert!(!grants.contains("GuesthouseAgent"));
    assert!(!grants.contains("KosmAgent"));
    let read_line = WIN_AGENT_SCRIPT
        .split("public static string ReadLine(")
        .nth(1)
        .unwrap()
        .split("public static void WriteLine(")
        .next()
        .unwrap();
    assert!(read_line.contains("pending.Clear();"));
    assert!(read_line.contains("Thread.Sleep(100);"));
    assert!(!read_line.contains("virtio-serial port closed"));
}

#[test]
fn windows_agent_trim_caches_exec_and_listening_ports_contract() {
    assert!(WIN_AGENT_SCRIPT.contains("$helperVersion = 6"));
    assert!(WIN_AGENT_SCRIPT.contains("'trim_caches' {"));
    assert!(WIN_AGENT_SCRIPT.contains("EmptyWorkingSet"));
    assert!(WIN_AGENT_SCRIPT.contains("NtSetSystemInformation"));
    assert!(WIN_AGENT_SCRIPT.contains("SeProfileSingleProcessPrivilege"));
    assert!(WIN_AGENT_SCRIPT.contains("SeIncreaseQuotaPrivilege"));
    assert!(WIN_AGENT_SCRIPT.contains("MemoryPurgeStandbyList"));
    assert!(WIN_AGENT_SCRIPT.contains("MemoryEmptyWorkingSets"));
    assert!(WIN_AGENT_SCRIPT.contains("[GhShareBridge]::StartBackground()"));
    assert!(WIN_AGENT_SCRIPT.contains(r"\\.\KosmShare"));
    assert!(WIN_AGENT_SCRIPT.contains("IPAddress.Loopback"));
    assert!(WIN_AGENT_SCRIPT.contains("'exec' {"));
    assert!(WIN_AGENT_SCRIPT.contains("[GhExec]::Run("));
    assert!(WIN_AGENT_SCRIPT.contains("'listening_ports' {"));
    assert!(WIN_AGENT_SCRIPT.contains("[GhExec]::ListeningTcpPorts()"));
}

#[test]
fn the_lock_script_asks_windows_for_the_sessions_and_changes_nothing() {
    // Its answers are the ones `power` reads, and a session with nobody in it is not locked.
    assert!(WIN_LOCK_SCRIPT.contains("{ 'guesthouse: locked' } else { 'guesthouse: not locked' }"));
    assert!(WIN_LOCK_SCRIPT.contains("Marshal.ReadInt16(data, 86) != 0"));
    assert!(WIN_LOCK_SCRIPT.contains("$flags -contains 0 -and $flags -notcontains 1"));
    // LogonUI is there as well while Windows shows which program holds a shutdown up.
    assert!(!WIN_LOCK_SCRIPT.contains("LogonUI"));
    for word in ["shutdown", "Stop-", "Set-", "Remove-", "logoff"] {
        assert!(!WIN_LOCK_SCRIPT.contains(word), "{word}");
    }
}

#[test]
fn the_network_script_only_reads_non_loopback_up_interfaces() {
    assert!(WIN_NETWORK_SCRIPT.contains("NetworkInterfaceType -eq 'Loopback'"));
    assert!(WIN_NETWORK_SCRIPT.contains("OperationalStatus -ne 'Up'"));
    assert!(WIN_NETWORK_SCRIPT.contains("guesthouse-net: $rate"));
    assert!(WIN_NETWORK_SCRIPT.contains("guesthouse-net: failed"));
    for word in ["shutdown", "Stop-", "Set-", "Remove-", "Disable-"] {
        assert!(!WIN_NETWORK_SCRIPT.contains(word), "{word}");
    }
}

#[test]
fn windows_desktop_drop_impersonates_active_user_with_known_folder_and_create_new() {
    assert!(!WIN_AGENT_SCRIPT.contains("Active-DesktopDir"));
    assert!(!WIN_AGENT_SCRIPT.contains(").GetOwner()"));
    assert!(!WIN_AGENT_SCRIPT.contains(r"C:\Users\Public\Desktop"));

    let drop_fn = WIN_AGENT_SCRIPT
        .split("public static string WriteDesktopDrop(")
        .nth(1)
        .unwrap()
        .split("public static int ActiveSession()")
        .next()
        .unwrap();
    assert!(drop_fn.contains("ActiveSession()"));
    assert!(drop_fn.contains("WTSQueryUserToken"));
    assert!(drop_fn.contains("SHGetKnownFolderPath(ref FOLDERID_Desktop, 0, token"));
    assert!(drop_fn.contains("WindowsIdentity.Impersonate(token)"));
    assert!(drop_fn.contains("FileMode.CreateNew"));
    assert!(drop_fn.contains("File.Delete(tempPath)"));
    // Staged file must be opened before impersonation so the user token writes only to Desktop.
    let open_src = drop_fn.find("new FileStream(tempPath, FileMode.Open").unwrap();
    let impersonate = drop_fn.find("WindowsIdentity.Impersonate(token)").unwrap();
    let create_dst = drop_fn.find("new FileStream(dstPath, FileMode.CreateNew").unwrap();
    assert!(open_src < impersonate && impersonate < create_dst);

    let drop_end =
        WIN_AGENT_SCRIPT.split("'drop_end' {").nth(1).unwrap().split("'set_remote_access' {").next().unwrap();
    assert!(drop_end.contains("[GhVioPort]::WriteDesktopDrop($d.temp, $d.name)"));
    assert!(!drop_end.contains("Move-Item"));
}
