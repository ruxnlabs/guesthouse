// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Dynamic live `hostfwd` control-channel handling for [`NetEngine`].

use super::tags::{TAG_FWD_CTL, TAG_HOSTFWD_TCP, TAG_HOSTFWD_UDP, make_tag};
use super::tcp::HostFwdTcpListener;
use super::udp_icmp::HostFwdUdpSocket;
use super::{NetEngine, NetEngineCmd};
use crate::fd::{AsRawFd, OwnedFd};
use crate::shm::PipePair;
use std::collections::HashMap;
use std::io;
use std::sync::Arc;

impl NetEngine {
    /// Attaches a dynamic port-forward command channel + wake pipe to this engine.
    pub(crate) fn attach_fwd_ctl(
        &mut self,
        rx: std::sync::mpsc::Receiver<NetEngineCmd>,
        pipe: Arc<PipePair>,
    ) -> io::Result<()> {
        self.kq.add_read(pipe.read_fd(), make_tag(TAG_FWD_CTL, 0))?;
        self.fwd_ctl_rx = Some(rx);
        self.fwd_ctl_pipe = Some(pipe);
        Ok(())
    }

    pub(super) fn handle_fwd_ctl_cmds(&mut self) {
        if let Some(ref pipe) = self.fwd_ctl_pipe {
            pipe.drain();
        }
        let cmds: Vec<NetEngineCmd> =
            self.fwd_ctl_rx.as_ref().map(|rx| rx.try_iter().collect()).unwrap_or_default();
        for cmd in cmds {
            match cmd {
                NetEngineCmd::Add { fd, udp, host_port, guest_port, reply } => {
                    let res = self.add_live_hostfwd(fd, udp, host_port, guest_port);
                    let _ = reply.send(res);
                }
                NetEngineCmd::Remove { udp, host_port, guest_port, reply } => {
                    let res = self.remove_live_hostfwd(udp, host_port, guest_port);
                    let _ = reply.send(res);
                }
            }
        }
    }

    fn add_live_hostfwd(
        &mut self,
        fd: OwnedFd,
        udp: bool,
        host_port: u16,
        guest_port: u16,
    ) -> io::Result<u16> {
        let id = self.next_hostfwd_id;
        self.next_hostfwd_id = self.next_hostfwd_id.saturating_add(1);
        if udp {
            if self.hostfwd_udp.iter().any(|u| u.host_port == host_port) {
                return Err(io::Error::from_raw_os_error(libc::EADDRINUSE));
            }
            self.kq.add_read(fd.as_raw_fd(), make_tag(TAG_HOSTFWD_UDP, id))?;
            self.hostfwd_udp.push(HostFwdUdpSocket {
                id,
                fd,
                host_port,
                guest_port,
                sessions: HashMap::new(),
            });
        } else {
            if self.hostfwd_tcp.iter().any(|t| t.host_port == host_port) {
                return Err(io::Error::from_raw_os_error(libc::EADDRINUSE));
            }
            if !self.forwards_paused {
                self.kq.add_read(fd.as_raw_fd(), make_tag(TAG_HOSTFWD_TCP, id))?;
            }
            self.hostfwd_tcp.push(HostFwdTcpListener { id, fd, host_port, guest_port });
        }
        self.hostfwd_bound_ports.push((host_port, udp));
        Ok(host_port)
    }

    fn remove_live_hostfwd(&mut self, udp: bool, host_port: u16, guest_port: u16) -> io::Result<()> {
        if udp {
            let Some(pos) =
                self.hostfwd_udp.iter().position(|u| u.host_port == host_port && u.guest_port == guest_port)
            else {
                return Err(io::Error::from_raw_os_error(libc::ENOENT));
            };
            let entry = self.hostfwd_udp.remove(pos);
            self.kq.delete_read(entry.fd.as_raw_fd());
        } else {
            let Some(pos) =
                self.hostfwd_tcp.iter().position(|t| t.host_port == host_port && t.guest_port == guest_port)
            else {
                return Err(io::Error::from_raw_os_error(libc::ENOENT));
            };
            let entry = self.hostfwd_tcp.remove(pos);
            self.kq.delete_read(entry.fd.as_raw_fd());
        }
        self.hostfwd_bound_ports.retain(|&(p, u)| !(p == host_port && u == udp));
        Ok(())
    }
}
