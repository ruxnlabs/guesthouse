//! Guesthouse's installer and uninstaller for Windows, one program:
//!
//!     guesthouse-setup [--uninstall [--delete-machines]] [--silent] [--dry-run] [--fail-at STEP]
//!                      [--theme light|dark] [--log FILE]
//!
//! The downloadable `guesthouse-setup-VERSION.exe` is this program with an archive appended
//! (src/archive.rs): the files it installs. The uninstaller, `uninstall.exe` in the install
//! folder, is the self-contained bare exe with an empty payload index.
//!
//! One run is three processes of this one exe, so that nothing elevated loads code from a folder
//! the user can write to:
//!
//! 1. **the starter** (src/launch.rs), what was opened: asks Windows to run the same file
//!    elevated (the one UAC prompt; with `--dry-run`, not elevated), waits, and returns its exit
//!    code. It stays unelevated, so it is what opens Guesthouse afterwards, as the user. Run
//!    from the install folder (the uninstaller), it doesn't wait, unless silent.
//! 2. **the elevated part** (`--stage2`, src/launch.rs): copies its own file, read once, into a
//!    new folder that only Administrators and SYSTEM can write to; from then on that copy is the
//!    only file it reads. Run from the install folder, it hands over to that copy
//!    (`--temp-copy`) and ends, so that the folder can be deleted. It unpacks any optional extra UI
//!    files and the bare exe into another such folder, runs the pages from there and waits; deletes
//!    the folders after. With `--silent` it runs the steps itself, with no pages. The DLLs the exe
//!    imports come from System32 only (build.rs), and so does every DLL it loads.
//! 3. **the pages** (`--ui --source FILE`, src/ui.rs): GPUI desktop UI (`guesthouse-ui`), the
//!    steps (src/engine.rs) on a thread of their own, the files read from FILE, the elevated
//!    part's copy.
//!
//! `--dry-run` shows every page and walks every step without elevation and without changing
//! the system: what would be done is logged, and the files are unpacked into
//! `%TEMP%\guesthouse-setup-dry-run` instead of Program Files. `--fail-at STEP` makes a
//! step fail there (stop, register, files, setup, app; uninstalling: stop, setup, files,
//! entries). `--delete-machines`, with `--uninstall`, also deletes the machines in
//! `%ProgramData%\Guesthouse`; without it they stay. `--silent` has no pages and ends with 0
//! (done) or 1 (failed). The log is `%TEMP%\guesthouse-setup.log` unless `--log` says otherwise; the install's own lines also
//! go to `setup.log` in the install folder, beside setup.ps1's. The starter makes the log as the
//! user; an elevated process adds to it only while it is a plain file the user owns (src/log.rs).
//!
//! Also, for the build (scripts/windows-setup.ps1):
//!
//!     guesthouse-setup --pack [--exe FILE] [--runtime DIR] --payload DIR --version V --out FILE
//!
//!     guesthouse-setup --pack --uninstaller [--exe FILE] [--runtime DIR] --version V --out FILE
//!
//! The second makes the uninstaller alone, for a build that signs it: put into the payload as
//! `uninstall.exe`, it takes the place of the one written at the install, which no signature covers.
//! `--exe FILE` packs onto another build of this program instead of onto itself, which is how the
//! guest's setup is packed on a Mac (there this program does nothing else).
//!
//!     guesthouse-setup --check FILE
//!
//! reads a packed setup back on any system, writing nothing: its version and files, each checked
//! against its SHA-256. The signing PC runs it on a setup it has just signed.

#![cfg_attr(windows, windows_subsystem = "windows")]
// On another system only the packer is built; the rest of what it shares is unused there.
#![cfg_attr(not(windows), allow(dead_code))]

mod archive;
#[cfg(windows)]
mod engine;
#[cfg(windows)]
mod launch;
#[cfg(windows)]
mod log;
mod product;
#[cfg(windows)]
mod system;
#[cfg(windows)]
mod ui;
#[cfg(windows)]
mod ui_pages;

/// On another system this program only packs (`--pack --exe FILE ...`): the setup it makes runs
/// on Windows.
#[cfg(not(windows))]
fn main() {
    let args = Args::parse(std::env::args().skip(1));
    if let Some(file) = &args.check {
        std::process::exit(archive::check_command(file));
    }
    if args.pack {
        std::process::exit(archive::pack_command(&args));
    }
    eprintln!(
        "guesthouse-setup installs on Windows and runs only there; here it only packs (--pack) and reads a setup back (--check)"
    );
    std::process::exit(1);
}

