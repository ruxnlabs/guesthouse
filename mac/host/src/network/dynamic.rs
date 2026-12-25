// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Dynamic live `hostfwd` control over `<run_dir>/net-ctl.sock` (`FCTL` v1 + `SCM_RIGHTS`)
//! and guest listening-port auto-forwarding.

use crate::network::{MIN_HOST_PORT, NetworkMode, PortForward, Protocol, normalize, validate};
use crate::{guest_channel, store, vmm};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, UdpSocket};
use std::os::fd::{AsRawFd, IntoRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub const NET_CTL_SOCK: &str = "net-ctl.sock";
const AUTO_FORWARDS_FILE: &str = "auto-forwards.json";

const FWD_CTL_MAGIC: u32 = u32::from_le_bytes(*b"FCTL");
const FWD_CTL_VERSION: u16 = 1;
const FWD_CTL_OP_ADD: u16 = 1;
const FWD_CTL_OP_REMOVE: u16 = 2;
const FWD_CTL_STATUS_OK: u16 = 1;
const FRAME_BYTES: usize = 32;
const CTL_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
struct AutoForwardState {
    forwards: Vec<PortForward>,
}

fn encode_req(op: u16, udp: bool, host_port: u16, guest_port: u16, seq: u64) -> [u8; FRAME_BYTES] {
    let mut out = [0u8; FRAME_BYTES];
    out[0..4].copy_from_slice(&FWD_CTL_MAGIC.to_le_bytes());
    out[4..6].copy_from_slice(&FWD_CTL_VERSION.to_le_bytes());
    out[6..8].copy_from_slice(&op.to_le_bytes());
    out[8] = u8::from(udp);
    out[10..12].copy_from_slice(&host_port.to_le_bytes());
    out[12..14].copy_from_slice(&guest_port.to_le_bytes());
    out[16..24].copy_from_slice(&seq.to_le_bytes());
    out
}

fn decode_rep(raw: &[u8; FRAME_BYTES]) -> Result<(u16, u16), String> {
    let magic = u32::from_le_bytes(raw[0..4].try_into().unwrap());
    let version = u16::from_le_bytes(raw[4..6].try_into().unwrap());
    let status = u16::from_le_bytes(raw[6..8].try_into().unwrap());
    let errno = i32::from_le_bytes(raw[8..12].try_into().unwrap());
    let host_port = u16::from_le_bytes(raw[14..16].try_into().unwrap());
    let guest_port = u16::from_le_bytes(raw[16..18].try_into().unwrap());
    if magic != FWD_CTL_MAGIC || version != FWD_CTL_VERSION {
        return Err("Invalid net-ctl.sock reply header.".into());
    }
    if status != FWD_CTL_STATUS_OK {
        let io_err = io::Error::from_raw_os_error(if errno != 0 { errno } else { libc::EIO });
        return Err(format!("net-helper refused dynamic port forward: {io_err}"));
    }
    Ok((host_port, guest_port))
}

fn send_frame(stream: &UnixStream, frame: &[u8; FRAME_BYTES], fd: Option<RawFd>) -> io::Result<()> {
    let mut iov = libc::iovec { iov_base: frame.as_ptr().cast_mut().cast(), iov_len: frame.len() };
    let mut ctrl = [0u64; 8];
    // SAFETY: zero-initialized `msghdr` populated with valid stack buffers.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    if let Some(raw_fd) = fd {
        // SAFETY: pure size calculation for 1 `c_int`.
        let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) } as usize;
        msg.msg_control = ctrl.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        // SAFETY: `ctrl` is 8-byte aligned and sized >= `space`.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as _;
            std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<libc::c_int>(), raw_fd);
        }
    }
    let n = loop {
        // SAFETY: `msg` references live stack buffers.
        let r = unsafe { libc::sendmsg(stream.as_raw_fd(), &raw const msg, 0) };
        if r >= 0 {
            break r as usize;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    };
    if n != frame.len() {
        return Err(io::Error::new(io::ErrorKind::WriteZero, "short write on net-ctl.sock"));
    }
    Ok(())
}

