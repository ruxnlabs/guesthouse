// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Live host DNS and split-DNS snapshot transport for Guesthouse-Net.
//!
//! On macOS, `net-helper` runs inside a strict Seatbelt sandbox that blocks `configd` Mach
//! lookups. An unsandboxed launcher (`DnsWatchSender`) observes `SCDynamicStore` changes for
//! global DNS and VPN/scoped service resolvers (`State:/Network/Service/*/DNS`) and pushes
//! length-prefixed snapshots over an anonymous pipe into `DnsWatchReceiver` inside `NetEngine`.

use crate::net::egress;
use std::net::{IpAddr, SocketAddr};
#[cfg(unix)]
use std::os::fd::{AsRawFd, OwnedFd, RawFd};

/// Maximum UTF-8 payload accepted in one live DNS snapshot frame.
pub(crate) const MAX_DNS_WATCH_PAYLOAD: usize = 4096;
const FRAME_HEADER_BYTES: usize = 4;

/// A suffix-matched split-DNS rule (for example, `ts.net` -> `[100.100.100.100:53]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitDnsRule {
    /// Normalized lowercase ASCII domain suffix without leading or trailing dots.
    pub domain: String,
    pub servers: Vec<SocketAddr>,
}

/// Complete host DNS view: primary upstream servers plus optional domain-scoped split-DNS rules.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DnsSnapshot {
    pub global: Vec<SocketAddr>,
    pub split: Vec<SplitDnsRule>,
}

impl DnsSnapshot {
    pub fn is_empty(&self) -> bool {
        self.global.is_empty() && self.split.is_empty()
    }

    pub fn uses_loopback(&self) -> bool {
        self.global.iter().any(|sa| sa.ip().is_loopback())
            || self.split.iter().any(|r| r.servers.iter().any(|sa| sa.ip().is_loopback()))
    }
}

/// Normalizes a domain name for case-insensitive suffix matching.
pub fn normalize_domain(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('.');
    if trimmed.is_empty() || trimmed.len() > 253 {
        return None;
    }
    if !trimmed.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_')) {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

/// Parses the line-based snapshot format produced by `gh_net_sc_dns_snapshot`:
/// - `G <ip>` for global primary servers
/// - `S <domain> <ip>[,<ip>...]` for split-DNS rules
pub fn parse_snapshot(text: &str) -> DnsSnapshot {
    let mut global = Vec::new();
    let mut split: Vec<SplitDnsRule> = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if let Some(ip_str) = line.strip_prefix("G ") {
            if let Ok(ip) = ip_str.trim().parse::<IpAddr>() {
                egress::add_dns_server(&mut global, ip);
            }
        } else if let Some(rest) = line.strip_prefix("S ") {
            let mut parts = rest.split_whitespace();
            let Some(dom_raw) = parts.next() else { continue };
            let Some(ips_raw) = parts.next() else { continue };
            let Some(domain) = normalize_domain(dom_raw) else { continue };
            let mut servers = Vec::new();
            for token in ips_raw.split(',') {
                if let Ok(ip) = token.trim().parse::<IpAddr>() {
                    egress::add_dns_server(&mut servers, ip);
                }
            }
            if servers.is_empty() {
                continue;
            }
            if let Some(existing) = split.iter_mut().find(|r| r.domain == domain) {
                for sa in servers {
                    if !existing.servers.contains(&sa) {
                        existing.servers.push(sa);
                    }
                }
            } else {
                split.push(SplitDnsRule { domain, servers });
            }
        }
    }

    DnsSnapshot { global, split }
}

