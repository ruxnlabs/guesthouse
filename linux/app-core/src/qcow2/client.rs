//! The NBD client's abstract address stays reserved until the last copy of the descriptor
//! closes, including in another mount or network namespace. The client never listens.
//! The cleanup check needs neither the jailed VMM's /proc entries nor an extra inherited fd.

use crate::random::random_hex;
use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
use std::io;
use std::os::fd::OwnedFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn scope(processes: &Path) -> io::Result<String> {
    let ns = processes.join("self/ns");
    let pid = ns.join("pid").metadata()?.ino();
    let net = ns.join("net").metadata()?.ino();
    Ok(format!("gh-nbd-{pid}-{net}-"))
}

fn reserve(name: &str) -> io::Result<OwnedFd> {
    let fd = net::socket_with(AddressFamily::UNIX, SocketType::STREAM, SocketFlags::CLOEXEC, None)?;
    net::bind(&fd, &SocketAddrUnix::new_abstract_name(name.as_bytes())?)?;
    Ok(fd)
}

pub(super) fn connect(socket: &Path) -> io::Result<UnixStream> {
    let name = format!("{}{}", scope(Path::new("/proc"))?, random_hex::<16>());
    let client = reserve(&name)?;
    net::connect(&client, &SocketAddrUnix::new(socket)?)?;
    Ok(client.into())
}

/// Take the name from the actual socket that will be handed to the VMM.
pub(super) fn note(folder: &Path, client: &UnixStream) -> io::Result<PathBuf> {
    let address = client.local_addr()?;
    let name = address
        .as_abstract_name()
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .ok_or_else(|| io::Error::other("Missing disk client address."))?;
    Ok(folder.join(name))
}

pub(super) fn check_closed(processes: &Path, note: &Path) -> io::Result<()> {
    // A different PID namespace cannot verify the server. In a different network namespace
    // bind would succeed even while the VM in the original one still uses the disk.
    let prefix = scope(processes)?;
    let name = note.file_name().and_then(|word| word.to_str()).unwrap_or_default();
    if !name
        .strip_prefix(&prefix)
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(io::Error::other(
            "Cannot verify the storage daemon's PID and network namespaces. Close it in the Guesthouse instance that started it.",
        ));
    }
    // Give a simultaneous fork time to close its copy at exec. Only a successful bind
    // proves that *all* copies are gone, even after shutdown or the death of the VM's parent.
    let end = Instant::now() + Duration::from_millis(200);
    loop {
        match reserve(name) {
            Ok(_) => return Ok(()),
            Err(why) if why.kind() == io::ErrorKind::AddrInUse => {
                if Instant::now() >= end {
                    return Err(io::Error::other(
                        "A VM is still connected to this disk. Stop it in the Guesthouse instance that started it.",
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(why) => return Err(io::Error::other(format!("Cannot check the disk connection: {why}"))),
        }
    }
}
