// SPDX-License-Identifier: GPL-2.0-or-later
//! What a helper may still do once it has opened what it needs.

use guesthouse_jail::macos::{self, OFF, VARIABLE, plans};
use std::path::{Path, PathBuf};

/// The keeper's plan, entered once its socket is bound. Returns the spelling of the socket the
/// keeper may remove at its end, which is the system's own where the plan was entered (a link
/// such as /tmp on the way would be refused).
///
/// Nothing is said when it worked: the agent reads this log's last line as the graphics process's
/// last words. An explicit opt-out is said, and so is a sandbox that could not be entered. The
/// keeper stays then: the graphics process it serves is not confined either, so a keeper without
/// its sandbox is no more than every machine had before, and one that left would cost the machine
/// the process that takes over after a crash.
pub fn keeper(socket: &Path) -> PathBuf {
    if !macos::wanted() {
        eprintln!("pvg-host: keeper: running without a sandbox ({VARIABLE}={OFF})");
        return socket.to_owned();
    }
    let entered = std::path::absolute(socket)
        .map_err(|why| why.to_string())
        .and_then(|path| macos::apply(&plans::keeper(&path)).map_err(|why| why.to_string()));
    match entered {
        Ok(applied) => applied.paths.into_iter().next().unwrap_or_else(|| socket.to_owned()),
        Err(why) => {
            eprintln!("pvg-host: keeper: running without a sandbox: {why}");
            socket.to_owned()
        }
    }
}