/// Encodes a [`DnsSnapshot`] into a length-prefixed wire frame (`[u32 LE len][utf-8 payload]`).
pub fn encode_snapshot_frame(snapshot: &DnsSnapshot) -> Option<Vec<u8>> {
    let mut body = String::new();
    for sa in &snapshot.global {
        body.push_str("G ");
        body.push_str(&sa.ip().to_string());
        body.push('\n');
    }
    for rule in &snapshot.split {
        let Some(dom) = normalize_domain(&rule.domain) else { continue };
        if rule.servers.is_empty() {
            continue;
        }
        body.push_str("S ");
        body.push_str(&dom);
        body.push(' ');
        for (idx, sa) in rule.servers.iter().enumerate() {
            if idx > 0 {
                body.push(',');
            }
            body.push_str(&sa.ip().to_string());
        }
        body.push('\n');
    }
    if body.len() > MAX_DNS_WATCH_PAYLOAD {
        return None;
    }
    let mut frame = Vec::with_capacity(FRAME_HEADER_BYTES + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(body.as_bytes());
    Some(frame)
}

/// Extracts the normalized lowercase QNAME from a validated RFC 1035 DNS query packet.
pub fn extract_qname(dns_query: &[u8]) -> Option<String> {
    if dns_query.len() < 13 {
        return None;
    }
    let qdcount = u16::from_be_bytes([dns_query[4], dns_query[5]]);
    if qdcount == 0 {
        return None;
    }
    let mut pos = 12usize;
    let mut out = String::new();
    for _ in 0..128 {
        if pos >= dns_query.len() {
            return None;
        }
        let label_len = usize::from(dns_query[pos]);
        pos += 1;
        if label_len == 0 {
            break;
        }
        // Reject compression pointers or reserved label types inside the query QNAME.
        if (label_len & 0xc0) != 0 || pos + label_len > dns_query.len() {
            return None;
        }
        if !out.is_empty() {
            out.push('.');
        }
        if out.len() + label_len > 253 {
            return None;
        }
        for &b in &dns_query[pos..pos + label_len] {
            if !b.is_ascii_graphic() {
                return None;
            }
            out.push((b as char).to_ascii_lowercase());
        }
        pos += label_len;
    }
    normalize_domain(&out)
}

/// Returns the best matching split-DNS server slice for `qname`, using longest suffix match.
pub fn match_split_servers<'a>(qname: &str, rules: &'a [SplitDnsRule]) -> Option<&'a [SocketAddr]> {
    let mut best: Option<&SplitDnsRule> = None;
    for rule in rules {
        let matched = qname == rule.domain
            || (qname.len() > rule.domain.len()
                && qname.ends_with(&rule.domain)
                && qname.as_bytes()[qname.len() - rule.domain.len() - 1] == b'.');
        if matched && best.is_none_or(|cur| rule.domain.len() > cur.domain.len()) {
            best = Some(rule);
        }
    }
    best.map(|rule| rule.servers.as_slice())
}

/// Selects the upstream DNS server list for a guest query, routing split-DNS domains first.
pub fn servers_for_query<'a>(
    query: &[u8],
    split: &'a [SplitDnsRule],
    global: &'a [SocketAddr],
) -> &'a [SocketAddr] {
    if !split.is_empty()
        && let Some(qname) = extract_qname(query)
        && let Some(servers) = match_split_servers(&qname, split)
    {
        return servers;
    }
    global
}

/// Reads the current macOS `SCDynamicStore` DNS + split-DNS snapshot directly (call pre-sandbox).
#[cfg(target_os = "macos")]
pub fn snapshot_macos_sc_dns() -> Option<DnsSnapshot> {
    unsafe extern "C" {
        fn gh_net_sc_dns_snapshot(buf: *mut libc::c_char, cap: usize) -> usize;
    }
    let mut buf = [0u8; MAX_DNS_WATCH_PAYLOAD];
    // SAFETY: `buf` is writable for `buf.len()` bytes.
    let len = unsafe { gh_net_sc_dns_snapshot(buf.as_mut_ptr().cast(), buf.len()) };
    if len == 0 || len > buf.len() {
        return None;
    }
    let text = std::str::from_utf8(&buf[..len]).ok()?;
    let snap = parse_snapshot(text);
    (!snap.is_empty()).then_some(snap)
}

/// Non-blocking pipe receiver read by `NetEngine` inside Seatbelt.
#[cfg(unix)]
pub struct DnsWatchReceiver {
    fd: OwnedFd,
    buf: Vec<u8>,
}

#[cfg(unix)]
pub(crate) enum WatchRead {
    Updated(DnsSnapshot),
    Pending,
    Closed,
}

