// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Multiplexed Kosm-Bus stream bridge (`share-stream.sock` <-> `share.sock`) for Windows shared
//! folders. Allows Windows WebClient to reach the confined `guesthouse-share` server in NAT,
//! Bridged, and Offline networking modes without relying on `10.0.2.4:80` NAT guestfwd.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// Windows guest loopback port where `[GhShareBridge]` exposes the Kosm-Bus share tunnel.
#[cfg(test)]
const GUEST_LOOPBACK_PORT: u16 = 41980;
/// Kosm-Bus stream channel 5 socket file inside `<run_dir>`.
pub const SHARE_STREAM_SOCKET: &str = "share-stream.sock";

pub const FRAME_OPEN: u8 = 1;
pub const FRAME_DATA: u8 = 2;
pub const FRAME_CLOSE: u8 = 3;
pub const FRAME_RESET: u8 = 4;
pub const FRAME_PING: u8 = 5;
pub const FRAME_PONG: u8 = 6;

const HEADER_LEN: usize = 9;
const MAX_PAYLOAD_LEN: usize = 256 * 1024;
const READ_CHUNK_LEN: usize = 64 * 1024;
const MAX_MUX_CONNS: usize = 64;
const RETRY_POLL: Duration = Duration::from_millis(100);
const IO_TIMEOUT: Duration = Duration::from_millis(200);

/// Owns the background `share-stream.sock` bridge loop; stops it cleanly on drop.
pub(super) struct BridgeGuard {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for BridgeGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

pub(super) fn start(run_dir: &Path, share_sock: PathBuf) -> BridgeGuard {
    let stream_sock = run_dir.join(SHARE_STREAM_SOCKET);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handle = thread::Builder::new()
        .name("gh-share-bridge".into())
        .spawn(move || run_loop(&stream_sock, &share_sock, &stop_bg))
        .ok();
    BridgeGuard { stop, handle }
}

fn run_loop(stream_sock: &Path, share_sock: &Path, stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        match UnixStream::connect(stream_sock) {
            Ok(stream) => {
                let _ = serve_stream(stream, share_sock, stop);
            }
            Err(_) => {
                thread::sleep(RETRY_POLL);
            }
        }
    }
}

pub(crate) fn write_frame(out: &mut impl Write, kind: u8, conn_id: u32, payload: &[u8]) -> io::Result<()> {
    let mut hdr = [0u8; HEADER_LEN];
    hdr[0] = kind;
    hdr[1..5].copy_from_slice(&conn_id.to_le_bytes());
    hdr[5..9].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    out.write_all(&hdr)?;
    if !payload.is_empty() {
        out.write_all(payload)?;
    }
    out.flush()
}

