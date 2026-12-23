//! Strict validation of Windows packaged (Store) Application User Model IDs and retry policy for
//! ApplicationFrameHost windows whose CoreWindow child attaches late.

pub const AUMID_PREFIX: &str = "aumid:";
/// Length of a Windows package PublisherId (Crockford Base32 of the publisher hash).
const PUBLISHER_LEN: usize = 13;
/// Initial scans an ApplicationFrameHost waits for its CoreWindow before a temporary fallback.
pub const ID_TRIES_MOST: i32 = 3;
/// Interval between low-frequency retries for an unresolved ApplicationFrameHost window.
pub const ID_RETRY_MS: i64 = 2000;

/// Whether `aumid` is a valid Windows packaged Application User Model ID:
/// `<PackageName>_<PublisherId>!<AppId>` using only the ASCII characters and bounds Windows allows.
pub fn is_packaged_aumid(aumid: &str) -> bool {
    let Some((family, app)) = aumid.split_once('!') else {
        return false;
    };
    let Some((name, publisher)) = family.split_once('_') else {
        return false;
    };
    let valid_name = (3..=50).contains(&name.len())
        && !name.starts_with('.')
        && !name.ends_with('.')
        && !name.contains("..")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
    let valid_publisher = publisher.len() == PUBLISHER_LEN
        && publisher.bytes().all(|b| {
            b.is_ascii_alphanumeric() && !matches!(b.to_ascii_lowercase(), b'i' | b'l' | b'o' | b'u')
        });
    let valid_app = (1..=64).contains(&app.len())
        && !app.starts_with('.')
        && !app.ends_with('.')
        && !app.contains("..")
        && app.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
    valid_name && valid_publisher && valid_app
}

/// Whether `id` starts with the `aumid:` prefix (in any ASCII case).
pub fn has_aumid_prefix(id: &str) -> bool {
    id.get(..AUMID_PREFIX.len()).is_some_and(|start| start.eq_ignore_ascii_case(AUMID_PREFIX))
}

