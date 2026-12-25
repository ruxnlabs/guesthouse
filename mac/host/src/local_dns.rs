// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Non-sudo `*.gh.local` local DNS registration via Apple Bonjour (`dns_sd.h` in `libSystem`).
//!
//! Uses `DNSServiceCreateConnection` + `DNSServiceRegisterRecord` with
//! `kDNSServiceInterfaceIndexLocalOnly` (`0xFFFF_FFFF`) and `kDNSServiceFlagsShared` (`0x10`) so
//! `<machine>.gh.local` resolves to `127.0.0.1` on this Mac through `mDNSResponder` without
//! `sudo`, `/etc/resolver` files, or multicast network broadcasts. Dropping the handle calls
//! `DNSServiceRefDeallocate` and removes the record immediately.

use std::ffi::{CString, c_char, c_int, c_void};
use std::net::Ipv4Addr;
use std::ptr;

pub const DOMAIN_SUFFIX: &str = "gh.local";

type DNSServiceRef = *mut c_void;
type DNSRecordRef = *mut c_void;
type DNSServiceFlags = u32;
type DNSServiceErrorType = i32;

type DNSServiceRegisterRecordReply = unsafe extern "C" fn(
    sd_ref: DNSServiceRef,
    record_ref: DNSRecordRef,
    flags: DNSServiceFlags,
    error_code: DNSServiceErrorType,
    context: *mut c_void,
);

const K_DNS_SERVICE_ERR_NO_ERROR: DNSServiceErrorType = 0;
const K_DNS_SERVICE_FLAGS_SHARED: DNSServiceFlags = 0x10;
const K_DNS_SERVICE_INTERFACE_INDEX_LOCAL_ONLY: u32 = 0xFFFF_FFFF;
const K_DNS_SERVICE_TYPE_A: u16 = 1;
const K_DNS_SERVICE_TYPE_AAAA: u16 = 28;
const K_DNS_SERVICE_CLASS_IN: u16 = 1;
const DEFAULT_TTL_SECS: u32 = 120;
const PROCESS_TIMEOUT_MS: c_int = 500;

unsafe extern "C" {
    fn DNSServiceCreateConnection(sd_ref: *mut DNSServiceRef) -> DNSServiceErrorType;
    fn DNSServiceRegisterRecord(
        sd_ref: DNSServiceRef,
        record_ref: *mut DNSRecordRef,
        flags: DNSServiceFlags,
        interface_index: u32,
        fullname: *const c_char,
        rrtype: u16,
        rrclass: u16,
        rdlen: u16,
        rdata: *const c_void,
        ttl: u32,
        call_back: DNSServiceRegisterRecordReply,
        context: *mut c_void,
    ) -> DNSServiceErrorType;
    fn DNSServiceRefSockFD(sd_ref: DNSServiceRef) -> c_int;
    fn DNSServiceProcessResult(sd_ref: DNSServiceRef) -> DNSServiceErrorType;
    fn DNSServiceRefDeallocate(sd_ref: DNSServiceRef);
}

unsafe extern "C" fn register_record_cb(
    _sd_ref: DNSServiceRef,
    _record_ref: DNSRecordRef,
    _flags: DNSServiceFlags,
    error_code: DNSServiceErrorType,
    context: *mut c_void,
) {
    if !context.is_null() {
        // SAFETY: `context` points to a stack `DNSServiceErrorType` during `DNSServiceProcessResult`.
        unsafe {
            *(context.cast::<DNSServiceErrorType>()) = error_code;
        }
    }
}

/// Normalizes a machine name or ID into a valid RFC 1123 DNS label under `gh.local`.
pub fn machine_hostname(name_or_id: &str) -> String {
    let mut slug = String::with_capacity(name_or_id.len().min(63));
    let mut last_dash = true;
    for ch in name_or_id.chars() {
        if slug.len() >= 63 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        slug.push_str("vm");
    }
    format!("{slug}.{DOMAIN_SUFFIX}")
}

/// Active local-only Bonjour `A` record registration for a running machine (`<slug>.gh.local`).
pub struct LocalDnsRegistration {
    sd_ref: DNSServiceRef,
    hostname: String,
    ip: Ipv4Addr,
}

// SAFETY: `DNSServiceRef` is only mutated on `Drop` (single owner; never shared across threads).
unsafe impl Send for LocalDnsRegistration {}

