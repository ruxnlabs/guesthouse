// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Hexadecimal policy keys. Logging is bounded per outcome and key, even
//! when an entry changes between forwarded and refused after a reload.
use crate::proto::*;
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Clone, Copy, Debug, Hash, Eq, PartialEq)]
pub enum Kind {
    Ioctl,
    Ctrl,
    Class,
    Memclass,
    Uvm,
    Emuctrl,
    Limit,
    Client,
    Card,
    Size,
    Question,
}
impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Ioctl => "ioctl",
            Self::Ctrl | Self::Emuctrl => "ctrl",
            Self::Class => "class",
            Self::Memclass => "memclass",
            Self::Uvm => "uvm",
            Self::Limit => "limit",
            Self::Client => "client of another",
            Self::Card => "another card",
            Self::Size => "size of ctrl",
            Self::Question => "question in ctrl",
        }
    }
}

#[derive(Default)]
pub struct AllowSet(HashSet<(Kind, u32)>);
impl AllowSet {
    pub fn parse(text: &str) -> Self {
        let entries = text
            .lines()
            .filter_map(|line| {
                let mut words = line.split_ascii_whitespace();
                let kind = match words.next()? {
                    "ioctl" => Kind::Ioctl,
                    "ctrl" => Kind::Ctrl,
                    "class" => Kind::Class,
                    "memclass" => Kind::Memclass,
                    "uvm" => Kind::Uvm,
                    "emuctrl" => Kind::Emuctrl,
                    "limit" => Kind::Limit,
                    "client" => Kind::Client,
                    _ => return None,
                };
                let n = words.next()?;
                let n = n.strip_prefix("0x").or_else(|| n.strip_prefix("0X")).unwrap_or(n);
                Some((kind, u32::from_str_radix(n, 16).ok()?))
            })
            .collect();
        Self(entries)
    }
    pub fn has(&self, k: Kind, v: u32) -> bool {
        self.0.contains(&(k, v))
    }
}

pub struct Policy {
    pub allow: AllowSet,
    pub log: File,
    path: PathBuf,
    modified: Option<SystemTime>,
    seen: HashSet<(&'static str, Kind, u32)>,
    refused: Vec<String>,
}

impl Policy {
    pub fn open(path: &Path, log: File) -> io::Result<Self> {
        let mut policy = Self {
            allow: AllowSet::default(),
            path: path.into(),
            log,
            modified: None,
            seen: HashSet::new(),
            refused: Vec::new(),
        };
        policy.reload()?;
        Ok(policy)
    }
    pub fn reload(&mut self) -> io::Result<()> {
        let mut f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path)?;
        let meta = f.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::other("allow-list must be a regular file"));
        }
        let when = meta.modified()?;
        if self.modified != Some(when) {
            let mut text = String::new();
            f.read_to_string(&mut text)?;
            self.allow = AllowSet::parse(&text);
            self.modified = Some(when);
        }
        Ok(())
    }
    pub fn note(&mut self, outcome: &'static str, k: Kind, v: u32) {
        if self.seen.len() >= 32768 || !self.seen.insert((outcome, k, v)) {
            return;
        }
        let mut line = format!("{outcome} {} {v:#x}", k.label());
        let _ = writeln!(self.log, "{line}");
        if matches!(outcome, "REFUSED" | "OVER") {
            if self.refused.len() < NVFWD_REFUSED_MAX - 1 {
                line.truncate(NVFWD_REFUSED_LINE - 1);
                self.refused.push(line)
            } else if self.refused.len() == NVFWD_REFUSED_MAX - 1 {
                self.refused.push(NVFWD_REFUSED_FULL.into());
            }
        }
    }
    pub fn allowed(&mut self, k: Kind, v: u32) -> bool {
        let ok = self.allow.has(k, v);
        self.note(if ok { "FORWARD" } else { "REFUSED" }, k, v);
        ok
    }
    pub fn refused(&self, out: &mut [u8]) -> i32 {
        let mut used = 0;
        for l in &self.refused {
            let end = used + l.len();
            if end + 1 >= out.len() {
                break;
            }
            out[used..end].copy_from_slice(l.as_bytes());
            out[end] = b'\n';
            used = end + 1;
        }
        if used < out.len() {
            out[used] = 0
        }
        used as i32
    }
}
