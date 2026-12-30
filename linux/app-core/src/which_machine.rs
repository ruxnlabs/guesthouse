//! Which machine a copy of its settings is of. The id says that only for as long as the machine is there: it
//! comes from the name, and once the machine is deleted the next one called that gets it. So what is done
//! later, or by another process, goes by the machine's folder too, which is another one then.
//!
//! The folder is known as a file is, by its inode and when it was made. That stays the same for as long as the
//! machine is there, and every machine has it, whichever version made it. A copy and an import have a folder of
//! their own. It is not in the settings: an app from before a field refuses a machine that has it, and machines
//! from before would have none.

use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::machine::Machine;
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::UNIX_EPOCH;

/// A folder, whatever is in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderId {
    inode: u64,
    /// When it was made, in nanoseconds since 1970, where the drive knows that.
    born: Option<u64>,
    /// Its drive's number, where `born` is not known. Otherwise it says nothing: btrfs has another after each
    /// boot.
    device: Option<u64>,
}

impl FolderId {
    /// The folder there is at `path` now, if there is one.
    pub fn of(path: &Path) -> Option<Self> {
        let found = fs::metadata(path).ok().filter(fs::Metadata::is_dir)?;
        let born = found.created().ok().and_then(|at| at.duration_since(UNIX_EPOCH).ok());
        let born = born.and_then(|since| u64::try_from(since.as_nanos()).ok());
        Some(Self { inode: found.ino(), born, device: born.is_none().then_some(found.dev()) })
    }
}

/// The folder a copy of a machine's settings was read from, if it was read. That is no setting: two copies that
/// say the same are equal, whatever this is.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReadFrom(pub(crate) Option<FolderId>);

impl PartialEq for ReadFrom {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for ReadFrom {}

/// One machine, for whoever changes it later than it was looked at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WhichMachine {
    pub id: String,
    /// `None` for a machine that was never read from its file, which any of its id is.
    pub folder: Option<FolderId>,
}

impl WhichMachine {
    /// Refuses if another machine has the id by now. One that has gone is for the caller to find.
    pub(crate) fn check(&self, context: &Context) -> Result<()> {
        let now = FolderId::of(&context.paths.machines.join(&self.id));
        if self.folder.is_some() && now.is_some() && now != self.folder {
            return Err(Failure(format!(
                "{} is another machine by now than the one this was for, so nothing was done.",
                self.id
            )));
        }
        Ok(())
    }

    /// Whether the machine is still there, whatever is in its folder.
    pub(crate) fn is_there(&self, context: &Context) -> bool {
        let now = FolderId::of(&context.paths.machines.join(&self.id));
        now.is_some() && (self.folder.is_none() || now == self.folder)
    }

    /// Whether these are two machines, as far as is known of both.
    pub fn is_another(&self, other: &Self) -> bool {
        self.id != other.id || self.folder.is_some() && other.folder.is_some() && self.folder != other.folder
    }
}

impl Machine {
    /// Which machine this is a copy of.
    pub fn which(&self) -> WhichMachine {
        WhichMachine { id: self.id.clone(), folder: self.read_from.0 }
    }

    #[cfg(test)]
    pub(crate) fn with_its_folder(self, context: &Context) -> Self {
        Self { read_from: ReadFrom(FolderId::of(&self.folder(context))), ..self }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::{Kind, load};
    use crate::testing::{Scratch, scratch_context};

    #[test]
    fn a_new_machine_of_the_same_name_is_another_one() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let made = || {
            Machine { kind: Kind::Plain, ..Machine::new("lab", "Lab", "/d", "/v") }.save(&context).unwrap();
            load(&context, "lab").unwrap().which()
        };
        let first = made();
        assert!(first.folder.is_some() && first.is_there(&context));
        first.check(&context).unwrap();
        fs::rename(context.paths.machines.join("lab"), scratch.path("gone")).unwrap();
        assert!(!first.is_there(&context));
        first.check(&context).unwrap();
        let second = made();
        assert_ne!(first, second);
        assert!(
            !first.is_there(&context) && first.check(&context).unwrap_err().0.contains("another machine")
        );
        // Whoever has only the id means any.
        WhichMachine { folder: None, ..first }.check(&context).unwrap();
    }
}
