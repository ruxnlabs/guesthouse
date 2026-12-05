//! Serves a file as an iSCSI disk on 127.0.0.1, to try an initiator against the target by hand:
//!
//!     cargo run -p guesthouse-iscsi-target --example serve-file -- FILE PORT [USER SECRET] [--read-only]
//!
//! The file's length must be a whole number of 512-byte blocks. The target's name is
//! `iqn.2026-12.com.ruxn.guesthouse:file`. CHAP's challenges here come from the clock, which is
//! fine for a try on one's own machine and nothing else.

use guesthouse_iscsi_target::{BlockDevice, BlockError, Chap, Config, serve};
use std::fs::{File, OpenOptions};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const BLOCK: u32 = 512;

struct FileDisk {
    file: File,
    blocks: u64,
    read_only: bool,
    read: AtomicU64,
    written: AtomicU64,
}

#[cfg(windows)]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut done = 0;
    while done < buffer.len() {
        let got = file.seek_read(&mut buffer[done..], offset + done as u64)?;
        if got == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        done += got;
    }
    Ok(())
}

#[cfg(windows)]
fn write_at(file: &File, buffer: &[u8], offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut done = 0;
    while done < buffer.len() {
        done += file.seek_write(&buffer[done..], offset + done as u64)?;
    }
    Ok(())
}

#[cfg(unix)]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buffer, offset)
}

#[cfg(unix)]
fn write_at(file: &File, buffer: &[u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, buffer, offset)
}

impl BlockDevice for FileDisk {
    fn block_size(&self) -> u32 {
        BLOCK
    }

    fn blocks(&self) -> u64 {
        self.blocks
    }

    fn read(&self, lba: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        self.read.fetch_add(buffer.len() as u64, Ordering::Relaxed);
        read_at(&self.file, buffer, lba * BLOCK as u64).map_err(|error| BlockError::Failed(error.to_string()))
    }

    fn write(&self, lba: u64, buffer: &[u8]) -> Result<(), BlockError> {
        if self.read_only {
            return Err(BlockError::Refused);
        }
        self.written.fetch_add(buffer.len() as u64, Ordering::Relaxed);
        write_at(&self.file, buffer, lba * BLOCK as u64)
            .map_err(|error| BlockError::Failed(error.to_string()))
    }

    fn flush(&self) -> Result<(), BlockError> {
        self.file.sync_data().map_err(|error| BlockError::Failed(error.to_string()))
    }
}

fn clock_bytes(buffer: &mut [u8]) {
    let mut state = SystemTime::now().duration_since(UNIX_EPOCH).map_or(1, |time| time.as_nanos() as u64) | 1;
    for byte in buffer {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *byte = state as u8;
    }
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let read_only = args.iter().any(|arg| arg == "--read-only");
    let args: Vec<&String> = args.iter().filter(|arg| *arg != "--read-only").collect();
    let (Some(path), Some(port)) = (args.first(), args.get(1)) else {
        eprintln!("usage: serve-file FILE PORT [USER SECRET] [--read-only]");
        std::process::exit(2);
    };
    let chap = match (args.get(2), args.get(3)) {
        (Some(user), Some(secret)) => {
            Some(Chap { user: user.to_string(), secret: secret.as_bytes().to_vec() })
        }
        _ => None,
    };
    let file = OpenOptions::new().read(true).write(!read_only).open(path)?;
    let length = file.metadata()?.len();
    let disk = FileDisk {
        file,
        blocks: length / BLOCK as u64,
        read_only,
        read: AtomicU64::new(0),
        written: AtomicU64::new(0),
    };
    let address = format!("127.0.0.1:{port}");
    let config = Config {
        target_name: "iqn.2026-12.com.ruxn.guesthouse:file".into(),
        address: address.clone(),
        serial: "file0001".into(),
        id: 0x5eed_0001,
        chap,
        random: clock_bytes,
    };
    let listener = TcpListener::bind(&address)?;
    println!("serving {path} ({} blocks) on {address} as {}", disk.blocks, config.target_name);
    for stream in listener.incoming() {
        let stream = stream?;
        let peer = stream.peer_addr()?;
        stream.set_nodelay(true)?;
        let ended = serve(stream.try_clone()?, stream, &disk, &config);
        println!(
            "{peer}: {ended:?}; read {} bytes, written {} so far",
            disk.read.load(Ordering::Relaxed),
            disk.written.load(Ordering::Relaxed)
        );
    }
    Ok(())
}
