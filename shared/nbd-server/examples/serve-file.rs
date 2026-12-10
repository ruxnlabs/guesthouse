//! `serve-file FILE FD`: serves FILE as a disk of 512-byte blocks on the connected socket at FD,
//! which the caller leaves open, until the client goes. For trying a client by hand.

use guesthouse_nbd_server::{BlockDevice, BlockError, serve};
use std::fs::{File, OpenOptions};
use std::os::fd::FromRawFd;
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;

struct FileDisk(File, u64);

fn failed(error: std::io::Error) -> BlockError {
    BlockError::Failed(error.to_string())
}

impl BlockDevice for FileDisk {
    fn block_size(&self) -> u32 {
        512
    }

    fn blocks(&self) -> u64 {
        self.1 / 512
    }

    fn read(&self, lba: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        self.0.read_exact_at(buffer, lba * 512).map_err(failed)
    }

    fn write(&self, lba: u64, buffer: &[u8]) -> Result<(), BlockError> {
        self.0.write_all_at(buffer, lba * 512).map_err(failed)
    }

    fn flush(&self) -> Result<(), BlockError> {
        self.0.sync_data().map_err(failed)
    }
}

fn main() {
    let arguments: Vec<String> = std::env::args().collect();
    let [_, path, fd] = &arguments[..] else {
        eprintln!("usage: serve-file FILE FD");
        std::process::exit(2);
    };
    let file = OpenOptions::new().read(true).write(true).open(path).expect("the file opens");
    let size = file.metadata().expect("the file has a size").len();
    // SAFETY: the caller left a connected socket open at this number for this program alone.
    let stream = unsafe { UnixStream::from_raw_fd(fd.parse().expect("a number")) };
    let reader = stream.try_clone().expect("the socket can be read and written");
    let ended = serve(reader, stream, &FileDisk(file, size));
    eprintln!("serve-file: {ended:?}");
}