fn read_exact_stoppable(stream: &mut UnixStream, buf: &mut [u8], stop: &AtomicBool) -> io::Result<bool> {
    let mut off = 0;
    while off < buf.len() {
        if stop.load(Ordering::Acquire) {
            return Ok(false);
        }
        match stream.read(&mut buf[off..]) {
            Ok(0) => return Ok(false),
            Ok(n) => off += n,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

/// Bridges multiplexed guest connections arriving on `stream` to local connections on `share_sock`.
pub(crate) fn serve_stream(mut stream: UnixStream, share_sock: &Path, stop: &AtomicBool) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let writer = Arc::new(Mutex::new(stream.try_clone()?));
    let conns: Arc<Mutex<HashMap<u32, UnixStream>>> = Arc::new(Mutex::new(HashMap::new()));
    let mut hdr = [0u8; HEADER_LEN];
    let mut payload = Vec::new();

    let result = (|| -> io::Result<()> {
        loop {
            if !read_exact_stoppable(&mut stream, &mut hdr, stop)? {
                return Ok(());
            }
            let kind = hdr[0];
            let conn_id = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]);
            let len = u32::from_le_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as usize;
            if len > MAX_PAYLOAD_LEN {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "oversize share bridge frame"));
            }
            payload.resize(len, 0);
            if len > 0 && !read_exact_stoppable(&mut stream, &mut payload, stop)? {
                return Ok(());
            }
            match kind {
                FRAME_OPEN => {
                    let can_open = {
                        let map = conns.lock().unwrap_or_else(|e| e.into_inner());
                        map.len() < MAX_MUX_CONNS && !map.contains_key(&conn_id)
                    };
                    if !can_open {
                        send_locked(&writer, FRAME_RESET, conn_id, &[])?;
                        continue;
                    }
                    let Ok(target) = UnixStream::connect(share_sock) else {
                        send_locked(&writer, FRAME_RESET, conn_id, &[])?;
                        continue;
                    };
                    let _ = target.set_write_timeout(Some(Duration::from_secs(30)));
                    let Ok(mut target_rx) = target.try_clone() else {
                        send_locked(&writer, FRAME_RESET, conn_id, &[])?;
                        continue;
                    };
                    conns.lock().unwrap_or_else(|e| e.into_inner()).insert(conn_id, target);
                    let writer_bg = Arc::clone(&writer);
                    let conns_bg = Arc::clone(&conns);
                    if thread::Builder::new()
                        .name(format!("gh-share-{conn_id}"))
                        .spawn(move || {
                            let mut buf = vec![0u8; READ_CHUNK_LEN];
                            loop {
                                match target_rx.read(&mut buf) {
                                    Ok(0) => {
                                        let _ = send_locked(&writer_bg, FRAME_CLOSE, conn_id, &[]);
                                        break;
                                    }
                                    Ok(n) => {
                                        if send_locked(&writer_bg, FRAME_DATA, conn_id, &buf[..n]).is_err() {
                                            break;
                                        }
                                    }
                                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                                    Err(_) => {
                                        let _ = send_locked(&writer_bg, FRAME_RESET, conn_id, &[]);
                                        break;
                                    }
                                }
                            }
                            conns_bg.lock().unwrap_or_else(|e| e.into_inner()).remove(&conn_id);
                        })
                        .is_err()
                    {
                        if let Some(s) = conns.lock().unwrap_or_else(|e| e.into_inner()).remove(&conn_id) {
                            let _ = s.shutdown(Shutdown::Both);
                        }
                        send_locked(&writer, FRAME_RESET, conn_id, &[])?;
                    }
                }
                FRAME_DATA => {
                    let target = conns
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&conn_id)
                        .and_then(|s| s.try_clone().ok());
                    let Some(mut target) = target else {
                        send_locked(&writer, FRAME_RESET, conn_id, &[])?;
                        continue;
                    };
                    if target.write_all(&payload).is_err() {
                        if let Some(s) = conns.lock().unwrap_or_else(|e| e.into_inner()).remove(&conn_id) {
                            let _ = s.shutdown(Shutdown::Both);
                        }
                        send_locked(&writer, FRAME_RESET, conn_id, &[])?;
                    }
                }
                FRAME_CLOSE => {
                    if let Some(s) = conns.lock().unwrap_or_else(|e| e.into_inner()).get(&conn_id) {
                        let _ = s.shutdown(Shutdown::Write);
                    }
                }
                FRAME_RESET => {
                    if let Some(s) = conns.lock().unwrap_or_else(|e| e.into_inner()).remove(&conn_id) {
                        let _ = s.shutdown(Shutdown::Both);
                    }
                }
                FRAME_PING => {
                    send_locked(&writer, FRAME_PONG, 0, &[])?;
                }
                FRAME_PONG => {}
                _ => {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown share bridge frame"));
                }
            }
        }
    })();

    for (_, s) in conns.lock().unwrap_or_else(|e| e.into_inner()).drain() {
        let _ = s.shutdown(Shutdown::Both);
    }
    result
}