#[cfg(unix)]
impl DnsWatchReceiver {
    /// Validates that `fd` is a pipe or Unix socket, sets `FD_CLOEXEC` and `O_NONBLOCK`, and wraps it.
    pub fn from_pipe_fd(fd: OwnedFd) -> std::io::Result<Self> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is an open descriptor and `st` is writable.
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let kind = st.st_mode & libc::S_IFMT;
        if kind != libc::S_IFIFO && kind != libc::S_IFSOCK {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "dns watch fd must be a pipe or Unix socket",
            ));
        }
        crate::shm::set_cloexec(fd.as_raw_fd())?;
        crate::shm::set_nonblock(fd.as_raw_fd())?;
        Ok(Self { fd, buf: Vec::with_capacity(512) })
    }

    /// Connects to an unsandboxed launcher's `dns-watch.sock` before entering Seatbelt, verifying
    /// peer UID matches `geteuid()`.
    pub fn connect_unix_sock(path: &std::path::Path) -> std::io::Result<Self> {
        let stream = std::os::unix::net::UnixStream::connect(path)?;
        // SAFETY: `geteuid` has no preconditions.
        let my_uid = unsafe { libc::geteuid() };
        crate::shm::verify_peer_uid(stream.as_raw_fd(), my_uid)?;
        Self::from_pipe_fd(OwnedFd::from(stream))
    }

    #[inline]
    pub fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// Drains all available bytes from the pipe and returns the latest complete [`DnsSnapshot`].
    pub(crate) fn drain_latest(&mut self) -> WatchRead {
        let mut tmp = [0u8; 1024];
        let mut eof = false;
        loop {
            // SAFETY: `self.fd` is a valid non-blocking pipe descriptor.
            let n = unsafe { libc::read(self.fd.as_raw_fd(), tmp.as_mut_ptr().cast(), tmp.len()) };
            if n > 0 {
                if self.buf.len().saturating_add(n as usize) <= MAX_DNS_WATCH_PAYLOAD * 4 {
                    self.buf.extend_from_slice(&tmp[..n as usize]);
                } else {
                    self.buf.clear();
                    return WatchRead::Closed;
                }
                continue;
            }
            if n == 0 {
                eof = true;
                break;
            }
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EAGAIN) => break,
                _ => {
                    eof = true;
                    break;
                }
            }
        }

        let mut latest = None;
        while self.buf.len() >= FRAME_HEADER_BYTES {
            let len = u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
            if len > MAX_DNS_WATCH_PAYLOAD {
                self.buf.clear();
                return WatchRead::Closed;
            }
            let total = FRAME_HEADER_BYTES + len;
            if self.buf.len() < total {
                break;
            }
            if let Ok(text) = std::str::from_utf8(&self.buf[FRAME_HEADER_BYTES..total]) {
                latest = Some(parse_snapshot(text));
            }
            self.buf.drain(..total);
        }

        if let Some(snap) = latest {
            WatchRead::Updated(snap)
        } else if eof {
            WatchRead::Closed
        } else {
            WatchRead::Pending
        }
    }
}

/// Unsandboxed macOS `SCDynamicStore` DNS watcher feeding a pipe to sandboxed `net-helper`.
#[cfg(target_os = "macos")]
pub struct DnsWatchSender {
    handle: *mut std::ffi::c_void,
    _write_fd: OwnedFd,
}

#[cfg(target_os = "macos")]
// SAFETY: `gh_net_dns_watch_start` / `stop` synchronize internally via a serial GCD queue.
unsafe impl Send for DnsWatchSender {}

#[cfg(target_os = "macos")]
impl DnsWatchSender {
    /// Starts watching `SCDynamicStore` and pushes initial + live DNS snapshots to `write_fd`.
    pub fn start(write_fd: OwnedFd) -> std::io::Result<Self> {
        unsafe extern "C" {
            fn gh_net_dns_watch_start(pipe_wr_fd: libc::c_int) -> *mut std::ffi::c_void;
        }
        crate::shm::set_cloexec(write_fd.as_raw_fd())?;
        crate::shm::set_nonblock(write_fd.as_raw_fd())?;
        // SAFETY: `write_fd` stays owned and open until after `gh_net_dns_watch_stop` in `Drop`.
        let handle = unsafe { gh_net_dns_watch_start(write_fd.as_raw_fd()) };
        if handle.is_null() {
            return Err(std::io::Error::other("could not start macOS SCDynamicStore DNS watcher"));
        }
        Ok(Self { handle, _write_fd: write_fd })
    }
}

