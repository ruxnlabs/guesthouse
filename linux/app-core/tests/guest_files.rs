//! The repo's own guest folder: everything the app sends is there, and nothing that must not be.

#![cfg(target_os = "linux")]

use guesthouse_app_core::app_windows::source::{SOURCE_PARTS, read_source};
use std::fs;
use std::path::PathBuf;

const SENT_TO_THE_GUEST: [&str; 52] = [
    "SetupComplete.cmd",
    "agent-service.cs",
    "agent.ps1",
    "amd-media-foundation.ps1",
    "app-windows-start.ps1",
    "app-windows.ps1",
    "api-check.ps1",
    "autounattend.xml",
    "check.ps1",
    "clipboard-ask.ps1",
    "clipboard-start.ps1",
    "clipboard.ps1",
    "console.ps1",
    "display-remove.ps1",
    "display-name.ps1",
    "display.ps1",
    "files-start.ps1",
    "files.ps1",
    "finish.ps1",
    "guest-rights.ps1",
    "guest-tools.ps1",
    "handover.ps1",
    "helper-link.ps1",
    "helper-proof.cs",
    "helper-stop.ps1",
    "idle-input.ps1",
    "idle.ps1",
    "lean-check.ps1",
    "lean-start.ps1",
    "lean.ps1",
    "logon-secret.ps1",
    "nv-files.ps1",
    "nv-media-foundation.ps1",
    "nv-profiles.ps1",
    "nv-store.ps1",
    "nvme-ready.ps1",
    "scan-exclusions.ps1",
    "serial-driver.ps1",
    "serial-controller.cs",
    "session-broker.cs",
    "session-helper.cs",
    "session-pipes.cs",
    "session-windows.cs",
    "session.ps1",
    "setmode.ps1",
    "setup.ps1",
    "share-start.ps1",
    "uninstall.ps1",
    "window-size-ask.ps1",
    "window-size-start.ps1",
    "window-size.ps1",
    "window-speed.ps1",
];

fn guest_file(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guest/windows").join(name)
}

/// The app windows helper's source as the guest compiles it: its parts, joined as the app joins them.
fn app_windows_source() -> String {
    read_source(&guest_file("")).unwrap()
}

/// The token is for SYSTEM and administrators alone, and nothing in a user's session reads it: each
/// helper there is started by the session's helper and reads the key its start writes it, which the
/// guest makes anew for each start, so no script has it written in. Callers and helpers show each
/// other they have it, and never send it (helper-link.ps1).
#[test]
fn no_helper_in_the_users_session_is_given_the_token() {
    for helper in ["clipboard", "files", "app-windows", "window-size"] {
        let start = fs::read_to_string(guest_file(&format!("{helper}-start.ps1"))).unwrap();
        assert!(!start.contains("icacls") && !start.contains("token"), "{helper}-start.ps1: {start}");
        let started = format!("Start-ViewerHelper -Name {helper} -Port ");
        assert!(start.contains(&started), "{helper}-start.ps1: {start}");
        let text = fs::read_to_string(guest_file(&format!("{helper}.ps1"))).unwrap();
        assert!(!text.contains("token.txt"), "{helper}.ps1");
        assert!(text.contains("\"$([Console]::In.ReadLine())\".Trim()"), "{helper}.ps1 reads its key");
        assert!(text.contains(".Length -lt 32) { exit 1 }"), "{helper}.ps1 listens with no empty key");
    }
    for ask in ["clipboard-ask.ps1", "window-size-ask.ps1"] {
        let text = fs::read_to_string(guest_file(ask)).unwrap();
        assert!(text.contains("$helper = Connect-ViewerHelper 87"), "{ask}");
        assert!(!text.contains("token.txt") && !text.contains("WriteLine($key"), "{ask}");
    }
    for helper in ["clipboard.ps1", "window-size.ps1"] {
        let text = fs::read_to_string(guest_file(helper)).unwrap();
        assert!(text.contains("if (Confirm-HelperCaller $link $key) {"), "{helper}");
    }
    let session = fs::read_to_string(guest_file("session.ps1")).unwrap();
    assert!(session.contains("[Security.Cryptography.RandomNumberGenerator]::Create()"));
    assert!(session.contains(
        "$run = ConvertFrom-SessionAnswer (Start-SessionScript -Name $Name -File $file -Text $key -Sta:$Sta -Within $within)"
    ));
    for name in SENT_TO_THE_GUEST {
        let text = fs::read(guest_file(name)).unwrap();
        assert!(
            !String::from_utf8_lossy(&text).contains("token.txt /grant"),
            "{name} lets someone read the token"
        );
    }
    let rights = fs::read_to_string(guest_file("guest-rights.ps1")).unwrap();
    assert!(
        rights.contains("$token = Join-Path $Folder 'token.txt'")
            && rights.contains("Set-TokenRules $token $ownerSid")
    );
}

