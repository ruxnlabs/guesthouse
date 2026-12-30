// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What the NAT learns of the host before the sandbox closes.

use super::*;

/// Captured before sandbox entry and reused for every authenticated session.
/// Keep the addresses independent of the effective loopback policy negotiated in HELLO.
#[derive(Clone)]
pub(in crate::net) struct NetEnvironment {
    pub(super) host_ips: HostIpSnapshot,
    #[cfg(target_os = "linux")]
    pub(super) dns_file: Option<Arc<std::fs::File>>,
    #[cfg(target_os = "linux")]
    pub(super) cut_fd: Option<Arc<OwnedFd>>,
    pub(super) upstream_dns: Vec<SocketAddr>,
    pub(super) split_dns: Vec<SplitDnsRule>,
    pub(in crate::net) nofile: usize,
    #[cfg(target_os = "linux")]
    pub(in crate::net) share: Option<ShareChannel>,
    pub(super) refresh: bool,
    pub(super) reach: Reach,
    #[cfg(any(target_os = "linux", windows))]
    pub(super) watch: Option<Arc<AddressWatch>>,
    #[cfg(unix)]
    pub(super) dns_watch: Option<Arc<Mutex<Option<DnsWatchReceiver>>>>,
}

impl NetEnvironment {
    pub(super) fn capture(dns: DnsSnapshot, refresh: bool) -> Self {
        Self {
            host_ips: snapshot_host_ips(),
            upstream_dns: dns.global,
            split_dns: dns.split,
            #[cfg(target_os = "linux")]
            dns_file: None,
            #[cfg(target_os = "linux")]
            cut_fd: None,
            nofile: current_nofile_limit(),
            #[cfg(target_os = "linux")]
            share: None,
            refresh,
            reach: Reach::Anywhere,
            #[cfg(any(target_os = "linux", windows))]
            watch: None,
            #[cfg(unix)]
            dns_watch: None,
        }
    }

    #[cfg(target_os = "linux")]
    pub(in crate::net) fn set_cut_fd(&mut self, fd: OwnedFd) {
        self.cut_fd = Some(Arc::new(fd));
    }

    pub(in crate::net) fn for_helper(reach: Reach, bridged: bool) -> io::Result<Self> {
        let environment = match &reach {
            // Seatbelt permits periodic discovery, and on macOS an unsandboxed watcher can also
            // push live SCDynamicStore updates over a pipe.
            Reach::Anywhere => {
                Self::capture(snapshot_helper_dns_full(), cfg!(any(target_os = "macos", windows)))
            }
            // The host's own name servers are never asked for these, so they aren't looked up, and
            // no refresh may bring them in later.
            Reach::HostOnly => Self::capture(DnsSnapshot::default(), false),
            Reach::OnlyThrough(only) => Self::capture(
                DnsSnapshot { global: vec![SocketAddr::new(only.dns, DNS_PORT)], split: Vec::new() },
                false,
            ),
        };
        // A guest that could reach an address the host only got later would have every service there
        // that listens on all of them. A bridge hands each frame on, whomever it is for.
        #[cfg(any(target_os = "linux", windows))]
        let watch =
            (!bridged && reach != Reach::HostOnly).then(|| AddressWatch::open().map(Arc::new)).transpose()?;
        #[cfg(target_os = "linux")]
        let dns_file = if !bridged && reach == Reach::Anywhere {
            std::fs::File::open("/etc/resolv.conf").ok().map(Arc::new)
        } else {
            None
        };
        #[cfg(not(any(target_os = "linux", windows)))]
        let _ = bridged;
        Ok(Self {
            reach,
            #[cfg(any(target_os = "linux", windows))]
            watch,
            #[cfg(target_os = "linux")]
            dns_file,
            ..environment
        })
    }

    #[cfg(unix)]
    pub(in crate::net) fn attach_dns_watch(&mut self, rx: DnsWatchReceiver) {
        if self.reach == Reach::Anywhere {
            self.dns_watch = Some(Arc::new(Mutex::new(Some(rx))));
        }
    }

    #[cfg(unix)]
    pub(in crate::net) fn uses_loopback_dns(&self) -> bool {
        self.upstream_dns.iter().any(|sa| sa.ip().is_loopback())
            || self.split_dns.iter().any(|r| r.servers.iter().any(|sa| sa.ip().is_loopback()))
    }
}
