//! The key a helper in the guest user's session answers to. Each start of a helper gives it a new one,
//! which only the helper is told, so the agent's token never reaches the user's session, and a key a
//! session had stops working at the helper's next start. The key is kept in the slot's notes folder,
//! which only this user can open, where the app's other processes, as a command beside the viewer,
//! find it.

use crate::context::Context;
use crate::random::random_hex;
use guesthouse_daemon::slot::Slot;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;

const KEY_BYTES: usize = 16;

#[derive(Clone, Debug)]
pub struct HelperKey(PathBuf);

impl HelperKey {
    /// The key of the helper by that name, for the machine in the slot.
    pub fn of(context: &Context, slot: Option<Slot>, helper: &str) -> Self {
        Self(context.notes_folder(slot).join(format!("{helper}.key")))
    }

    /// A key kept in `file`, as a test keeps one.
    pub fn in_file(file: PathBuf) -> Self {
        Self(file)
    }

    /// The key the helper was last started with, if it was.
    pub fn read(&self) -> Option<String> {
        let key = fs::read_to_string(&self.0).ok()?.trim().to_owned();
        (!key.is_empty()).then_some(key)
    }

    /// A new key, kept in place of the last one, for a start of the helper.
    pub fn renew(&self) -> io::Result<String> {
        if let Some(folder) = self.0.parent() {
            fs::DirBuilder::new().recursive(true).mode(0o700).create(folder)?;
        }
        let key = random_hex::<KEY_BYTES>();
        let part = self.0.with_extension("key.part");
        let _ = fs::remove_file(&part);
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&part)?;
        writeln!(file, "{key}")?;
        fs::rename(&part, &self.0)?;
        Ok(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn each_start_has_a_new_key_only_this_user_can_read() {
        let scratch = Scratch::new();
        let key = HelperKey::in_file(scratch.path("notes/files.key"));
        assert_eq!(key.read(), None, "no start, no key");
        let first = key.renew().unwrap();
        assert_eq!(key.read().as_deref(), Some(first.as_str()));
        let second = key.renew().unwrap();
        assert_ne!(first, second);
        assert_eq!(key.read().as_deref(), Some(second.as_str()));
        assert_eq!(second.len(), KEY_BYTES * 2);
        let mode = fs::metadata(scratch.path("notes/files.key")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let folder = fs::metadata(scratch.path("notes")).unwrap().permissions().mode();
        assert_eq!(folder & 0o777, 0o700, "a folder it had to make is this user's alone");
    }
}
