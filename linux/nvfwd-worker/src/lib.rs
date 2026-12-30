// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Out-of-process NVIDIA RM/UVM forwarding for Linux guests.
#![cfg(target_os = "linux")]

mod accounting;
mod allow;
mod bounce;
mod callrate;
mod clients;
mod fds;
mod forward;
mod jail;
mod maps;
mod memory;
mod objects;
pub mod proto;
mod rmargs;
mod runs;
mod sensors;
mod server;
mod show;
pub mod tables;
#[cfg(test)]
mod tests;
mod wake;
mod window;

use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

pub const WORKER_NAME: &str = "guesthouse-nvfwd-worker";
pub const HELP: &str = "guesthouse-nvfwd-worker --sock PATH --allow PATH --log PATH [options]
  --sock, --socket PATH       Unix socket for the VMM
  --allow PATH                Hexadecimal call allow-list
  --log PATH                  First-seen calls log
  --card DOMAIN:BUS:DEV.FN    PCI address of the selected card
  --card-minor N              Device minor (default 0)
  --render-node PATH          DRM render node for this card
  --show PREFIX|SOCK          Publish frames to the forwarded viewer
  --sensord PATH              Optional nvfwd-sensord executable
  --max-vram BYTES            Video allocation limit (8 GiB)
  --max-sysmem BYTES          System allocation limit (8 GiB)
  --max-uvm BYTES             UVM mapping limit (32 GiB)
  --max-objects N             RM object limit (65536)
  --max-maps N                Live mapping limit (7168)
  --max-call-rate N           Calls per second (20000, 0 disables)
  --max-call-burst N          Burst allowance (200000)
  --nogpu [0|1]               Use in-memory test devices
  --trace [0|1]               Log timings and resource usage
  --detached, --no-pdeathsig  Keep running if the parent exits
  --require-sandbox 0|1       Require Landlock in addition to seccomp (default 1)
  --help, --version";

/// An error that says which file it's about.
fn about(path: &Path) -> impl Fn(io::Error) -> io::Error {
    move |e| io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

#[derive(Clone, Debug)]
pub struct Config {
    pub sock: PathBuf,
    pub allow: PathBuf,
    pub log: PathBuf,
    pub card: Option<String>,
    pub card_minor: u32,
    pub render_node: Option<PathBuf>,
    pub show: Option<PathBuf>,
    pub sensord: Option<PathBuf>,
    pub max_vram: u64,
    pub max_sysmem: u64,
    pub max_uvm: u64,
    pub max_objects: u32,
    pub max_maps: u32,
    pub max_call_rate: u32,
    pub max_call_burst: u32,
    pub nogpu: bool,
    pub trace: bool,
    pub detached: bool,
    pub require_sandbox: bool,
    win_size: u64,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            sock: PathBuf::new(),
            allow: PathBuf::new(),
            log: PathBuf::new(),
            card: None,
            card_minor: 0,
            render_node: None,
            show: None,
            sensord: None,
            max_vram: objects::DEFAULT_MAX_VRAM,
            max_sysmem: objects::DEFAULT_MAX_SYSMEM,
            max_uvm: maps::DEFAULT_MAX_UVM,
            max_objects: objects::DEFAULT_MAX_OBJECTS,
            max_maps: maps::DEFAULT_MAX_MAPS,
            max_call_rate: callrate::DEFAULT_MAX_CALL_RATE,
            max_call_burst: callrate::DEFAULT_MAX_CALL_BURST,
            nogpu: false,
            trace: false,
            detached: false,
            require_sandbox: true,
            win_size: proto::NVFWD_DEFAULT_WIN_SIZE,
        }
    }
}