fn recv_frame(stream: &UnixStream) -> io::Result<[u8; FRAME_BYTES]> {
    use std::io::Read;
    let mut buf = [0u8; FRAME_BYTES];
    let mut reader = stream;
    reader.read_exact(&mut buf)?;
    Ok(buf)
}

fn bind_loopback(protocol: Protocol, host_port: u16) -> io::Result<(std::os::fd::OwnedFd, u16)> {
    use std::os::fd::FromRawFd;
    let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, host_port);
    match protocol {
        Protocol::Tcp => {
            let listener = TcpListener::bind(addr)?;
            let port = listener.local_addr()?.port();
            listener.set_nonblocking(true)?;
            // SAFETY: valid socket fd transferred into OwnedFd.
            let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(listener.into_raw_fd()) };
            Ok((fd, port))
        }
        Protocol::Udp => {
            let sock = UdpSocket::bind(addr)?;
            let port = sock.local_addr()?.port();
            sock.set_nonblocking(true)?;
            // SAFETY: valid socket fd transferred into OwnedFd.
            let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(sock.into_raw_fd()) };
            Ok((fd, port))
        }
    }
}

/// Installs a live loopback port forward on a running VM's `net-ctl.sock`.
/// Passing `host_port == 0` binds an ephemeral loopback port and returns it.
pub fn live_add_forward(
    run_dir: &Path,
    protocol: Protocol,
    host_port: u16,
    guest_port: u16,
) -> Result<u16, String> {
    let ctl = run_dir.join(NET_CTL_SOCK);
    if !ctl.exists() {
        return Err("Dynamic port forwarding socket is not available for this VM run.".into());
    }
    let (fwd_fd, bound_port) = bind_loopback(protocol, host_port)
        .map_err(|e| format!("Could not bind 127.0.0.1:{host_port}: {e}"))?;
    let stream = UnixStream::connect(&ctl).map_err(|e| format!("Could not connect to net-ctl.sock: {e}"))?;
    let _ = stream.set_read_timeout(Some(CTL_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CTL_TIMEOUT));
    let req = encode_req(FWD_CTL_OP_ADD, protocol == Protocol::Udp, bound_port, guest_port, 1);
    send_frame(&stream, &req, Some(fwd_fd.as_raw_fd()))
        .map_err(|e| format!("Could not send dynamic forward add: {e}"))?;
    let rep = recv_frame(&stream).map_err(|e| format!("Could not read dynamic forward reply: {e}"))?;
    let (port, _) = decode_rep(&rep)?;
    Ok(port)
}

/// Removes a live loopback port forward from a running VM's `net-ctl.sock`.
pub fn live_remove_forward(
    run_dir: &Path,
    protocol: Protocol,
    host_port: u16,
    guest_port: u16,
) -> Result<(), String> {
    let ctl = run_dir.join(NET_CTL_SOCK);
    if !ctl.exists() {
        return Err("Dynamic port forwarding socket is not available for this VM run.".into());
    }
    let stream = UnixStream::connect(&ctl).map_err(|e| format!("Could not connect to net-ctl.sock: {e}"))?;
    let _ = stream.set_read_timeout(Some(CTL_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CTL_TIMEOUT));
    let req = encode_req(FWD_CTL_OP_REMOVE, protocol == Protocol::Udp, host_port, guest_port, 1);
    send_frame(&stream, &req, None).map_err(|e| format!("Could not send dynamic forward remove: {e}"))?;
    let rep = recv_frame(&stream).map_err(|e| format!("Could not read dynamic forward reply: {e}"))?;
    let _ = decode_rep(&rep)?;
    Ok(())
}