/// What the shell starts a packaged program by, from the `aumid:...` id `apps` gave it.
pub fn packaged_shell_path(id: &str) -> Option<String> {
    let aumid = id.strip_prefix(AUMID_PREFIX).filter(|aumid| is_packaged_aumid(aumid))?;
    Some(format!("shell:AppsFolder\\{aumid}"))
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdentityState {
    pub tries: i32,
    pub settled: bool,
    pub unresolved: bool,
    pub retry_at: i64,
    pub woke_from: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityAction {
    /// Wait for the next scan before exposing the window.
    Wait,
    /// Expose the window with its frame-host fallback for now, and keep retrying later.
    Fallback(u32),
    /// Resolved to the real program process id.
    Resolved(u32),
    /// Already settled; keep the current identity and try again later.
    KeepWaiting,
}

impl IdentityState {
    /// Whether `identify` should run on this scan for a cell.
    pub fn should_identify(&mut self, is_frame_host: bool, dormant_at: i64, now: i64) -> bool {
        if !self.settled {
            return true;
        }
        if !is_frame_host {
            return false;
        }
        if dormant_at != self.woke_from {
            self.woke_from = dormant_at;
            return true;
        }
        self.unresolved && now >= self.retry_at
    }

    /// Decides how to update a window's identity given its process id and any CoreWindow child pid.
    pub fn step(&mut self, is_frame_host: bool, pid: u32, core_pid: u32, now: i64) -> IdentityAction {
        self.tries = self.tries.saturating_add(1);
        if !is_frame_host {
            self.settled = true;
            self.unresolved = false;
            return IdentityAction::Resolved(pid);
        }
        if core_pid != 0 && core_pid != pid {
            self.settled = true;
            self.unresolved = false;
            return IdentityAction::Resolved(core_pid);
        }
        if self.settled {
            self.unresolved = true;
            self.retry_at = now + ID_RETRY_MS;
            return IdentityAction::KeepWaiting;
        }
        if self.tries <= ID_TRIES_MOST {
            return IdentityAction::Wait;
        }
        self.settled = true;
        self.unresolved = true;
        self.retry_at = now + ID_RETRY_MS;
        IdentityAction::Fallback(pid)
    }

    /// Schedules another retry if the CoreWindow process could not be queried yet.
    pub fn keep_retrying(&mut self, now: i64) {
        self.unresolved = true;
        self.retry_at = now + ID_RETRY_MS;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packaged_aumid_allows_only_windows_family_and_app_ids() {
        for good in [
            "Contoso.Editor_8wekyb3d8bbwe!App",
            "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App",
            "5319275A.WhatsAppDesktop_cv1g1gvanyjgm!App",
            "windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel",
            "My-App.1_0123456789abc!App_1-2.Main",
        ] {
            assert!(is_packaged_aumid(good), "expected valid: {good}");
            assert_eq!(
                packaged_shell_path(&format!("aumid:{good}")).as_deref(),
                Some(format!("shell:AppsFolder\\{good}").as_str())
            );
        }
        for bad in [
            "",
            "Contoso.Editor_8wekyb3d8bbwe",
            "Contoso.Editor_8wekyb3d8bbwe!",
            "Contoso.Editor_8wekyb3d8bbwe!App!Two",
            "ab_8wekyb3d8bbwe!App",
            "Contoso_Extra_8wekyb3d8bbwe!App",
            "Contoso.Editor_8wekyb3d8bbw!App",
            "Contoso.Editor_8wekyb3d8bbwee!App",
            "Contoso.Editor_8wekyb3d8bbwi!App",
            "Contoso.Editor_8wekyb3d8bbwl!App",
            "Contoso.Editor_8wekyb3d8bbwo!App",
            "Contoso.Editor_8wekyb3d8bbwu!App",
            "Contoso.Editor_.............!App",
            ".Contoso_8wekyb3d8bbwe!App",
            "Contoso._8wekyb3d8bbwe!App",
            "Contoso..Editor_8wekyb3d8bbwe!App",
            "Contoso.Editor_8wekyb3d8bbwe!.App",
            "Contoso.Editor_8wekyb3d8bbwe!App.",
            "Contoso.Editor_8wekyb3d8bbwe!App..x",
            "Contoso.Editor_8wekyb3d8bbwe!App /c calc",
            "Contoso.Editor_8wekyb3d8bbwe!App\\evil",
            "Contoso.Editor_8wekyb3d8bbwe!App/evil",
            "Contoso.Editor_8wekyb3d8bbwe!App:extra",
            "http://evil_8wekyb3d8bbwe!App",
            &format!("{}_8wekyb3d8bbwe!App", "a".repeat(51)),
            &format!("Contoso.Editor_8wekyb3d8bbwe!{}", "a".repeat(65)),
        ] {
            assert!(!is_packaged_aumid(bad), "expected invalid: {bad}");
            assert_eq!(packaged_shell_path(&format!("aumid:{bad}")), None);
        }
        assert_eq!(packaged_shell_path("AUMID:Contoso.Editor_8wekyb3d8bbwe!App"), None);
        assert!(has_aumid_prefix("AUMID:anything"));
        assert!(!has_aumid_prefix("Tools/Editor"));
    }

    #[test]
    fn late_core_window_replaces_temporary_identity() {
        let mut id = IdentityState::default();
        // First three scans wait without settling.
        for scan in 0..3 {
            let t = scan * 1000;
            assert!(id.should_identify(true, 0, t));
            assert_eq!(id.step(true, 100, 0, t), IdentityAction::Wait);
            assert!(!id.settled);
        }
        // Fourth scan falls back temporarily so the window can appear, and stays unresolved.
        assert!(id.should_identify(true, 0, 3000));
        assert_eq!(id.step(true, 100, 0, 3000), IdentityAction::Fallback(100));
        assert!(id.settled && id.unresolved);

        // Low-frequency retry waits ID_RETRY_MS.
        assert!(!id.should_identify(true, 0, 4000));
        assert!(id.should_identify(true, 0, 5000));
        assert_eq!(id.step(true, 100, 0, 5000), IdentityAction::KeepWaiting);
        assert!(id.unresolved);

        // Waking from dormancy triggers an immediate retry before retry_at.
        assert!(id.should_identify(true, 5200, 5500));
        assert_eq!(id.step(true, 100, 4242, 5500), IdentityAction::Resolved(4242));
        assert!(id.settled && !id.unresolved);

        // Once resolved, steady scans do not re-query until another wake.
        assert!(!id.should_identify(true, 5200, 99999));
        // A later wake after suspend/resume re-checks and adopts a new CoreWindow pid.
        assert!(id.should_identify(true, 60000, 61000));
        assert_eq!(id.step(true, 100, 5353, 61000), IdentityAction::Resolved(5353));
    }
}