impl LocalDnsRegistration {
    /// Registers `hostname` -> `ipv4` locally via `mDNSResponder` without requiring `sudo`.
    pub fn register(hostname: &str, ipv4: Ipv4Addr) -> Result<Self, String> {
        let cname = CString::new(hostname).map_err(|_| "hostname contains NUL".to_owned())?;
        let mut sd_ref: DNSServiceRef = ptr::null_mut();
        // SAFETY: valid out-pointer for `DNSServiceCreateConnection`.
        let rc = unsafe { DNSServiceCreateConnection(&raw mut sd_ref) };
        if rc != K_DNS_SERVICE_ERR_NO_ERROR || sd_ref.is_null() {
            return Err(format!("DNSServiceCreateConnection failed ({rc})"));
        }

        let octets = ipv4.octets();
        let mut rec_ref: DNSRecordRef = ptr::null_mut();
        let mut cb_err: DNSServiceErrorType = K_DNS_SERVICE_ERR_NO_ERROR;
        // SAFETY: `sd_ref` is live, `cname` and `octets` are valid for the call, and `cb_err`
        // outlives `DNSServiceProcessResult` below.
        let rc = unsafe {
            DNSServiceRegisterRecord(
                sd_ref,
                &raw mut rec_ref,
                K_DNS_SERVICE_FLAGS_SHARED,
                K_DNS_SERVICE_INTERFACE_INDEX_LOCAL_ONLY,
                cname.as_ptr(),
                K_DNS_SERVICE_TYPE_A,
                K_DNS_SERVICE_CLASS_IN,
                octets.len() as u16,
                octets.as_ptr().cast(),
                DEFAULT_TTL_SECS,
                register_record_cb,
                (&raw mut cb_err).cast(),
            )
        };
        if rc != K_DNS_SERVICE_ERR_NO_ERROR {
            // SAFETY: `sd_ref` was created by `DNSServiceCreateConnection`.
            unsafe { DNSServiceRefDeallocate(sd_ref) };
            return Err(format!("DNSServiceRegisterRecord({hostname}) failed ({rc})"));
        }

        let mut record_count = 1usize;
        if ipv4 == Ipv4Addr::LOCALHOST {
            let v6 = std::net::Ipv6Addr::LOCALHOST.octets();
            let mut rec_v6: DNSRecordRef = ptr::null_mut();
            // SAFETY: `sd_ref` is live; registering `::1` alongside `127.0.0.1` lets macOS
            // `getaddrinfo` resolve dual-stack queries locally in ~5 ms without a 5 s mDNS timeout.
            let rc6 = unsafe {
                DNSServiceRegisterRecord(
                    sd_ref,
                    &raw mut rec_v6,
                    K_DNS_SERVICE_FLAGS_SHARED,
                    K_DNS_SERVICE_INTERFACE_INDEX_LOCAL_ONLY,
                    cname.as_ptr(),
                    K_DNS_SERVICE_TYPE_AAAA,
                    K_DNS_SERVICE_CLASS_IN,
                    v6.len() as u16,
                    v6.as_ptr().cast(),
                    DEFAULT_TTL_SECS,
                    register_record_cb,
                    (&raw mut cb_err).cast(),
                )
            };
            if rc6 == K_DNS_SERVICE_ERR_NO_ERROR {
                record_count = 2;
            }
        }

        // Wait briefly for mDNSResponder's registration replies so the records are live immediately.
        // SAFETY: `sd_ref` is valid.
        let fd = unsafe { DNSServiceRefSockFD(sd_ref) };
        if fd >= 0 {
            for _ in 0..record_count {
                let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                // SAFETY: valid 1-element `pollfd` array.
                let ready = unsafe { libc::poll(&raw mut pfd, 1, PROCESS_TIMEOUT_MS) };
                if ready > 0 && (pfd.revents & libc::POLLIN) != 0 {
                    // SAFETY: `sd_ref` is live and `cb_err` is still on stack.
                    let prc = unsafe { DNSServiceProcessResult(sd_ref) };
                    if prc != K_DNS_SERVICE_ERR_NO_ERROR || cb_err != K_DNS_SERVICE_ERR_NO_ERROR {
                        unsafe { DNSServiceRefDeallocate(sd_ref) };
                        return Err(format!(
                            "mDNSResponder rejected {hostname} (process={prc}, callback={cb_err})"
                        ));
                    }
                }
            }
        }

        Ok(Self { sd_ref, hostname: hostname.to_owned(), ip: ipv4 })
    }

    /// Registers `<slug>.gh.local -> 127.0.0.1` for a machine name/ID.
    pub fn register_machine(name_or_id: &str) -> Result<Self, String> {
        let host = machine_hostname(name_or_id);
        Self::register(&host, Ipv4Addr::LOCALHOST)
    }

    pub fn hostname(&self) -> &str {
        &self.hostname
    }

    pub fn ip(&self) -> Ipv4Addr {
        self.ip
    }
}

impl Drop for LocalDnsRegistration {
    fn drop(&mut self) {
        if !self.sd_ref.is_null() {
            // SAFETY: `self.sd_ref` was allocated by `DNSServiceCreateConnection`.
            unsafe { DNSServiceRefDeallocate(self.sd_ref) };
            self.sd_ref = ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, ToSocketAddrs};

    #[test]
    fn machine_hostname_sanitizes_to_rfc1123_gh_local() {
        assert_eq!(machine_hostname("Ubuntu 26.04"), "ubuntu-26-04.gh.local");
        assert_eq!(machine_hostname("  My_Dev--VM!  "), "my-dev-vm.gh.local");
        assert_eq!(machine_hostname("!!!"), "vm.gh.local");
        let long = "a".repeat(100);
        let host = machine_hostname(&long);
        assert_eq!(host.len(), 63 + 1 + DOMAIN_SUFFIX.len());
    }

    #[test]
    fn non_sudo_gh_local_registration_resolves_to_loopback() {
        let unique = format!("gh-test-{}", std::process::id());
        let reg = LocalDnsRegistration::register_machine(&unique).unwrap();
        let host = reg.hostname().to_owned();
        let addrs: Vec<IpAddr> = format!("{host}:80")
            .to_socket_addrs()
            .expect("mDNSResponder should resolve registered *.gh.local without sudo")
            .map(|sa| sa.ip())
            .collect();
        assert!(addrs.contains(&IpAddr::V4(Ipv4Addr::LOCALHOST)), "resolved {host} -> {addrs:?}");
        drop(reg);
    }
}