#[cfg(target_os = "macos")]
impl Drop for DnsWatchSender {
    fn drop(&mut self) {
        unsafe extern "C" {
            fn gh_net_dns_watch_stop(w: *mut std::ffi::c_void);
        }
        if !self.handle.is_null() {
            // SAFETY: `self.handle` was returned by `gh_net_dns_watch_start`; stopping drains
            // the serial dispatch queue before `_write_fd` is closed.
            unsafe { gh_net_dns_watch_stop(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_query(domain: &str) -> Vec<u8> {
        let mut q = vec![0xab, 0xcd, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
        for label in domain.split('.') {
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.push(0);
        q.extend_from_slice(&[0x00, 0x01, 0x00, 0x01]);
        q
    }

    #[test]
    fn parses_global_and_split_dns_and_matches_longest_suffix() {
        let text = "\
G 1.1.1.1
G 8.8.8.8
S ts.net 100.100.100.100
S corp.example.com 10.8.0.1,10.8.0.2
S dev.corp.example.com 10.9.0.1
";
        let snap = parse_snapshot(text);
        assert_eq!(snap.global, vec!["1.1.1.1:53".parse().unwrap(), "8.8.8.8:53".parse().unwrap()]);
        assert_eq!(snap.split.len(), 3);

        let ts_q = make_query("mac-studio.tail123.ts.net");
        assert_eq!(extract_qname(&ts_q).as_deref(), Some("mac-studio.tail123.ts.net"));
        assert_eq!(
            servers_for_query(&ts_q, &snap.split, &snap.global),
            &["100.100.100.100:53".parse::<SocketAddr>().unwrap()]
        );

        // Longest suffix wins for nested subdomains, and non-boundary suffixes do not match.
        let dev_q = make_query("API.DEV.CORP.EXAMPLE.COM");
        assert_eq!(
            servers_for_query(&dev_q, &snap.split, &snap.global),
            &["10.9.0.1:53".parse::<SocketAddr>().unwrap()]
        );
        let lookalike = make_query("notts.net");
        assert_eq!(servers_for_query(&lookalike, &snap.split, &snap.global), snap.global.as_slice());

        // Round-trip wire encoding.
        let frame = encode_snapshot_frame(&snap).unwrap();
        let body_len = u32::from_le_bytes(frame[..4].try_into().unwrap()) as usize;
        assert_eq!(parse_snapshot(std::str::from_utf8(&frame[4..4 + body_len]).unwrap()), snap);
    }

    #[cfg(unix)]
    #[test]
    fn receiver_drains_queued_frames_and_returns_latest_snapshot() {
        use std::os::fd::FromRawFd;
        let mut fds = [-1i32; 2];
        // SAFETY: `fds` is a valid 2-element array.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: descriptors were just created by `pipe`.
        let rd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let wr = unsafe { OwnedFd::from_raw_fd(fds[1]) };

        let mut rx = DnsWatchReceiver::from_pipe_fd(rd).unwrap();
        assert!(matches!(rx.drain_latest(), WatchRead::Pending));

        let first = DnsSnapshot { global: vec!["192.0.2.53:53".parse().unwrap()], split: Vec::new() };
        let second = DnsSnapshot {
            global: vec!["1.1.1.1:53".parse().unwrap()],
            split: vec![SplitDnsRule {
                domain: "ts.net".into(),
                servers: vec!["100.100.100.100:53".parse().unwrap()],
            }],
        };
        for frame in [encode_snapshot_frame(&first).unwrap(), encode_snapshot_frame(&second).unwrap()] {
            // SAFETY: `wr` is open and `frame` is readable.
            let n = unsafe { libc::write(wr.as_raw_fd(), frame.as_ptr().cast(), frame.len()) };
            assert_eq!(n as usize, frame.len());
        }

        match rx.drain_latest() {
            WatchRead::Updated(got) => assert_eq!(got, second),
            _ => panic!("expected updated snapshot"),
        }
        drop(wr);
        assert!(matches!(rx.drain_latest(), WatchRead::Closed));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_sc_watcher_starts_emits_initial_frame_and_stops_cleanly() {
        use std::os::fd::FromRawFd;
        let mut fds = [-1i32; 2];
        // SAFETY: `fds` is a valid 2-element array.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // Set FD_CLOEXEC immediately so parallel tests spawning child processes cannot inherit `wr`.
        crate::shm::set_cloexec(fds[0]).unwrap();
        crate::shm::set_cloexec(fds[1]).unwrap();
        // SAFETY: descriptors were just created by `pipe`.
        let rd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let wr = unsafe { OwnedFd::from_raw_fd(fds[1]) };

        let mut rx = DnsWatchReceiver::from_pipe_fd(rd).unwrap();
        let sender = DnsWatchSender::start(wr).expect("SCDynamicStore watcher should start");
        match rx.drain_latest() {
            WatchRead::Updated(_snap) => {}
            _ => panic!("expected initial SCDynamicStore snapshot frame"),
        }
        drop(sender);
        // Drain any final update queued before stop, then observe EOF.
        let closed =
            matches!(rx.drain_latest(), WatchRead::Closed) || matches!(rx.drain_latest(), WatchRead::Closed);
        assert!(closed, "expected DNS watch pipe to close after dropping sender");
    }
}
