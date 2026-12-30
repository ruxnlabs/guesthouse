// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Validation of untrusted guest `virtio_net_hdr_v1` offload fields for [`super::HelperNetCard`].

use guesthouse_bus_host::net::TxOffload;
use guesthouse_bus_proto::GH_NET_DESC_F_NEEDS_CSUM;

use crate::virtio::net::{VIRTIO_NET_HDR_F_NEEDS_CSUM, VIRTIO_NET_HDR_GSO_NONE, VIRTIO_NET_HDR_LEN};

const ETH_HLEN: usize = 14;
const ETH_P_IP: u16 = 0x0800;
const ETH_P_IPV6: u16 = 0x86dd;
const ETH_P_8021Q: u16 = 0x8100;
const ETH_P_8021AD: u16 = 0x88a8;
const IPPROTO_TCP: u8 = 6;
const IPPROTO_UDP: u8 = 17;
const TCP_CSUM_OFFSET: u16 = 16;
const UDP_CSUM_OFFSET: u16 = 6;
const IPV6_NEXT_HOP_BY_HOP: u8 = 0;
const IPV6_NEXT_ROUTING: u8 = 43;
const IPV6_NEXT_FRAGMENT: u8 = 44;
const IPV6_NEXT_DEST_OPTS: u8 = 60;

#[inline]
fn fold_u32(mut sum: u32) -> u16 {
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    sum as u16
}

#[inline]
fn sum_be_words(bytes: &[u8]) -> u32 {
    bytes.as_chunks::<2>().0.iter().fold(0u32, |acc, &c| acc.wrapping_add(u32::from(u16::from_be_bytes(c))))
}

/// Seeds the folded IPv4/IPv6 pseudo-header sum into an unchecksummed NAT RX TCP segment
/// (without reading payload bytes) and returns `(csum_start, csum_offset)` for
/// `VIRTIO_NET_HDR_F_NEEDS_CSUM`. Returns `None` for non-TCP or fragmented frames so the
/// caller emits `flags = 0` (the NAT helper already computed checksums for IPv4/UDP/ICMP).
pub(super) fn prepare_rx_tcp_partial_csum(frame: &mut [u8]) -> Option<(u16, u16)> {
    if frame.len() < ETH_HLEN {
        return None;
    }
    let mut l3_off = ETH_HLEN;
    let mut ethertype = u16::from_be_bytes([frame[12], frame[13]]);
    for _ in 0..2 {
        if ethertype != ETH_P_8021Q && ethertype != ETH_P_8021AD {
            break;
        }
        if l3_off + 4 > frame.len() {
            return None;
        }
        ethertype = u16::from_be_bytes([frame[l3_off + 2], frame[l3_off + 3]]);
        l3_off += 4;
    }
    match ethertype {
        ETH_P_IP => {
            let ip_off = l3_off;
            if ip_off + 20 > frame.len() || (frame[ip_off] >> 4) != 4 {
                return None;
            }
            let ihl = usize::from(frame[ip_off] & 0x0f) * 4;
            let total_len = usize::from(u16::from_be_bytes([frame[ip_off + 2], frame[ip_off + 3]]));
            if ihl < 20 || total_len < ihl || ip_off + total_len > frame.len() {
                return None;
            }
            let frag = u16::from_be_bytes([frame[ip_off + 6], frame[ip_off + 7]]);
            if (frag & 0x3fff) != 0 || frame[ip_off + 9] != IPPROTO_TCP {
                return None;
            }
            let tcp_off = ip_off + ihl;
            let tcp_len = total_len - ihl;
            if tcp_len < 20 {
                return None;
            }
            let csum_start = u16::try_from(tcp_off).ok()?;
            let pseudo = fold_u32(
                sum_be_words(&frame[ip_off + 12..ip_off + 20])
                    .wrapping_add(u32::from(IPPROTO_TCP))
                    .wrapping_add(tcp_len as u32),
            );
            frame[tcp_off + 16..tcp_off + 18].copy_from_slice(&pseudo.to_be_bytes());
            Some((csum_start, TCP_CSUM_OFFSET))
        }
        ETH_P_IPV6 => {
            let ip_off = l3_off;
            if ip_off + 40 > frame.len() || (frame[ip_off] >> 4) != 6 {
                return None;
            }
            let plen = usize::from(u16::from_be_bytes([frame[ip_off + 4], frame[ip_off + 5]]));
            let payload_end = (ip_off + 40).checked_add(plen)?;
            if payload_end > frame.len() {
                return None;
            }
            let mut next_hdr = frame[ip_off + 6];
            let mut tcp_off = ip_off + 40;
            loop {
                match next_hdr {
                    IPV6_NEXT_HOP_BY_HOP | IPV6_NEXT_ROUTING | IPV6_NEXT_DEST_OPTS => {
                        if tcp_off + 8 > payload_end {
                            return None;
                        }
                        let ext_next = frame[tcp_off];
                        let ext_len = (usize::from(frame[tcp_off + 1]) + 1) * 8;
                        if tcp_off + ext_len > payload_end {
                            return None;
                        }
                        next_hdr = ext_next;
                        tcp_off += ext_len;
                    }
                    IPV6_NEXT_FRAGMENT => {
                        if tcp_off + 8 > payload_end {
                            return None;
                        }
                        let frag = u16::from_be_bytes([frame[tcp_off + 2], frame[tcp_off + 3]]);
                        if (frag & 0xfff9) != 0 {
                            return None;
                        }
                        next_hdr = frame[tcp_off];
                        tcp_off += 8;
                    }
                    _ => break,
                }
            }
            if next_hdr != IPPROTO_TCP {
                return None;
            }
            let tcp_len = payload_end - tcp_off;
            if tcp_len < 20 {
                return None;
            }
            let csum_start = u16::try_from(tcp_off).ok()?;
            let pseudo = fold_u32(
                sum_be_words(&frame[ip_off + 8..ip_off + 40])
                    .wrapping_add(tcp_len as u32)
                    .wrapping_add(u32::from(IPPROTO_TCP)),
            );
            frame[tcp_off + 16..tcp_off + 18].copy_from_slice(&pseudo.to_be_bytes());
            Some((csum_start, TCP_CSUM_OFFSET))
        }
        _ => None,
    }
}

