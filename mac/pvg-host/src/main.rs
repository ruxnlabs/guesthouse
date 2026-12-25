// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `guesthouse-pvg-host`, one process per VM on a macOS host that serves the guest's graphics
//! device: the library's notes say what it does. This is its command line, and nothing else:
//! `--keep` is the keeper a serving process starts for itself (the library's `keep`); otherwise
//! the guest is served, and a mistake or a failure is one `pvg-host: ` line and exit status 1.

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    if !guesthouse_helper_mac::environment::support_allowed() {
        return guesthouse_daemon_shell::fail("pvg-host: ", "required support folder unavailable".to_owned());
    }
    if std::env::args().nth(1).as_deref() == Some("--keep") {
        let outcome = match std::env::args_os().nth(2) {
            Some(path) => guesthouse_pvg_host::keep(std::path::Path::new(&path)),
            None => Err("--keep wants the keeper's socket".to_owned()),
        };
        return match outcome {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(why) => guesthouse_daemon_shell::fail("pvg-host: keeper: ", why),
        };
    }
    if std::env::args().nth(1).as_deref() == Some("--promote-archive") {
        let outcome = match std::env::args().nth(2) {
            Some(vm_id) => {
                let support = guesthouse_helper_mac::environment::development("GUESTHOUSE_SUPPORT_DIR")
                    .filter(|dir| !dir.is_empty())
                    .map(std::path::PathBuf::from)
                    .or_else(|| {
                        std::env::var_os("HOME").map(|home| {
                            std::path::PathBuf::from(home).join("Library/Application Support/Guesthouse")
                        })
                    })
                    .ok_or_else(|| "cannot locate Guesthouse support folder".to_owned());
                support.and_then(|dir| {
                    guesthouse_pvg_host::sandbox::cache_key::promote_vm_archive_to_shared(&dir, &vm_id).map(
                        |bytes| {
                            eprintln!("pvg-host: promoted {bytes}-byte pipeline archive for {vm_id}");
                        },
                    )
                })
            }
            None => Err("--promote-archive wants a VM id".to_owned()),
        };
        return match outcome {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(why) => guesthouse_daemon_shell::fail("pvg-host: promote: ", why),
        };
    }
    let outcome = guesthouse_pvg_host::options(std::env::args().skip(1)).and_then(guesthouse_pvg_host::serve);
    match outcome {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(why) => guesthouse_daemon_shell::fail("pvg-host: ", why),
    }
}

#[cfg(not(target_os = "macos"))]
fn main() -> std::process::ExitCode {
    eprintln!("pvg-host: this is the graphics process of a macOS host, and runs on a Mac only");
    std::process::ExitCode::FAILURE
}
