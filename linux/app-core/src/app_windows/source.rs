//! The helper's C# source. It is kept in several files by job, each a `partial class AppWindows` inside
//! `namespace Guesthouse`, so none grows past the size limit. The guest compiles one string, so the
//! parts are joined here in a fixed order and sent as the one source it has always had.

use std::fs;
use std::io;
use std::path::Path;

/// The parts of the helper's source, in the order they are joined. The first names the base class and
/// holds the helper's description; the order of the others is the order the helper's code was in before
/// it was split, which keeps the compiled class as it was.
pub const SOURCE_PARTS: [&str; 9] = [
    "app-windows-native.cs",
    "app-windows-state.cs",
    "app-windows-form.cs",
    "app-windows-scan.cs",
    "app-windows-place.cs",
    "app-windows-popups.cs",
    "app-windows-link.cs",
    "app-windows-display.cs",
    "app-windows-apps.cs",
];

/// The helper's whole source, the parts of it in `folder` joined in order. Fails if any part is missing.
pub fn read_source(folder: &Path) -> io::Result<String> {
    let mut source = String::new();
    for part in SOURCE_PARTS {
        source += &fs::read_to_string(folder.join(part))?;
    }
    Ok(source)
}