#[test]
fn everything_the_app_sends_is_in_the_repo() {
    for name in SENT_TO_THE_GUEST.into_iter().chain(SOURCE_PARTS) {
        assert!(guest_file(name).is_file(), "{name} is missing");
    }
}

/// The registry entries are Windows' own to share with other programs, so the script may only ever
/// touch the ones under its own name, and never names a folder the user didn't make or install into.
#[test]
fn the_window_speed_script_removes_only_its_own_entries() {
    let script = fs::read_to_string(guest_file("window-speed.ps1")).unwrap();
    assert!(script.contains("$ours = 'guesthouse-window-speed-'"));
    let removals: Vec<&str> = script.lines().filter(|line| line.contains("Remove-Item")).collect();
    assert_eq!(removals.len(), 2, "{removals:?}");
    assert!(removals[0].trim_start().starts_with("Our-Entries $key |"), "{}", removals[0]);
    assert!(removals[1].contains("SubKeyCount -eq 0") && removals[1].contains("ValueCount -eq 0"));
    assert!(script.contains("$_.FullName -ne $windows"), "Windows' own folder gets no entry");
    assert!(script.contains("WOW6432Node"), "a 32-bit program reads its own copy of the key");
}

/// Which transforms NVIDIA's driver has for a card, what they're called and which files they're in
/// is the driver's to say, and the user brings the driver. The script holds none of that: it reads
/// the INF in the guest, for the card the host names, and writes only through the one function that
/// takes an entry read from it.
#[test]
fn the_transforms_script_registers_only_what_the_drivers_inf_asks_for() {
    let script = fs::read_to_string(guest_file("nv-media-foundation.ps1")).unwrap();
    let code: Vec<&str> = script.lines().filter(|line| !line.trim_start().starts_with('#')).collect();
    let id = regex::Regex::new("[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}").unwrap();
    for line in &code {
        assert!(!id.is_match(line), "a transform's ID is in the script: {line}");
        assert!(!line.to_lowercase().contains(".dll"), "a driver file is named in the script: {line}");
    }
    assert!(script.contains("[IO.File]::ReadAllLines($inf,"));
    assert!(script.trim_end().ends_with("\nRegister-Transforms $store $card"));
    assert!(!script.contains("$card ="), "the card is the host's to name");
    let writes: Vec<&&str> = code.iter().filter(|line| line.contains(".SetValue(")).collect();
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert!(writes.iter().all(|line| line.contains("$key.SetValue($entry.Name, ")), "{writes:?}");
    assert_eq!(script.matches("Write-Entry $entry").count(), 1, "only an entry from the INF is written");
    for removal in ["Remove-Item", "DeleteSubKey", "DeleteValue"] {
        assert!(!script.contains(removal), "nothing in the registry is removed: {removal}");
    }
}

/// The switch for hardware transforms is Windows' own, and every maker's transforms go by it, so one
/// that someone set otherwise has to last through every start. A transform's own entries follow the
/// INF, as that is how a changed driver's are taken.
#[test]
fn the_transforms_script_leaves_the_switch_as_someone_set_it() {
    let script = fs::read_to_string(guest_file("nv-media-foundation.ps1")).unwrap();
    let left = "if ($has -eq 'other' -and $entry.Key -match $switchKey) {";
    let (before, after) = script.split_once(left).expect("a switch value with other data is left");
    assert!(!before.contains("Write-Entry $entry"), "it is left before anything is written");
    assert!(after.trim_start().starts_with("$left++"), "and counted, so the start says so");
    assert!(script.contains("if (-not ($written -or $failed -or $left)) { return \"kept $all in "));
}

