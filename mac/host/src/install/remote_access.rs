// SPDX-License-Identifier: GPL-2.0-or-later
//! Optional Remote Desktop (RDP) and SSH enablement during unattended guest installs.

use serde::{Deserialize, Serialize};

/// Which remote access services the install should enable inside the guest. Both are off unless
/// turned on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAccess {
    #[serde(default)]
    pub remote_desktop: bool,
    #[serde(default)]
    pub ssh: bool,
}

/// PowerShell snippet for Windows' first-logon script when RDP or SSH is enabled. Empty when both
/// are off.
pub fn windows_script(access: RemoteAccess) -> String {
    let mut lines = Vec::new();
    if access.remote_desktop {
        lines.push(
            "Set-ItemProperty -Path 'HKLM:\\System\\CurrentControlSet\\Control\\Terminal Server' -Name 'fDenyTSConnections' -Value 0 -ErrorAction SilentlyContinue",
        );
        lines.push(
            "Set-ItemProperty -Path 'HKLM:\\System\\CurrentControlSet\\Control\\Terminal Server\\WinStations\\RDP-Tcp' -Name 'UserAuthentication' -Value 1 -ErrorAction SilentlyContinue",
        );
        lines.push("Enable-NetFirewallRule -DisplayGroup 'Remote Desktop' -ErrorAction SilentlyContinue");
    }
    if access.ssh {
        lines.push(
            "try { if (-not (Get-Service sshd -ErrorAction SilentlyContinue)) { Add-WindowsCapability -Online -Name OpenSSH.Server~~~~0.0.1.0 -ErrorAction SilentlyContinue | Out-Null }; Set-Service -Name sshd -StartupType Automatic -ErrorAction SilentlyContinue; Start-Service sshd -ErrorAction SilentlyContinue; if (-not (Get-NetFirewallRule -Name 'Guesthouse-OpenSSH-In' -ErrorAction SilentlyContinue)) { New-NetFirewallRule -Name 'Guesthouse-OpenSSH-In' -DisplayName 'OpenSSH Server (TCP-In)' -Enabled True -Direction Inbound -Protocol TCP -Action Allow -LocalPort 22 -ErrorAction SilentlyContinue | Out-Null } } catch {}",
        );
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_script_is_empty_when_both_are_off_and_contains_commands_when_on() {
        assert_eq!(windows_script(RemoteAccess::default()), "");
        let rdp = windows_script(RemoteAccess { remote_desktop: true, ssh: false });
        assert!(rdp.contains("fDenyTSConnections"));
        assert!(rdp.contains("Remote Desktop"));
        assert!(!rdp.contains("OpenSSH"));
        let ssh = windows_script(RemoteAccess { remote_desktop: false, ssh: true });
        assert!(ssh.contains("OpenSSH.Server"));
        assert!(ssh.contains("Start-Service sshd"));
        assert!(!ssh.contains("fDenyTSConnections"));
    }
}