/// Adds a port forward rule to machine `id`, applying it live if the VM is currently running.
pub fn add_forward(machines: &Path, id: &str, rule: PortForward) -> Result<PortForward, Vec<String>> {
    let machine = store::find(machines, id).map_err(|e| vec![e])?;
    if machine.network.mode != NetworkMode::Nat {
        return Err(vec!["Port forwarding only applies when NAT networking is selected.".into()]);
    }
    let mut next = machine.network.clone();
    if next.forwards.contains(&rule) {
        return Err(vec!["That port forward rule already exists.".into()]);
    }
    next.forwards.push(rule.clone());
    let normalized = normalize(next);
    let all = store::list(machines).map(|l| l.machines).unwrap_or_default();
    let others: Vec<(&str, &crate::network::NetworkSettings)> =
        all.iter().filter(|m| m.id != machine.id).map(|m| (m.name.as_str(), &m.network)).collect();
    let problems = validate(&normalized, &others, machine.remote_port);
    if !problems.is_empty() {
        return Err(problems);
    }

    let run_dir = store::run_folder(machines, &machine.id);
    if vmm::live_pid(&run_dir).is_some() && run_dir.join(NET_CTL_SOCK).exists() {
        live_add_forward(&run_dir, rule.protocol, rule.host, rule.guest).map_err(|e| vec![e])?;
    }

    let encoded = serde_json::to_value(&normalized).map_err(|e| vec![e.to_string()])?;
    store::update_settings_json(machines, id, |json| {
        json["network"] = encoded;
        Ok(())
    })
    .map_err(|e| vec![e])?;
    Ok(rule)
}

/// Removes a port forward rule from machine `id`, tearing it down live if the VM is running.
pub fn remove_forward(machines: &Path, id: &str, rule: PortForward) -> Result<(), Vec<String>> {
    let machine = store::find(machines, id).map_err(|e| vec![e])?;
    let mut next = machine.network.clone();
    let before = next.forwards.len();
    next.forwards
        .retain(|r| !(r.protocol == rule.protocol && r.host == rule.host && r.guest == rule.guest));
    if next.forwards.len() == before {
        return Err(vec!["No matching port forward rule was found.".into()]);
    }
    let normalized = normalize(next);

    let run_dir = store::run_folder(machines, &machine.id);
    if vmm::live_pid(&run_dir).is_some() && run_dir.join(NET_CTL_SOCK).exists() {
        let _ = live_remove_forward(&run_dir, rule.protocol, rule.host, rule.guest);
    }

    let encoded = serde_json::to_value(&normalized).map_err(|e| vec![e.to_string()])?;
    store::update_settings_json(machines, id, |json| {
        json["network"] = encoded;
        Ok(())
    })
    .map_err(|e| vec![e])
}

/// Ensures a TCP loopback forward exists for `guest_port` on a running NAT VM, reusing an
/// existing saved or auto-forwarded port or dynamically creating a temporary ephemeral forward.
pub fn ensure_live_tcp_forward(machines: &Path, id: &str, guest_port: u16) -> Result<u16, String> {
    let machine = store::find(machines, id)?;
    if let Some(existing) =
        machine.network.forwards.iter().find(|f| f.protocol == Protocol::Tcp && f.guest == guest_port)
    {
        return Ok(existing.host);
    }
    let run_dir = store::run_folder(machines, &machine.id);
    let mut state = read_auto_forwards(&run_dir);
    if let Some(existing) =
        state.forwards.iter().find(|f| f.protocol == Protocol::Tcp && f.guest == guest_port)
    {
        return Ok(existing.host);
    }
    let preferred = if guest_port >= MIN_HOST_PORT { guest_port } else { 0 };
    let bound = live_add_forward(&run_dir, Protocol::Tcp, preferred, guest_port)
        .or_else(|_| live_add_forward(&run_dir, Protocol::Tcp, 0, guest_port))?;
    state.forwards.push(PortForward { protocol: Protocol::Tcp, host: bound, guest: guest_port });
    let _ = write_auto_forwards(&run_dir, &state);
    Ok(bound)
}