#[test]
fn the_amd_transforms_script_holds_no_ids_deletes_nothing_and_leaves_the_switch_alone() {
    let script = fs::read_to_string(guest_file("amd-media-foundation.ps1")).unwrap();
    let code: Vec<&str> = script.lines().filter(|line| !line.trim_start().starts_with('#')).collect();
    let id = regex::Regex::new("[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}").unwrap();
    for line in &code {
        assert!(!id.is_match(line), "a transform's ID is in the script: {line}");
        assert!(!line.to_lowercase().contains(".dll"), "a driver file is named in the script: {line}");
    }
    for removal in ["Remove-Item", "DeleteSubKey", "DeleteValue"] {
        assert!(!script.contains(removal), "nothing in the registry is removed: {removal}");
    }
    let left = "if ($has -eq 'other' -and $entry.key -match $switchKey) {";
    let (before, after) = script.split_once(left).expect("a switch value with other data is left");
    assert!(!before.contains("Write-Entry $entry"), "it is left before anything is written");
    assert!(after.trim_start().starts_with("$left++"), "and counted, so the start says so");
    assert!(script.contains("if (-not ($written -or $failed -or $left)) { \"kept $all in "));
}

/// The helper for dragged files listens on the guest's network, so both the firewall rule and the
/// helper itself have to keep it to this PC's end of QEMU's private link.
#[test]
fn the_files_helper_only_answers_the_host() {
    let start = fs::read_to_string(guest_file("files-start.ps1")).unwrap();
    let rules: Vec<&str> = start.lines().filter(|line| line.contains("New-NetFirewallRule")).collect();
    assert_eq!(rules.len(), 1, "{rules:?}");
    assert!(rules[0].contains("-LocalPort 8767 -RemoteAddress 10.0.2.2"), "{}", rules[0]);
    let helper = fs::read_to_string(guest_file("files.ps1")).unwrap();
    assert!(helper.contains("const string HostAddress = \"10.0.2.2\";"));
    assert!(helper.contains("RemoteEndPoint).Address.ToString() != HostAddress) return;"));
    assert!(helper.contains(
        "if (HelperProof.Answer(stream, key, delegate { return Wire.ReadLine(stream); }) == null) return;"
    ));
}

/// The helper for app windows listens on the guest's network too, so the firewall rule and the helper
/// keep it to the host's end of QEMU's private link, and only a caller that shows it has the key gets
/// in. Nothing else gets in, not a program on the guest itself. A caller that is not the host is closed
/// before it is read from, and only a few that have not shown their key wait at once.
#[test]
fn the_app_windows_helper_only_answers_the_host() {
    let start = fs::read_to_string(guest_file("app-windows-start.ps1")).unwrap();
    let rules: Vec<&str> = start.lines().filter(|line| line.contains("New-NetFirewallRule")).collect();
    assert_eq!(rules.len(), 1, "{rules:?}");
    assert!(rules[0].contains("-LocalPort 8769 -RemoteAddress 10.0.2.2"), "{}", rules[0]);
    let helper = app_windows_source();
    assert!(helper.contains("const string HostAddress = \"10.0.2.2\";"));
    assert!(helper.contains("if (from.ToString() != HostAddress) return;"));
    assert!(!helper.contains("IsLoopback"), "a program in the guest is not let in");
    assert!(
        helper.contains("ReadLine(stream, ProofMaxBytes, ProofWaitMs)"),
        "the proof's line has one deadline"
    );
    assert!(helper.contains("> UnauthenticatedMax"), "connections that have not shown the key are capped");
    assert!(helper.contains("string[] more = HelperProof.Answer(stream, key, "));
    let runner = fs::read_to_string(guest_file("app-windows.ps1")).unwrap();
    assert!(runner.contains("[Guesthouse.AppWindows]::Run($key)"));
}

/// A helper is started under its name by the helper of the user's session, which ends it by that name
/// in whichever session it runs, PowerShell and all, so nothing is left holding the helper's port. A
/// helper that can't listen ends, as the next one couldn't either, and a loop that went on would keep a
/// core busy.
#[test]
fn a_stopped_helper_leaves_no_powershell_and_one_that_cannot_listen_leaves() {
    let stop = fs::read_to_string(guest_file("helper-stop.ps1")).unwrap();
    assert!(stop.contains("Stop-ViewerHelper $helperName 2000 $helperDeadline"), "{stop}");
    assert!(stop.contains("Stop-ViewerHelper $helperName 0 $helperDeadline"), "{stop}");
    for helper in ["clipboard.ps1", "window-size.ps1"] {
        let text = fs::read_to_string(guest_file(helper)).unwrap();
        assert!(text.contains("try { $listener.Start() } catch { exit 1 }"), "{helper}");
        assert!(text.contains("try { $client = $listener.AcceptTcpClient() } catch { exit 1 }"), "{helper}");
    }
    let windows = app_windows_source();
    assert!(windows.contains("try { listener.Start(); } catch { Environment.Exit(1); }"));
    assert!(
        windows
            .contains("try { client = listener.AcceptTcpClient(); } catch { Environment.Exit(1); return; }")
    );
    // It writes nothing in the guest's folder, which is SYSTEM's and the administrators'.
    for write in ["File.WriteAllText", "File.AppendAllText", "File.Create(", "StreamWriter(Dir"] {
        assert!(!windows.contains(write), "{write}");
    }
    for name in ["clipboard", "files", "window-size", "app-windows"] {
        let start = fs::read_to_string(guest_file(&format!("{name}-start.ps1"))).unwrap();
        assert!(
            start.contains(&format!("Start-ViewerHelper -Name {name} ")),
            "the stop finds it by this: {name}"
        );
    }
}

