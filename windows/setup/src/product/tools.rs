//! Guesthouse Tools: what an x64 Windows machine on a Linux or Windows PC runs of Guesthouse's
//! that is a program and can carry a signature: the display driver, the Windows host's screen
//! helper and the NVAPI wrapper. The agent and the scripts the host sends at each start
//! (guest/windows, "Guesthouse guest tools" in Settings > Apps) are not part of it.

/// Its name, in headings and in Settings > Apps.
pub const NAME: &str = "Guesthouse Tools";
/// The folder in Program Files. Not inside `Guesthouse`: removing the guest tools
/// (guest/windows/uninstall.ps1) empties that folder but for the Mac host's two files, and this
/// one's removal deletes its whole folder, so neither may hold the other's.
pub const FOLDER: &str = "Guesthouse Tools";
/// Our entry in Settings > Apps, beside the guest tools' `GuesthouseGuestTools`.
pub const UNINSTALL_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\GuesthouseTools";
/// It has no service of its own: the driver is Windows' to start.
pub const SERVICE: Option<&str> = None;
/// What the welcome page says it is.
pub const SUMMARY: &str = "The display driver and helpers for this Windows machine in Guesthouse.";

/// It has no app: no payload carries this path, so there is no shortcut and no button.
pub const APP_EXE: &str = r"app\guesthouse-tools.exe";
pub const APP_NAME: &str = "Guesthouse Tools";
pub const APP_TITLE: &str = "Guesthouse Tools";
pub const SHORTCUT: &str = "Guesthouse Tools.lnk";
pub const SHORTCUT_ABOUT: &str = "Guesthouse Tools";
pub const OPEN_APP: &str = "";

/// A PC's parts, which this has none of.
pub const VIEWER_EXE: &str = r"viewer\remoteman.exe";
pub const SCREEN_HOST_SETUP: &str = r"screen\remoteman-host-setup.exe";
/// The screen helper, ended before its file is replaced or removed when a task runs it from here.
pub const ALSO_ENDED: &[(&str, &str)] = &[("guesthouse-screen-helper.exe", "the screen helper")];
/// The install folder's folders that hold only this version's files.
pub const OWN_FOLDERS: &[&str] = &["driver"];

/// It keeps nothing of the person's.
pub const KEEPS_MACHINES: bool = false;

pub const STOP_TITLE: &str = "What is running";
pub fn stop_caption(uninstall: bool, _app_installed: bool) -> &'static str {
    if uninstall {
        "The screen helper, ended if it runs from here"
    } else {
        "The screen helper, ended first if it runs from here, so that its file can be replaced"
    }
}
pub const STOP_WAIT: &str = "";
pub const STOP_REFUSED: &str = "";

pub const SETUP_TITLE: &str = "The display driver";
pub const SETUP_CAPTION: &str =
    "setup.ps1 gives Windows the display driver, trusting the publisher that signed its catalog";
pub const UNSETUP_TITLE: &str = "The display driver";
pub fn unsetup_caption(_delete_machines: bool) -> &'static str {
    "setup.ps1 takes the display driver out of Windows, and the publisher it trusted for it"
}
/// What a dry run shows where setup.ps1 would have run.
pub const DRY_INSTALL: &str = "(dry run) the display driver given to Windows";
pub const DRY_UNINSTALL: &str = "(dry run) the display driver removed";
/// setup.ps1 ended with 3010.
pub const RESTART_DETAIL: &str = "Windows has to restart before it uses the display driver";
pub const RESTART_NOTICE: &str = "Windows has to restart before it uses the display driver.";
pub const RESTART_LOG: &str = "Windows has to restart before it uses the display driver";

/// The welcome page's list.
pub fn installs(_has_app: bool, _has_screen: bool) -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "The display driver",
            "The screen Guesthouse shows this machine on, signed by its publisher. Windows is told to trust that publisher; no certificate is made here.",
        ),
        (
            "The screen helper and the NVAPI wrapper",
            "Signed copies, kept in the install folder. Guesthouse on the PC decides when they are used.",
        ),
    ]
}
/// Under that list.
pub fn welcome_note() -> String {
    "Settings > Apps > Guesthouse Tools removes it again.".to_string()
}
/// An earlier install is there.
pub const REPLACED: &str = "It is replaced.";

/// The page that asks before removing: its list.
pub fn removes(_app_installed: bool) -> Vec<(&'static str, &'static str)> {
    vec![
        ("The display driver", "Windows shows its basic display until Guesthouse installs it again."),
        ("The screen helper and the NVAPI wrapper", "The copies in the install folder."),
        ("Settings > Apps", "Its entry."),
    ]
}

pub const PROGRESS: &str = "This takes a minute or so. The screen may go black for a moment while Windows changes drivers. The window can be closed when it is done.";
pub fn installed(_has_app: bool) -> &'static str {
    "Windows has the display driver."
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Its folder and its Settings > Apps entry are its own: not the Windows host's, not the Mac
    /// guest's graphics driver's, not the guest tools' (guest/windows/guest-tools.ps1), and not
    /// inside `Guesthouse`, which the guest tools' uninstaller empties.
    #[test]
    fn its_folder_and_entry_are_its_own() {
        let key = UNINSTALL_KEY.rsplit('\\').next().unwrap();
        for other in ["Guesthouse", "GuesthouseGraphics", "GuesthouseGuestTools"] {
            assert!(!key.eq_ignore_ascii_case(other), "{key}");
        }
        let guest_tools = include_str!("../../../../guest/windows/guest-tools.ps1");
        assert!(guest_tools.contains(r"Uninstall\GuesthouseGuestTools'"));
        assert!(!guest_tools.contains(&format!(r"Uninstall\{key}'")));
        assert!(!FOLDER.contains('\\'), "{FOLDER} is inside another product's folder");
        for other in ["Guesthouse", r"Guesthouse\Graphics"] {
            assert!(!FOLDER.eq_ignore_ascii_case(other), "{FOLDER}");
        }
        let uninstall = include_str!("../../../../guest/windows/uninstall.ps1");
        assert!(uninstall.contains("(Join-Path $env:ProgramFiles 'Guesthouse')"));
    }

    /// What it ends and keeps to itself are files its payload carries (guest/windows-tools).
    #[test]
    fn what_it_ends_is_in_its_payload() {
        let payload = include_str!("../../../../guest/windows-tools/payload.sh");
        for (exe, _) in ALSO_ENDED {
            assert!(payload.contains(&format!("\"$out/{exe}\"")), "{exe}");
        }
        for folder in OWN_FOLDERS {
            assert!(payload.contains(&format!("$out/{folder}/")), "{folder}");
        }
        assert!(!payload.contains(APP_EXE));
    }
}