/// Queries listening TCP ports inside a running guest over `guest_channel` and dynamically
/// syncs loopback forwards via `<run_dir>/net-ctl.sock`, removing stale auto-forwards.
pub fn sync_guest_auto_forwards(machines: &Path, id: &str) -> Result<Vec<PortForward>, String> {
    let machine = store::find(machines, id)?;
    if machine.network.mode != NetworkMode::Nat {
        return Err("Auto-forwarding requires NAT networking.".into());
    }
    let run_dir = store::run_folder(machines, &machine.id);
    if vmm::live_pid(&run_dir).is_none() {
        return Err(format!("{} is not running.", machine.name));
    }
    let sock = guest_channel::socket_path(machines, &machine.id);
    let listening: BTreeSet<u16> = guest_channel::listening_ports(&sock)?.into_iter().collect();
    let static_guests: BTreeSet<u16> = machine
        .network
        .forwards
        .iter()
        .filter(|f| f.protocol == Protocol::Tcp)
        .map(|f| f.guest)
        .collect();

    let mut state = read_auto_forwards(&run_dir);
    let mut kept = Vec::new();
    for rule in state.forwards.drain(..) {
        if listening.contains(&rule.guest) && !static_guests.contains(&rule.guest) {
            kept.push(rule);
        } else {
            let _ = live_remove_forward(&run_dir, rule.protocol, rule.host, rule.guest);
        }
    }
    for &guest_port in &listening {
        if guest_port == 0 || static_guests.contains(&guest_port) || kept.iter().any(|r| r.guest == guest_port)
        {
            continue;
        }
        let preferred = if guest_port >= MIN_HOST_PORT { guest_port } else { 0 };
        let bound = live_add_forward(&run_dir, Protocol::Tcp, preferred, guest_port)
            .or_else(|_| live_add_forward(&run_dir, Protocol::Tcp, 0, guest_port));
        if let Ok(host) = bound {
            kept.push(PortForward { protocol: Protocol::Tcp, host, guest: guest_port });
        }
    }
    state.forwards = kept.clone();
    let _ = write_auto_forwards(&run_dir, &state);
    Ok(kept)
}

/// Returns active auto-forwarded rules recorded for a running machine.
pub fn list_auto_forwards(machines: &Path, id: &str) -> Vec<PortForward> {
    let run_dir = store::run_folder(machines, id);
    if vmm::live_pid(&run_dir).is_none() {
        return Vec::new();
    }
    read_auto_forwards(&run_dir).forwards
}