/// What the command line asked for.
#[derive(Clone, Debug, Default)]
pub struct Args {
    pub uninstall: bool,
    /// Uninstalling: delete the machines too.
    pub delete_machines: bool,
    pub silent: bool,
    pub dry_run: bool,
    pub fail_at: Option<String>,
    pub theme: Option<String>,
    pub log: Option<std::path::PathBuf>,
    /// The elevated part (2 above).
    pub stage2: bool,
    /// The pages (3 above).
    pub ui: bool,
    /// The file the pages read the files to install from.
    pub source: Option<std::path::PathBuf>,
    /// The elevated part runs from the copy of itself it made in its own folder (out of the
    /// install folder), which it deletes when it is done.
    pub temp_copy: bool,
    pub pack: bool,
    /// Packing: the program to pack onto, when it isn't this one.
    pub exe: Option<std::path::PathBuf>,
    /// Packing: the uninstaller alone, with no files to install (and no `--payload`).
    pub uninstaller: bool,
    pub runtime: Option<std::path::PathBuf>,
    pub payload: Option<std::path::PathBuf>,
    pub version: Option<String>,
    pub out: Option<std::path::PathBuf>,
    /// A packed setup to read back (`--check FILE`).
    pub check: Option<std::path::PathBuf>,
}

impl Args {
    pub fn parse(mut args: impl Iterator<Item = String>) -> Args {
        let mut a = Args::default();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--uninstall" => a.uninstall = true,
                "--delete-machines" => a.delete_machines = true,
                "--silent" => a.silent = true,
                "--dry-run" => a.dry_run = true,
                "--fail-at" => a.fail_at = args.next(),
                "--theme" => a.theme = args.next(),
                "--log" => a.log = args.next().map(Into::into),
                "--stage2" => a.stage2 = true,
                "--ui" => a.ui = true,
                "--source" => a.source = args.next().map(Into::into),
                "--temp-copy" => a.temp_copy = true,
                "--pack" => a.pack = true,
                "--uninstaller" => a.uninstaller = true,
                "--exe" => a.exe = args.next().map(Into::into),
                "--runtime" => a.runtime = args.next().map(Into::into),
                "--payload" => a.payload = args.next().map(Into::into),
                "--version" => a.version = args.next(),
                "--out" => a.out = args.next().map(Into::into),
                "--check" => a.check = args.next().map(Into::into),
                _ => {}
            }
        }
        a
    }

    /// The options that pass from one process to the next.
    #[cfg(windows)]
    pub fn forwarded(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.uninstall {
            out.push("--uninstall".into());
        }
        if self.delete_machines {
            out.push("--delete-machines".into());
        }
        if self.silent {
            out.push("--silent".into());
        }
        if self.dry_run {
            out.push("--dry-run".into());
        }
        if let Some(step) = &self.fail_at {
            out.extend(["--fail-at".into(), step.clone()]);
        }
        if let Some(theme) = &self.theme {
            out.extend(["--theme".into(), theme.clone()]);
        }
        out.extend(["--log".into(), log::path().to_string_lossy().into_owned()]);
        out
    }
}

#[cfg(windows)]
fn main() {
    let args = Args::parse(std::env::args().skip(1));
    // Nothing loaded by name later comes from the folder the exe is in (Downloads, say), only
    // from System32. GPUI is self-contained and only loads System32 / WinSxS libraries.
    system::safe_dll_search();
    // The parts the starter hands over to keep to the stricter rule for its log, whose path they
    // were given; the starter's own command line named it.
    log::init(args.log.clone(), system::is_elevated() && (args.stage2 || args.ui));
    // With no console, a panic would otherwise leave nothing behind.
    std::panic::set_hook(Box::new(|info| log::say(&format!("panic: {info}"))));

    let code = if let Some(file) = &args.check {
        archive::check_command(file)
    } else if args.pack {
        archive::pack_command(&args)
    } else if args.ui {
        ui::run(&args)
    } else if args.stage2 {
        launch::stage2(&args)
    } else {
        launch::starter(&args)
    };
    std::process::exit(code);
}