fn send_locked(writer: &Mutex<UnixStream>, kind: u8, conn_id: u32, payload: &[u8]) -> io::Result<()> {
    let mut guard = writer.lock().unwrap_or_else(|e| e.into_inner());
    write_frame(&mut *guard, kind, conn_id, payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use guesthouse_share_core::{Access, Share, serve_listener};
    use std::os::unix::net::UnixListener;

    fn read_frame(stream: &mut UnixStream) -> (u8, u32, Vec<u8>) {
        let mut hdr = [0u8; HEADER_LEN];
        stream.read_exact(&mut hdr).unwrap();
        let kind = hdr[0];
        let conn_id = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]);
        let len = u32::from_le_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as usize;
        let mut data = vec![0u8; len];
        if len > 0 {
            stream.read_exact(&mut data).unwrap();
        }
        (kind, conn_id, data)
    }

    #[test]
    fn multiplexed_bridge_serves_concurrent_webdav_requests_without_nat() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let root = tmp.path().join("shared");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("hello.txt"), b"hello-over-kosm-bus").unwrap();

        let share_sock = tmp.path().join("share.sock");
        let listener = UnixListener::bind(&share_sock).unwrap();
        let key = "0123456789abcdef0123456789abcdef";
        let share = Share::new(&root, key, Access::ReadWrite).unwrap();
        thread::spawn(move || {
            let _ = serve_listener(share, &listener);
        });

        let (bridge_side, mut guest_side) = UnixStream::pair().unwrap();
        guest_side.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let share_sock_bg = share_sock.clone();
        let bridge_thread = thread::spawn(move || {
            let _ = serve_stream(bridge_side, &share_sock_bg, &stop_bg);
        });

        // 1. Ping/Pong liveness check.
        write_frame(&mut guest_side, FRAME_PING, 0, &[]).unwrap();
        assert_eq!(read_frame(&mut guest_side), (FRAME_PONG, 0, Vec::new()));

        // 2. Open two concurrent connections: conn 1 reads hello.txt, conn 2 writes new.txt.
        write_frame(&mut guest_side, FRAME_OPEN, 1, &[]).unwrap();
        write_frame(&mut guest_side, FRAME_OPEN, 2, &[]).unwrap();
        let get_req = format!(
            "GET /{key}/hello.txt HTTP/1.1\r\nHost: 127.0.0.1:{GUEST_LOOPBACK_PORT}\r\nConnection: close\r\n\r\n"
        );
        let put_body = b"written-offline";
        let put_req = format!(
            "PUT /{key}/new.txt HTTP/1.1\r\nHost: 127.0.0.1:{GUEST_LOOPBACK_PORT}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            put_body.len()
        );
        write_frame(&mut guest_side, FRAME_DATA, 1, get_req.as_bytes()).unwrap();
        write_frame(&mut guest_side, FRAME_DATA, 2, put_req.as_bytes()).unwrap();
        write_frame(&mut guest_side, FRAME_DATA, 2, put_body).unwrap();

        let mut resp1 = Vec::new();
        let mut resp2 = Vec::new();
        let mut closed1 = false;
        let mut closed2 = false;
        while !(closed1 && closed2) {
            let (kind, id, data) = read_frame(&mut guest_side);
            match (id, kind) {
                (1, FRAME_DATA) => resp1.extend_from_slice(&data),
                (1, FRAME_CLOSE) => closed1 = true,
                (2, FRAME_DATA) => resp2.extend_from_slice(&data),
                (2, FRAME_CLOSE) => closed2 = true,
                other => panic!("unexpected frame {other:?}"),
            }
        }
        let s1 = String::from_utf8_lossy(&resp1);
        let s2 = String::from_utf8_lossy(&resp2);
        assert!(s1.contains("200 OK") && s1.contains("hello-over-kosm-bus"), "{s1}");
        assert!(s2.contains("201 Created") || s2.contains("204 No Content"), "{s2}");
        assert_eq!(std::fs::read(root.join("new.txt")).unwrap(), put_body);

        // 3. Shutdown cleanly.
        stop.store(true, Ordering::Release);
        drop(guest_side);
        bridge_thread.join().unwrap();
    }
}