/// Returns `true` when `(csum_start, csum_offset)` points directly at the outer unfragmented
/// IPv4/IPv6 TCP (offset 16) or UDP (offset 6) header checksum. Anything else (encapsulated
/// VXLAN/GRE/IPIP/PPPoE inner checksums, ICMPv6, or custom offsets) returns `false` so the
/// caller completes the partial checksum at the exact guest-requested location before the NAT
/// helper ignores the flag or forwards inner payloads verbatim.
pub(super) fn is_outer_tcp_or_udp_csum(frame: &[u8], csum_start: u16, csum_offset: u16) -> bool {
    if frame.len() < ETH_HLEN {
        return false;
    }
    let mut l3_off = ETH_HLEN;
    let mut ethertype = u16::from_be_bytes([frame[12], frame[13]]);
    for _ in 0..2 {
        if ethertype != ETH_P_8021Q && ethertype != ETH_P_8021AD {
            break;
        }
        if l3_off + 4 > frame.len() {
            return false;
        }
        ethertype = u16::from_be_bytes([frame[l3_off + 2], frame[l3_off + 3]]);
        l3_off += 4;
    }
    let (l4_off, proto) = match ethertype {
        ETH_P_IP => {
            let ip_off = l3_off;
            if ip_off + 20 > frame.len() || (frame[ip_off] >> 4) != 4 {
                return false;
            }
            let ihl = usize::from(frame[ip_off] & 0x0f) * 4;
            let total_len = usize::from(u16::from_be_bytes([frame[ip_off + 2], frame[ip_off + 3]]));
            let frag = u16::from_be_bytes([frame[ip_off + 6], frame[ip_off + 7]]);
            if ihl < 20 || total_len < ihl || ip_off + total_len > frame.len() || (frag & 0x3fff) != 0 {
                return false;
            }
            (ip_off + ihl, frame[ip_off + 9])
        }
        ETH_P_IPV6 => {
            let ip_off = l3_off;
            if ip_off + 40 > frame.len() || (frame[ip_off] >> 4) != 6 {
                return false;
            }
            let plen = usize::from(u16::from_be_bytes([frame[ip_off + 4], frame[ip_off + 5]]));
            let Some(payload_end) = (ip_off + 40).checked_add(plen) else {
                return false;
            };
            if payload_end > frame.len() {
                return false;
            }
            let mut next_hdr = frame[ip_off + 6];
            let mut l4_off = ip_off + 40;
            loop {
                match next_hdr {
                    IPV6_NEXT_HOP_BY_HOP | IPV6_NEXT_ROUTING | IPV6_NEXT_DEST_OPTS => {
                        if l4_off + 8 > payload_end {
                            return false;
                        }
                        let ext_next = frame[l4_off];
                        let ext_len = (usize::from(frame[l4_off + 1]) + 1) * 8;
                        if l4_off + ext_len > payload_end {
                            return false;
                        }
                        next_hdr = ext_next;
                        l4_off += ext_len;
                    }
                    IPV6_NEXT_FRAGMENT => {
                        if l4_off + 8 > payload_end {
                            return false;
                        }
                        let frag = u16::from_be_bytes([frame[l4_off + 2], frame[l4_off + 3]]);
                        if (frag & 0xfff9) != 0 {
                            return false;
                        }
                        next_hdr = frame[l4_off];
                        l4_off += 8;
                    }
                    _ => break,
                }
            }
            (l4_off, next_hdr)
        }
        _ => return false,
    };
    usize::from(csum_start) == l4_off
        && ((proto == IPPROTO_TCP && csum_offset == TCP_CSUM_OFFSET)
            || (proto == IPPROTO_UDP && csum_offset == UDP_CSUM_OFFSET))
}