impl Config {
    fn card_path(&self) -> String {
        format!("/dev/nvidia{}", self.card_minor)
    }
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut cfg = Self::default();
        let mut args = args.into_iter().peekable();
        while let Some(flag) = args.next() {
            if matches!(flag.as_str(), "--detached" | "--no-pdeathsig") {
                cfg.detached = true;
                continue;
            }
            let optional = matches!(flag.as_str(), "--nogpu" | "--trace");
            let value = if optional && args.peek().is_none_or(|s| s.starts_with("--")) {
                "1".into()
            } else {
                args.next()
                    .filter(|v| !v.is_empty() && !v.starts_with("--"))
                    .ok_or_else(|| format!("missing value for {flag}"))?
            };
            let invalid = || format!("invalid {flag} value {value}");
            let boolean = || match value.as_str() {
                "1" => Ok(true),
                "0" => Ok(false),
                _ => Err(invalid()),
            };
            let count = || value.parse::<u32>().map_err(|_| invalid());
            let bytes = || value.parse::<u64>().map_err(|_| invalid());
            match flag.as_str() {
                "--sock" | "--socket" => cfg.sock = value.into(),
                "--log" => cfg.log = value.into(),
                "--allow" => cfg.allow = value.into(),
                "--card" => cfg.card = Some(fds::pci_address(&value).map_err(|_| invalid())?),
                "--card-minor" => cfg.card_minor = count()?,
                "--render-node" => cfg.render_node = Some(value.into()),
                "--show" => cfg.show = Some(value.into()),
                "--sensord" => cfg.sensord = Some(value.into()),
                "--max-vram" => cfg.max_vram = bytes()?,
                "--max-sysmem" => cfg.max_sysmem = bytes()?,
                "--max-uvm" => cfg.max_uvm = bytes()?,
                "--max-maps" => cfg.max_maps = count()?,
                "--max-objects" => cfg.max_objects = count()?,
                "--max-call-rate" => cfg.max_call_rate = count()?,
                "--max-call-burst" => cfg.max_call_burst = count()?,
                "--nogpu" => cfg.nogpu = boolean()?,
                "--trace" => cfg.trace = boolean()?,
                "--require-sandbox" => cfg.require_sandbox = boolean()?,
                _ => return Err(format!("unknown option {flag}")),
            }
        }
        if [&cfg.sock, &cfg.allow, &cfg.log].iter().any(|p| p.as_os_str().is_empty()) {
            return Err("--sock, --allow and --log are required".into());
        }
        if cfg.max_maps as usize >= maps::MAX_RANGES {
            return Err(format!("--max-maps must be below {}", maps::MAX_RANGES));
        }
        Ok(cfg)
    }

    fn discover_render_node(&mut self) {
        if self.nogpu || self.show.is_none() || self.render_node.is_some() {
            return;
        }
        for id in 128..136 {
            let mut path = PathBuf::from(format!("/sys/class/drm/renderD{id}/device"));
            if self.card.is_none() {
                path.push("driver")
            }
            if let Ok(target) = path.read_link()
                && target.file_name().and_then(|p| p.to_str())
                    == Some(self.card.as_deref().unwrap_or("nvidia"))
            {
                self.render_node = Some(format!("/dev/dri/renderD{id}").into());
                break;
            }
        }
    }

    /// What a guest can do without, and why it has to here.
    fn leave_out(&mut self, abi: u32) {
        if self.sensord.is_some() && !jail::can_confine_sensors(self.require_sandbox, abi) {
            self.sensord = None;
            eprintln!(
                "nvfwd starts without the card's sensor readings, as this kernel can't keep the program that \
                 reads them to itself. Linux 6.12 and newer can."
            );
        }
        if let Some(node) = self.render_node.take_if(|node| matches!(node.try_exists(), Ok(false))) {
            eprintln!("nvfwd can't show the guest's frames: there is no {}", node.display());
        }
    }

    fn prepare_paths(&mut self) -> io::Result<()> {
        if self.nogpu {
            return Ok(());
        }
        // SAFETY: this reads the current effective uid.
        if unsafe { libc::geteuid() } == 0 {
            return Err(io::Error::other("nvfwd cannot use the GPU as root"));
        }
        self.discover_render_node();
        self.leave_out(guesthouse_jail::landlock::abi());
        if let Some(node) = &mut self.render_node {
            *node = node.canonicalize().map_err(about(node))?;
            let m = node.metadata().map_err(about(node))?;
            if !m.file_type().is_char_device() || libc::major(m.rdev()) != 226 || libc::minor(m.rdev()) < 128
            {
                return Err(io::Error::other("--render-node must name a DRM render device"));
            }
        }
        // A missing optional daemon yields an empty page. A directory must
        // never turn a single executable grant into a recursive grant.
        if let Some(path) = &mut self.sensord {
            if path.is_file() {
                *path = path.canonicalize().map_err(about(path))?
            } else {
                self.sensord = None
            }
        }
        Ok(())
    }
}

/// Where whoever started the worker is told that it's ready, if they asked with
/// `GUESTHOUSE_READY_ON_STDIN`. Standard input is `/dev/null` from then on.
fn ready_socket() -> io::Result<Option<File>> {
    if std::env::var_os("GUESTHOUSE_READY_ON_STDIN").is_none() {
        return Ok(None);
    }
    let ready = io::stdin().as_fd().try_clone_to_owned()?;
    let nothing = File::open("/dev/null")?;
    // SAFETY: both descriptors are open, and no other thread runs yet.
    if unsafe { libc::dup2(nothing.as_raw_fd(), libc::STDIN_FILENO) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(ready.into()))
}

/// Serve one VM, terminating when its proxy shuts down or disconnects. What went wrong is on standard
/// error by the time the ready socket closes, as whoever waits on that looks there next.
pub fn run(cfg: Config) -> ExitCode {
    let mut ready = None;
    let result = ready_socket().and_then(|socket| {
        ready = socket;
        serve(cfg, &mut ready)
    });
    if let Err(e) = result {
        eprintln!("{WORKER_NAME}: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn serve(mut cfg: Config, ready: &mut Option<File>) -> io::Result<()> {
    jail::signals(cfg.detached)?;
    cfg.prepare_paths()?;
    // SAFETY: startup is single-threaded. The private staging directory
    // needs owner search permission until its socket is published.
    unsafe {
        libc::umask(0o077);
    }
    let listener = jail::bind(&cfg.sock).map_err(about(&cfg.sock))?;
    jail::monitor(listener.as_raw_fd());
    if cfg.sensord.is_some() && !cfg.nogpu {
        // Enter the outer Landlock signal/abstract-socket scope domain BEFORE spawning
        // `nvfwd-sensord` so both processes share one external scope boundary while the worker
        // can still signal/reap its own sensor child via `pidfd_send_signal` & `PDEATHSIG`.
        jail::isolate_scopes(cfg.require_sandbox)?;
    }
    let worker = server::Prepared::new(cfg.clone())?;
    jail::confine(&cfg)?;
    if let Some(mut ready) = ready.take() {
        ready.write_all(b"\n")?;
    }
    let result = (|| {
        let (stream, _) = listener.accept()?;
        jail::monitor(stream.as_raw_fd());
        worker.serve(stream)
    })();
    jail::monitor(-1);
    if jail::stopping() { Ok(()) } else { result }
}
