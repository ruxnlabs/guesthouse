// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Resolver discovery is a host decision. Each lookup keeps the list it started with.

use std::net::SocketAddr;
use std::time::Duration;

/// Leave time for a second answer before the guest gives up on its question.
pub(super) const TRY_NEXT: Duration = Duration::from_secs(2);
/// As with the system resolver, a question goes to at most three servers.
const MAX_SERVERS: usize = 3;

/// The Linux jail permits pread, but neither a directory descriptor nor a watch would let
/// it open a replacement file. This follows in-place changes without granting any path.
#[cfg(target_os = "linux")]
pub(super) fn read_servers(file: &std::fs::File) -> Vec<SocketAddr> {
    use std::os::unix::fs::FileExt;
    const MAX_CONFIG: usize = 16 * 1024;
    let mut buffer = [0; MAX_CONFIG + 1];
    let Ok(len @ 1..=MAX_CONFIG) = file.read_at(&mut buffer, 0) else { return Vec::new() };
    let Ok(contents) = std::str::from_utf8(&buffer[..len]) else { return Vec::new() };
    crate::net::egress::configured_dns_servers(contents)
}

pub(super) struct Upstreams {
    servers: Box<[SocketAddr]>,
    index: usize,
}

impl Upstreams {
    pub(super) fn new(first: SocketAddr, servers: &[SocketAddr]) -> Self {
        let rest = servers.iter().copied().filter(|s| *s != first);
        let limit = if cfg!(windows) { 1 } else { MAX_SERVERS };
        let servers = std::iter::once(first).chain(rest).take(limit).collect();
        Self { servers, index: 0 }
    }

    pub(super) fn current(&self) -> SocketAddr {
        self.servers[self.index]
    }

    pub(super) fn has_next(&self) -> bool {
        self.index + 1 < self.servers.len()
    }

    pub(super) fn advance(&mut self) -> bool {
        if !self.has_next() {
            return false;
        }
        self.index += 1;
        true
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::super::tests_v6::Nat;
    use super::*;
    use std::{sync::Arc, time::Instant};

    #[test]
    fn new_questions_pick_up_changes_on_the_open_resolver_file() {
        use crate::net::helper_test_support::TempDir;
        use std::fs::{File, write};

        let dir = TempDir::new("dns");
        let path = dir.path().join("resolv.conf");
        write(&path, "nameserver 192.0.2.1\n").unwrap();
        let initial = "192.0.2.1:53".parse().unwrap();
        let mut nat = Nat::new(false);
        let resolver = &mut nat.engine;
        resolver.upstream_dns = vec![initial];
        resolver.dns_in_file = vec![initial];
        resolver.dns_file = Some(Arc::new(File::open(&path).unwrap()));
        let old = Upstreams::new(resolver.upstream_dns_addr().unwrap(), &resolver.upstream_dns);
        write(&path, "").unwrap();
        resolver.last_dns_refresh = Some(Instant::now() - Duration::from_secs(61));
        assert_eq!(resolver.upstream_dns_addr(), Some(initial));
        write(&path, "nameserver 2001:db8::1\nnameserver 192.0.2.2\n").unwrap();
        resolver.last_dns_refresh = Some(Instant::now() - Duration::from_secs(61));
        let mut new = Upstreams::new(resolver.upstream_dns_addr().unwrap(), &resolver.upstream_dns);
        assert_eq!(new.current(), "[2001:db8::1]:53".parse().unwrap());
        assert!(new.advance());
        assert_eq!(new.current(), "192.0.2.2:53".parse().unwrap());
        assert!(!new.advance());
        assert_eq!(old.current(), initial);
    }

    #[test]
    fn a_restricted_guest_never_picks_up_the_hosts_resolvers() {
        for servers in [vec![], vec!["192.0.2.10:53".parse().unwrap()]] {
            let mut nat = Nat::new(false);
            nat.engine.apply_test_overrides(vec![], Some(servers.clone()));
            assert_eq!(nat.engine.upstream_dns_addr(), servers.first().copied());
        }
    }
}
