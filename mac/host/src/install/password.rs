// SPDX-License-Identifier: GPL-2.0-or-later
//! The password and account name of a guest's account. The app makes a password (or takes one the
//! person typed), keeps it in the Mac's Keychain and sends it with the install; this checks that
//! what arrives is safe to write into the answer files, where it is put at generation time and
//! nowhere else.

use super::plan::Guest;
use guesthouse_account_core::common::{linux_name_problem, password_problem, windows_name_problem};

/// Shared password rules (`password_problem`: at most 127 characters, no control characters), plus
/// non-empty and without `:` so Linux `chpasswd` (`account:password`) never splits the password.
pub fn check(password: &str) -> Result<(), String> {
    if password.is_empty() {
        return Err("The password cannot be empty.".into());
    }
    if let Some(problem) = password_problem(password) {
        return Err(problem);
    }
    if password.contains(':') {
        return Err("The password cannot contain ':'.".into());
    }
    Ok(())
}

/// Checks a custom guest account name against the shared rules for `guest`.
pub fn check_account(guest: Guest, account: &str) -> Result<(), String> {
    if account.is_empty() {
        return Err("The account name cannot be empty.".into());
    }
    let problem = match guest {
        Guest::Windows => windows_name_problem(account),
        Guest::Ubuntu | Guest::Debian | Guest::Fedora => linux_name_problem(account),
    };
    problem.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_generated_and_safe_user_passwords_and_rejects_unsafe_ones() {
        assert!(check("k7mn-p3xq-ab9d-w4ht").is_ok());
        assert!(check("User Pass!23").is_ok());
        assert!(check("").is_err());
        assert!(check("bad:pass").is_err());
        assert!(check("line1\nline2").is_err());
        assert!(check(&"a".repeat(128)).is_err());
    }

    #[test]
    fn checks_custom_account_names_per_guest_kind() {
        assert!(check_account(Guest::Windows, "Alice").is_ok());
        assert!(check_account(Guest::Windows, "administrator").is_err());
        assert!(check_account(Guest::Ubuntu, "alice").is_ok());
        assert!(check_account(Guest::Ubuntu, "Alice").is_err());
        assert!(check_account(Guest::Debian, "root").is_err());
        assert!(check_account(Guest::Fedora, "").is_err());
    }
}
