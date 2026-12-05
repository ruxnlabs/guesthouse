//! Setting up the system a drive machine starts from (Windows host, "Start from a drive") so it
//! draws with the host's card: whether it can be (`check`), the one-time boot entry that runs the
//! setup inside it (`entry`), and the changes in words (`plan`). All of it is text from text, so it
//! builds and is tested anywhere; reading and writing the EFI partition is `windows::drive_setup`.
//! The setup itself is `guest/linux/drive/drive-setup.sh`, and its undo `drive-remove.sh`.

pub mod check;
pub mod entry;
pub mod plan;

/// The files the setup's disk holds for the guest, by their path on it, from this build.
pub const SCRIPTS: [(&str, &str); 8] = [
    ("drive-setup.sh", include_str!("../../guest/linux/drive/drive-setup.sh")),
    ("drive-remove.sh", include_str!("../../guest/linux/drive/drive-remove.sh")),
    ("drive-manifest.sh", include_str!("../../guest/linux/drive/drive-manifest.sh")),
    ("guest-mode.sh", include_str!("../../guest/linux/drive/guest-mode.sh")),
    ("guesthouse-guest-mode.service", include_str!("../../guest/linux/drive/guesthouse-guest-mode.service")),
    (
        "guesthouse-drive-presenter.service",
        include_str!("../../guest/linux/drive/guesthouse-drive-presenter.service"),
    ),
    ("drive-setup.list", plan::LIST),
    ("setup-boot.sh", BOOTSTRAP_SCRIPT),
];

/// The script the one-time entry runs from the EFI partition.
pub const BOOTSTRAP_SCRIPT: &str = include_str!("../../guest/linux/drive/setup-boot.sh");

/// The setup disk's label, which the guest's scripts look for.
pub const SETUP_LABEL: &str = "GHSETUP";

#[cfg(test)]
mod tests;