/// Validates the untrusted 12-byte `virtio_net_hdr_v1` preceding a guest TX frame.
/// Ignores unrecognized flag bits per VirtIO 1.0 section 5.1.6.2, and returns `None` if GSO
/// fields or `NEEDS_CSUM` offsets violate negotiated features or frame bounds; the caller drops
/// rejected frames without forwarding them to the net helper.
pub(super) fn parse_tx_header(
    hdr: &[u8; VIRTIO_NET_HDR_LEN],
    frame_len: usize,
    host_csum: bool,
) -> Option<TxOffload> {
    let flags = hdr[0];
    let gso_type = hdr[1];
    let hdr_len = u16::from_le_bytes([hdr[2], hdr[3]]);
    let gso_size = u16::from_le_bytes([hdr[4], hdr[5]]);
    let csum_start = u16::from_le_bytes([hdr[6], hdr[7]]);
    let csum_offset = u16::from_le_bytes([hdr[8], hdr[9]]);

    if gso_type != VIRTIO_NET_HDR_GSO_NONE || gso_size != 0 {
        return None;
    }
    if usize::from(hdr_len) > frame_len {
        return None;
    }
    if (flags & VIRTIO_NET_HDR_F_NEEDS_CSUM) != 0 {
        if !host_csum {
            return None;
        }
        let start = usize::from(csum_start);
        let end = start.checked_add(usize::from(csum_offset))?.checked_add(2)?;
        if start < ETH_HLEN || end > frame_len {
            return None;
        }
        return Some(TxOffload {
            flags: GH_NET_DESC_F_NEEDS_CSUM,
            hdr_len,
            csum_start,
            csum_offset,
            gso_size: 0,
        });
    }
    Some(TxOffload::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio::net::VIRTIO_NET_HDR_F_DATA_VALID;

    fn hdr(flags: u8, gso_type: u8, hdr_len: u16, gso_size: u16, start: u16, offset: u16) -> [u8; 12] {
        let mut h = [0u8; 12];
        h[0] = flags;
        h[1] = gso_type;
        h[2..4].copy_from_slice(&hdr_len.to_le_bytes());
        h[4..6].copy_from_slice(&gso_size.to_le_bytes());
        h[6..8].copy_from_slice(&start.to_le_bytes());
        h[8..10].copy_from_slice(&offset.to_le_bytes());
        h
    }

    #[test]
    fn valid_plain_and_partial_csum_headers_are_accepted() {
        assert_eq!(parse_tx_header(&[0; 12], 64, false), Some(TxOffload::default()));
        assert_eq!(parse_tx_header(&[0; 12], 64, true), Some(TxOffload::default()));

        let csum = hdr(VIRTIO_NET_HDR_F_NEEDS_CSUM, 0, 54, 0, 34, 16);
        assert_eq!(
            parse_tx_header(&csum, 64, true),
            Some(TxOffload {
                flags: GH_NET_DESC_F_NEEDS_CSUM,
                hdr_len: 54,
                csum_start: 34,
                csum_offset: 16,
                gso_size: 0,
            })
        );
        // Exact frame boundary: start(34) + offset(28) + 2 == 64.
        assert!(parse_tx_header(&hdr(VIRTIO_NET_HDR_F_NEEDS_CSUM, 0, 0, 0, 34, 28), 64, true).is_some());
        // Unknown or RX-only flag bits must be ignored per VirtIO 1.0 section 5.1.6.2.
        assert_eq!(
            parse_tx_header(&hdr(VIRTIO_NET_HDR_F_DATA_VALID, 0, 0, 0, 0, 0), 64, true),
            Some(TxOffload::default())
        );
        assert_eq!(parse_tx_header(&hdr(0x80, 0, 0, 0, 0, 0), 64, true), Some(TxOffload::default()));
        assert_eq!(
            parse_tx_header(&hdr(VIRTIO_NET_HDR_F_NEEDS_CSUM | 0x80, 0, 54, 0, 34, 16), 64, true),
            Some(TxOffload {
                flags: GH_NET_DESC_F_NEEDS_CSUM,
                hdr_len: 54,
                csum_start: 34,
                csum_offset: 16,
                gso_size: 0,
            })
        );
    }

    #[test]
    fn untrusted_csum_and_gso_fields_outside_bounds_or_features_are_rejected() {
        // NEEDS_CSUM when VIRTIO_NET_F_CSUM was not negotiated.
        assert_eq!(parse_tx_header(&hdr(VIRTIO_NET_HDR_F_NEEDS_CSUM, 0, 0, 0, 34, 16), 64, false), None);
        // csum_start inside Ethernet header.
        assert_eq!(parse_tx_header(&hdr(VIRTIO_NET_HDR_F_NEEDS_CSUM, 0, 0, 0, 13, 0), 64, true), None);
        // csum_start + csum_offset + 2 past end of frame or overflowing u16/usize.
        assert_eq!(parse_tx_header(&hdr(VIRTIO_NET_HDR_F_NEEDS_CSUM, 0, 0, 0, 34, 29), 64, true), None);
        assert_eq!(parse_tx_header(&hdr(VIRTIO_NET_HDR_F_NEEDS_CSUM, 0, 0, 0, 64, 0), 64, true), None);
        assert_eq!(
            parse_tx_header(&hdr(VIRTIO_NET_HDR_F_NEEDS_CSUM, 0, 0, 0, u16::MAX, u16::MAX), 64, true),
            None
        );
        // GSO type or non-zero gso_size when TSO was not negotiated.
        assert_eq!(parse_tx_header(&hdr(VIRTIO_NET_HDR_F_NEEDS_CSUM, 1, 54, 1460, 34, 16), 2000, true), None);
        assert_eq!(parse_tx_header(&hdr(0, 0, 0, 1460, 0, 0), 2000, true), None);
        // hdr_len past end of frame.
        assert_eq!(parse_tx_header(&hdr(0, 0, 65, 0, 0, 0), 64, true), None);
    }

    fn complete_partial(frame: &mut [u8], start: u16, offset: u16) {
        let seg = &mut frame[usize::from(start)..];
        let mut sum = sum_be_words(seg);
        if seg.len() % 2 == 1 {
            sum = sum.wrapping_add(u32::from(*seg.last().unwrap()) << 8);
        }
        let csum = !fold_u32(sum);
        let off = usize::from(offset);
        seg[off..off + 2].copy_from_slice(&csum.to_be_bytes());
    }

    fn verify_tcp_checksum(pseudo_addrs: &[u8], tcp: &[u8]) {
        let mut sum = sum_be_words(pseudo_addrs)
            .wrapping_add(u32::from(IPPROTO_TCP))
            .wrapping_add(tcp.len() as u32)
            .wrapping_add(sum_be_words(tcp));
        if tcp.len() % 2 == 1 {
            sum = sum.wrapping_add(u32::from(*tcp.last().unwrap()) << 8);
        }
        assert_eq!(!fold_u32(sum), 0, "completed TCP checksum must verify to 0");
    }

    #[test]
    fn prepare_rx_tcp_partial_csum_covers_ipv4_options_vlan_and_ipv6_ext_headers() {
        // 1. Plain IPv4 TCP with odd-length payload.
        let mut v4 = vec![0u8; 14 + 20 + 20 + 5];
        v4[12..14].copy_from_slice(&ETH_P_IP.to_be_bytes());
        v4[14] = 0x45;
        v4[16..18].copy_from_slice(&45u16.to_be_bytes());
        v4[23] = IPPROTO_TCP;
        v4[26..30].copy_from_slice(&[10, 0, 2, 2]);
        v4[30..34].copy_from_slice(&[10, 0, 2, 15]);
        v4[34..36].copy_from_slice(&443u16.to_be_bytes());
        v4[36..38].copy_from_slice(&51000u16.to_be_bytes());
        v4[46] = 0x50;
        v4[54..59].copy_from_slice(b"hello");
        assert_eq!(prepare_rx_tcp_partial_csum(&mut v4), Some((34, 16)));
        complete_partial(&mut v4, 34, 16);
        verify_tcp_checksum(&v4[26..34], &v4[34..59]);

        // 2. IPv4 TCP with 4-byte IP option (ihl = 24) and 802.1Q VLAN tag.
        let mut v4_vlan = vec![0u8; 14 + 4 + 24 + 20 + 4];
        v4_vlan[12..14].copy_from_slice(&ETH_P_8021Q.to_be_bytes());
        v4_vlan[16..18].copy_from_slice(&ETH_P_IP.to_be_bytes());
        v4_vlan[18] = 0x46;
        v4_vlan[20..22].copy_from_slice(&48u16.to_be_bytes());
        v4_vlan[27] = IPPROTO_TCP;
        v4_vlan[30..34].copy_from_slice(&[192, 0, 2, 1]);
        v4_vlan[34..38].copy_from_slice(&[10, 0, 2, 15]);
        v4_vlan[54] = 0x50;
        v4_vlan[62..66].copy_from_slice(b"data");
        assert_eq!(prepare_rx_tcp_partial_csum(&mut v4_vlan), Some((42, 16)));
        complete_partial(&mut v4_vlan, 42, 16);
        verify_tcp_checksum(&v4_vlan[30..38], &v4_vlan[42..66]);

        // 3. IPv6 TCP with an 8-byte Hop-by-Hop extension header and odd payload.
        let mut v6 = vec![0u8; 14 + 40 + 8 + 20 + 7];
        v6[12..14].copy_from_slice(&ETH_P_IPV6.to_be_bytes());
        v6[14] = 0x60;
        v6[18..20].copy_from_slice(&35u16.to_be_bytes()); // 8 ext + 27 TCP
        v6[20] = IPV6_NEXT_HOP_BY_HOP;
        v6[22..38].copy_from_slice(&[0xfd, 0, 0, 10, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 2]);
        v6[38..54].copy_from_slice(&[0xfd, 0, 0, 10, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 15]);
        v6[54] = IPPROTO_TCP;
        v6[55] = 0; // (0 + 1) * 8 = 8 bytes
        v6[74] = 0x50;
        v6[82..89].copy_from_slice(b"ipv6tcp");
        assert_eq!(prepare_rx_tcp_partial_csum(&mut v6), Some((62, 16)));
        complete_partial(&mut v6, 62, 16);
        verify_tcp_checksum(&v6[22..54], &v6[62..89]);

        // 4. Non-TCP (UDP) and fragmented IPv4 must return None and stay untouched.
        let mut udp = v4.clone();
        udp[23] = 17;
        udp[50..52].copy_from_slice(&[0x12, 0x34]);
        assert_eq!(prepare_rx_tcp_partial_csum(&mut udp), None);
        assert_eq!(&udp[50..52], &[0x12, 0x34]);

        let mut frag = v4.clone();
        frag[20..22].copy_from_slice(&0x2000u16.to_be_bytes()); // MF=1
        assert_eq!(prepare_rx_tcp_partial_csum(&mut frag), None);
    }
}