/// A finished install runs the agent from its service, or from the task setup falls back to.
#[test]
fn the_install_check_looks_for_the_agents_service() {
    let check = fs::read_to_string(guest_file("check.ps1")).unwrap();
    assert!(check.contains(
        "(Get-Service -Name 'GuesthouseAgent' -ea 0).StartType -ne 'Automatic' -and -not (Get-ScheduledTask gpupv-agent -ea 0)"
    ));
    let setup = fs::read_to_string(guest_file("setup.ps1")).unwrap();
    assert!(setup.contains("Register-ScheduledTask -TaskName 'gpupv-agent'"), "the fallback");
}

#[test]
fn the_answer_file_holds_no_password() {
    let answers = fs::read_to_string(guest_file("autounattend.xml")).unwrap();
    assert_eq!(answers.matches("<Value>@PASSWORD@</Value>").count(), 2);
    assert_eq!(answers.matches("<PlainText>true</PlainText>").count(), 2);
}

#[test]
fn the_account_is_named_by_the_host_everywhere_the_scripts_need_it() {
    let answers = fs::read_to_string(guest_file("autounattend.xml")).unwrap();
    assert_eq!(answers.matches("@USER@").count(), 4, "full name, name, display name and the sign-in");
    assert!(!answers.contains(">gpupv<"), "the default name belongs to the app, not the template");
    for name in ["finish.ps1", "check.ps1"] {
        let script = fs::read_to_string(guest_file(name)).unwrap();
        assert!(script.contains("$user = '@USER@'"), "{name} takes the name from the host");
        assert!(!script.contains("gpupv$"), "{name} still matches the default name by hand");
    }
}

/// The tasks the guest runs at each sign-in run for whoever signs in, as the users' group: the
/// install's account may be gone, or never be the one used. guest-rights.ps1 moves older guests' too.
/// The console's work runs from the helper Windows starts in every session, not from tasks for one
/// account or group, and writes nothing a user may change: what it says goes back to the helper, and
/// the agent's service keeps it.
#[test]
fn the_consoles_work_is_the_session_helpers() {
    let take_over = guest_file("../drivers/windows-display/setup/install-take-over.ps1");
    for path in [guest_file("finish.ps1"), take_over.clone()] {
        let script = fs::read_to_string(&path).unwrap();
        assert!(!script.contains("Register-ScheduledTask"), "{} makes a task", path.display());
    }
    let install = fs::read_to_string(take_over).unwrap();
    assert!(install.contains("take-over.txt"), "the take-over's size is kept for console.ps1");
    let console = fs::read_to_string(guest_file("console.ps1")).unwrap();
    assert!(console.contains("take-over.txt") && console.contains("setmode.ps1"), "{console}");
    let rights = fs::read_to_string(guest_file("guest-rights.ps1")).unwrap();
    assert!(!rights.contains("@USER@"), "the rights name no account");
    for gone in ["Grant-SessionFile", "Set-LogonTaskForEveryone", "S-1-5-4"] {
        assert!(!rights.contains(gone), "the rights still have {gone}");
    }
    let shown =
        fs::read_to_string(guest_file("../drivers/windows-display/setup/take-over-display.ps1")).unwrap();
    assert!(!shown.contains("$Log") && !shown.contains("Out-File"), "the take-over writes no file");
    let report = fs::read_to_string(guest_file("report.ps1")).unwrap();
    assert!(report.contains("'console.log' = 'C:\\ProgramData\\Guesthouse\\cap\\console.log'"));
}