fn read_auto_forwards(run_dir: &Path) -> AutoForwardState {
    fs::read_to_string(run_dir.join(AUTO_FORWARDS_FILE))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_auto_forwards(run_dir: &Path, state: &AutoForwardState) -> io::Result<()> {
    let text = serde_json::to_string_pretty(state).unwrap_or_else(|_| "{}".into());
    fs::write(run_dir.join(AUTO_FORWARDS_FILE), text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::thread;

    fn fake_ctl_server(ctl_path: &Path, expected_ops: usize) -> thread::JoinHandle<Vec<(u16, u16, u16)>> {
        let listener = UnixListener::bind(ctl_path).unwrap();
        thread::spawn(move || {
            let mut seen = Vec::new();
            for stream in listener.incoming().take(expected_ops) {
                let mut stream = stream.unwrap();
                let mut buf = [0u8; FRAME_BYTES];
                let mut ctrl = [0u64; 8];
                let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
                // SAFETY: zeroed msghdr receiving 32-byte frame and optional SCM_RIGHTS fd.
                let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
                msg.msg_iov = &raw mut iov;
                msg.msg_iovlen = 1;
                msg.msg_control = ctrl.as_mut_ptr().cast();
                msg.msg_controllen = std::mem::size_of_val(&ctrl) as _;
                let n = unsafe { libc::recvmsg(stream.as_raw_fd(), &raw mut msg, 0) };
                assert_eq!(n as usize, FRAME_BYTES);
                // Close any received fd cleanly.
                let cmsg = unsafe { libc::CMSG_FIRSTHDR(&raw const msg) };
                if !cmsg.is_null() {
                    let level = unsafe { (*cmsg).cmsg_level };
                    let ty = unsafe { (*cmsg).cmsg_type };
                    if level == libc::SOL_SOCKET && ty == libc::SCM_RIGHTS {
                        let fd = unsafe { std::ptr::read_unaligned(libc::CMSG_DATA(cmsg).cast::<libc::c_int>()) };
                        if fd >= 0 {
                            unsafe { libc::close(fd) };
                        }
                    }
                }
                let op = u16::from_le_bytes(buf[6..8].try_into().unwrap());
                let host_port = u16::from_le_bytes(buf[10..12].try_into().unwrap());
                let guest_port = u16::from_le_bytes(buf[12..14].try_into().unwrap());
                seen.push((op, host_port, guest_port));

                let mut rep = [0u8; FRAME_BYTES];
                rep[0..4].copy_from_slice(&FWD_CTL_MAGIC.to_le_bytes());
                rep[4..6].copy_from_slice(&FWD_CTL_VERSION.to_le_bytes());
                rep[6..8].copy_from_slice(&FWD_CTL_STATUS_OK.to_le_bytes());
                rep[12..14].copy_from_slice(&op.to_le_bytes());
                rep[14..16].copy_from_slice(&host_port.to_le_bytes());
                rep[16..18].copy_from_slice(&guest_port.to_le_bytes());
                stream.write_all(&rep).unwrap();
            }
            seen
        })
    }

    #[test]
    fn dynamic_add_remove_and_auto_sync_work_on_running_vm() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let vm_dir = machines.join("devvm");
        let run_dir = store::run_folder(&machines, "devvm");
        fs::create_dir_all(&vm_dir).unwrap();
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            vm_dir.join(store::MACHINE_FILE),
            serde_json::json!({
                "name": "DevVM",
                "kind": "linux",
                "cores": 2,
                "memory_mb": 2048,
                "disk": "disk.img",
            })
            .to_string(),
        )
        .unwrap();
        let me = crate::process::identify(std::process::id() as i32).unwrap();
        crate::process::write_file(&run_dir.join(crate::agent::PID_FILE), &me).unwrap();

        let ctl = run_dir.join(NET_CTL_SOCK);
        // Expect: add_forward(18080->8080), sync add(3000), remove_forward(18080->8080).
        let ctl_srv = fake_ctl_server(&ctl, 3);

        // Fake guest agent reporting port 3000 listening.
        let agent_sock = guest_channel::socket_path(&machines, "devvm");
        let agent_listener = UnixListener::bind(&agent_sock).unwrap();
        let agent_srv = thread::spawn(move || {
            let (mut s, _) = agent_listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
            writeln!(s, r#"{{"ok":true,"ports":[3000]}}"#).unwrap();
        });

        let rule = PortForward { protocol: Protocol::Tcp, host: 18080, guest: 8080 };
        add_forward(&machines, "devvm", rule.clone()).unwrap();
        assert_eq!(store::find(&machines, "devvm").unwrap().network.forwards, vec![rule.clone()]);

        let auto = sync_guest_auto_forwards(&machines, "devvm").unwrap();
        assert_eq!(auto.len(), 1);
        assert_eq!(auto[0].guest, 3000);
        assert_eq!(list_auto_forwards(&machines, "devvm"), auto);

        remove_forward(&machines, "devvm", rule).unwrap();
        assert!(store::find(&machines, "devvm").unwrap().network.forwards.is_empty());

        agent_srv.join().unwrap();
        let ops = ctl_srv.join().unwrap();
        assert_eq!(ops.len(), 3);
        assert_eq!((ops[0].0, ops[0].1, ops[0].2), (FWD_CTL_OP_ADD, 18080, 8080));
        assert_eq!((ops[1].0, ops[1].2), (FWD_CTL_OP_ADD, 3000));
        assert_eq!((ops[2].0, ops[2].1, ops[2].2), (FWD_CTL_OP_REMOVE, 18080, 8080));
    }
}