/// Windows names its groups in its own language, so a script that asks for one by its English
/// name works on an English Windows only.
#[test]
fn no_script_finds_a_group_by_its_english_name() {
    for name in SENT_TO_THE_GUEST.iter().filter(|name| name.ends_with(".ps1")) {
        let script = fs::read_to_string(guest_file(name)).unwrap();
        for line in script.lines().filter(|line| !line.trim_start().starts_with('#')) {
            assert!(!line.contains("Administrators"), "{name} names the Administrators group: {line}");
        }
    }
    let check = fs::read_to_string(guest_file("check.ps1")).unwrap();
    assert!(check.contains("-SID $administrators"), "the check finds the group by its number");
    assert!(check.contains("$administrators = 'S-1-5-32-544'"));
}

/// Windows is installed without a licence, and the only keys the answer file can carry are Microsoft's
/// KMS client keys, which pick an edition and activate nothing. The template itself carries none: the
/// edition and its key are filled in from the disc the machine installs from.
#[test]
fn the_only_keys_are_the_published_ones_that_activate_nothing() {
    let answers = fs::read_to_string(guest_file("autounattend.xml")).unwrap();
    assert!(!answers.contains("<ProductKey>"), "the template picks its key when it is filled");
    assert!(answers.contains("<Value>@EDITION@</Value>"));
    assert!(answers.contains("@PRODUCT_KEY@"));
    let keys: Vec<&str> = guesthouse_app_core::iso::WINDOWS_EDITIONS.iter().map(|(_, key)| *key).collect();
    assert_eq!(
        keys,
        ["W269N-WFGWX-YVC9B-4J6C9-T83GX", "KBN8V-HFGQ4-MGXVD-347P6-PDQGT"],
        "adding another key is a decision, and one that would activate Windows is not one this makes"
    );
}

#[test]
fn only_the_host_reaches_the_agent() {
    let setup = fs::read_to_string(guest_file("setup.ps1")).unwrap();
    assert!(setup.contains("-RemoteAddress 10.0.2.2"));
    let agent = fs::read_to_string(guest_file("agent.ps1")).unwrap();
    assert!(agent.contains("[string]$HostAddress = '10.0.2.2'"));
    assert!(agent.contains("RemoteEndPoint"));
    assert!(agent.contains("$lineMilliseconds = 10000"));
}

/// The agent opens the port by the name the host gives it.
#[test]
fn the_agent_opens_the_port_the_host_gives_it() {
    let agent = fs::read_to_string(guest_file("agent.ps1")).unwrap();
    let name = guesthouse_app_core::vm_args::AGENT_PORT_NAME;
    assert!(agent.contains(&format!("[string]$PortPath = '\\\\.\\Global\\{name}'")), "{name}");
}

#[test]
fn no_token_is_kept_in_the_folder() {
    assert!(!guest_file(".token").exists());
    assert!(!guest_file("token.txt").exists());
}

/// A task in the user's session that starts PowerShell by itself gets a window from the default
/// terminal, which is Windows Terminal on Windows 11, and Windows Terminal doesn't hide it for
/// -WindowStyle Hidden: an empty PowerShell window stays open as long as the helper runs. Each one
/// starts PowerShell in a console with no window instead. The agent and the hand-over to its service
/// run as SYSTEM, with no desktop, and the task that starts a session's helper late runs the helper,
/// a Windows program with no window.
#[test]
fn no_task_in_the_user_s_session_opens_a_window() {
    for name in SENT_TO_THE_GUEST.iter().filter(|name| name.ends_with(".ps1")) {
        let script = fs::read_to_string(guest_file(name)).unwrap();
        for line in script.lines().filter(|line| line.contains("New-ScheduledTaskAction")) {
            if ["setup.ps1", "guest-tools.ps1"].contains(name) {
                assert!(script.contains("-User 'SYSTEM'"), "{line}");
                continue;
            }
            if *name == "handover.ps1" {
                assert!(script.contains("Set-ScheduledTask -TaskName $oldTask -Action"), "{line}");
                continue;
            }
            assert!(
                line.contains("-Execute conhost.exe -Argument ")
                    && line.contains("--headless powershell.exe"),
                "{name}: {line}"
            );
            assert!(!line.contains("WindowStyle"), "{name}: {line}");
        }
    }
}

/// A window that fills the screen leaves no free spot beside it, and a menu, a drop-down or a tip of it is
/// then shown where it really is over the window, not left out (Word's galleries were). A dialog with no room
/// goes there too, not over its program's window, a dialog's own drop-down (an unowned tool window) is a
/// popup of its program, and the focus for a window a dialog has disabled goes to the dialog.
#[test]
fn the_app_windows_helper_shows_popups_and_dialogs_of_a_window_that_fills_the_screen() {
    let helper = app_windows_source();
    assert!(helper.contains("if (c.Popup || c.Owner != IntPtr.Zero) { if (PlaceOnSite(c)) return; }"));
    assert!(
        helper.contains("c.SiteDX = vx + under.X - under.Frame.L; c.SiteDY = vy + under.Y - under.Frame.T;"),
        "at the same point of its window's picture, parked or not"
    );
    assert!(helper.contains("(b.Pid == c.Pid || b.AppPid == c.Pid)"), "of its own program only");
    assert!(helper.contains("(c.X != SiteX(c) || c.Y != SiteY(c) || !SiteHolds(c))) c.Placed = false;"));
    assert!(helper.contains("o.OnSite ||"), "a cell on site takes no space of its own");
    assert!(helper.contains("(o.Overflow && !self.Popup)"), "a popup never goes under an overflow cell");
    assert!(
        helper.contains("if (a.Active && a.Placed && !a.OnSite)"),
        "nor is one on site hidden by its own window"
    );
    assert!(
        helper.contains(
            "int SiteY(Cell c) { return Math.Max(0, Math.Min(c.Frame.T + c.InT - vy + c.SiteDY, ovH - c.CellH)); }"
        ),
        "a dialog a little above the screen is on it"
    );
    assert!(
        helper.contains(
            "c.Overflow && c.Placed && c.Active && !c.Popup && c.Owner != IntPtr.Zero && PlaceOnSite(c)"
        ),
        "a dialog does not stay over its program's window"
    );
    assert!(helper.contains("if (stray && (caption || (st & WS_POPUP) == 0)) return null;"));
    assert!(helper.contains("if (c.Stray && b.Pid != c.Pid && b.AppPid != c.Pid) continue;"));
    assert!(
        helper.contains("if (cells.TryGetValue(o, out oc) && oc.Active) root = o;"),
        "an owner with no cell is passed over"
    );
    assert!(helper.contains("else if (m.Msg == WM_SETTINGCHANGE) OnWorkAreaChange();"));
    assert!(helper.contains("p.Win = FocusTarget(c.Src);"));
    assert!(helper.contains("GetWindow(h, GW_ENABLEDPOPUP)"));
    assert!(helper.contains("sb.Append(\",\\\"owner\\\":\\\"\")"), "the layout says a dialog's owner");
}

#[test]
fn the_app_windows_helper_holds_while_windows_shows_on_another_monitor() {
    let helper = app_windows_source();
    assert!(
        helper.contains("if (ScreenAway()) { ArmWork(HeartbeatMs); return; }"),
        "nothing is placed or sent while the driver's monitor is away"
    );
    assert!(
        helper.contains("if (ScreenAway()) return;"),
        "a change of mode on the other monitor is not taken"
    );
    assert!(
        helper.contains("if (MonitorKey(paths[i]) == screenMonitor)"),
        "the scale is the windows' monitor's"
    );
    assert!(helper.contains("PutSizesBack();"), "sizes Windows changed in that moment are given back");
    assert!(
        helper.contains("wa.R - wa.L != screenW && wa.B - wa.T != screenH"),
        "a stale work area is waited out"
    );
}

#[test]
fn the_app_windows_helper_counts_windows_steps_from_the_smallest() {
    let helper = app_windows_source();
    assert!(helper.contains("recommendedIndex = -g.Min;"), "the step Windows was last set to is no base");
    assert!(!helper.contains("current - g.Cur"));
    assert!(
        helper.contains("if (percent == DpiSteps[0]) set.Rel = -(DpiSteps.Length - 1);"),
        "100 % stays 100 % at every resolution"
    );
    assert!(
        helper.contains("if (wantedPercent == 0) wantedPercent = PercentNow();"),
        "only the host changes it"
    );
}

#[test]
fn no_app_window_is_left_covering_or_overflowing() {
    let helper = app_windows_source();
    assert!(
        helper.contains("foreach (Cell c in over) if (TrySpot(c)) c.ThumbDirty = true;"),
        "overflow takes a free spot"
    );
    assert!(
        helper.contains("if (c.UnzoomTries >= 3) { HoldZoomed(c); return; }"),
        "kept maximized at a cell's size"
    );
    assert!(helper.contains("(IsZoomed(h) && !c.HeldZoomed) || CoversScreen(c)"), "and parked");
    assert!(
        helper.contains("if (!c.Popup && Waiting(c, Now()))"),
        "a new window waits for the screen to grow"
    );
}
