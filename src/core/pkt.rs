//! Packet header parsing for the shaper: pure bytes in, facts
//! out. Walks IPv6 extension headers so nothing slips past.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pkt {
    pub v6: bool,
    pub proto: u8,
    pub src: [u8; 16],
    pub dst: [u8; 16],
    pub sport: u16,
    pub dport: u16,
    pub tcp_flags: u8,
    pub payload: usize,
    /// Offset of the TOS / traffic-class byte, for DSCP marking.
    pub tos_off: usize,
    /// Offset of the IPv4 header checksum (0 when v6).
    pub cksum_off: usize,
    pub ihl: usize,
    /// First fragment or unfragmented: ports are meaningful.
    pub has_ports: bool,
    /// IP identification (v4 header ID, widened; v6 fragment
    /// header ID). Only meaningful when `fragmented`.
    pub frag_id: u32,
    /// A fragment of a larger datagram (first or later), as
    /// opposed to an unfragmented packet. The first fragment
    /// carries the ports the later ones lack, so the engine
    /// seeds its fragment cache from it (see
    /// core::attrib::FragCache); without that, every later
    /// fragment attributed to nobody and rode past caps and
    /// Block unshaped and uncharged.
    pub fragmented: bool,
    /// Offset zero: this fragment starts the datagram. A
    /// first fragment too small for the whole transport
    /// header still parses (ports when at least four
    /// transport bytes are present) so it can seed the
    /// fragment cache and take its owner's policy; before,
    /// it was unparseable and the whole datagram rode past
    /// Limit and Block. False for later fragments and for
    /// unfragmented packets.
    pub first_fragment: bool,
    /// Set by the engine, never by parsing: a first
    /// fragment with no readable ports, or a later fragment
    /// seeded by one. No owner can be named, and passing it
    /// would let a crafted tiny first fragment carry a
    /// whole datagram past every rule, so the engine drops
    /// it. Non-fragment unparseable packets still pass.
    pub frag_poisoned: bool,
}

/// What ties the fragments of one datagram together: family,
/// protocol, both addresses in packet order (so the two
/// directions seed separately), and the IP identification.
pub type FragKey = (bool, u8, [u8; 16], [u8; 16], u32);

impl Pkt {
    pub fn frag_key(&self) -> FragKey {
        (self.v6, self.proto, self.src, self.dst, self.frag_id)
    }
}

/// Normalize an IPv4-mapped v6 address to a v4 key.
pub fn unmapped(v6: bool, a: [u8; 16]) -> (bool, [u8; 16]) {
    if v6 && a[..10] == [0; 10] && a[10] == 0xff && a[11] == 0xff {
        let mut out = [0u8; 16];
        out[..4].copy_from_slice(&a[12..]);
        (false, out)
    } else {
        (v6, a)
    }
}

pub fn parse(p: &[u8]) -> Option<Pkt> {
    if p.len() < 20 {
        return None;
    }
    let ver = p[0] >> 4;
    if ver == 4 {
        let ihl = ((p[0] & 0x0f) as usize) * 4;
        if ihl < 20 || p.len() < ihl {
            return None;
        }
        let total = u16::from_be_bytes([p[2], p[3]]) as usize;
        let frag = u16::from_be_bytes([p[6], p[7]]);
        // Only a nonzero fragment OFFSET means "not the first
        // fragment". The More-Fragments bit is set on a first
        // fragment too, and a first fragment carries the ports.
        let more_or_offset = frag & 0x1fff != 0;
        let proto = p[9];
        let mut src = [0u8; 16];
        let mut dst = [0u8; 16];
        src[..4].copy_from_slice(&p[12..16]);
        dst[..4].copy_from_slice(&p[16..20]);
        let fragmented = frag & 0x2000 != 0 || more_or_offset;
        let (sport, dport, tcp_flags, payload, has_ports) = if more_or_offset {
            // Non-first fragments carry no ports; treat the rest
            // as data so it stays chargeable.
            (0, 0, 0, total.saturating_sub(ihl), false)
        } else {
            match transport(p, ihl, proto, total) {
                Some((sp, dp, fl, pl)) => (sp, dp, fl, pl, true),
                // A first fragment cut inside the transport
                // header: the ports are readable from four
                // bytes, and that is enough to attribute and
                // seed. Fewer than four names nobody; the
                // engine poisons the datagram instead of
                // passing it. An unfragmented packet this
                // short stays unparseable and passes.
                None if fragmented && (proto == 6 || proto == 17) => {
                    let (sp, dp, has) = partial_ports(p, ihl);
                    let fl = if proto == 6 && p.len() > ihl + 13 {
                        p[ihl + 13]
                    } else {
                        0
                    };
                    (sp, dp, fl, total.saturating_sub(ihl), has)
                }
                None => return None,
            }
        };
        Some(Pkt {
            v6: false,
            proto,
            src,
            dst,
            sport,
            dport,
            tcp_flags,
            payload,
            tos_off: 1,
            cksum_off: 10,
            ihl,
            has_ports,
            frag_id: u16::from_be_bytes([p[4], p[5]]) as u32,
            // More-Fragments or a nonzero offset. Don't-
            // Fragment (0x4000) alone is not fragmentation.
            fragmented,
            first_fragment: fragmented && !more_or_offset,
            frag_poisoned: false,
        })
    } else if ver == 6 {
        if p.len() < 40 {
            return None;
        }
        let plen = u16::from_be_bytes([p[4], p[5]]) as usize;
        let mut next = p[6];
        let mut off = 40usize;
        let mut frag_id = 0u32;
        let mut fragmented = false;
        // Extension header chain.
        loop {
            match next {
                0 | 43 | 60 => {
                    if p.len() < off + 2 {
                        return None;
                    }
                    next = p[off];
                    off += (p[off + 1] as usize + 1) * 8;
                }
                44 => {
                    if p.len() < off + 8 {
                        return None;
                    }
                    next = p[off];
                    let frag = u16::from_be_bytes([p[off + 2], p[off + 3]]);
                    frag_id = u32::from_be_bytes([p[off + 4], p[off + 5], p[off + 6], p[off + 7]]);
                    fragmented = true;
                    if frag & 0xfff8 != 0 {
                        let mut src = [0u8; 16];
                        let mut dst = [0u8; 16];
                        src.copy_from_slice(&p[8..24]);
                        dst.copy_from_slice(&p[24..40]);
                        return Some(Pkt {
                            v6: true,
                            proto: next,
                            src,
                            dst,
                            sport: 0,
                            dport: 0,
                            tcp_flags: 0,
                            payload: plen.saturating_sub(off - 40),
                            tos_off: 0, // traffic class spans bytes 0..1
                            cksum_off: 0,
                            ihl: 40,
                            has_ports: false,
                            frag_id,
                            fragmented,
                            first_fragment: false,
                            frag_poisoned: false,
                        });
                    }
                    off += 8;
                }
                51 => {
                    if p.len() < off + 2 {
                        return None;
                    }
                    next = p[off];
                    off += (p[off + 1] as usize + 2) * 4;
                }
                _ => break,
            }
            if off > p.len() {
                return None;
            }
        }
        let mut src = [0u8; 16];
        let mut dst = [0u8; 16];
        src.copy_from_slice(&p[8..24]);
        dst.copy_from_slice(&p[24..40]);
        let total = (40 + plen).min(p.len());
        let (sport, dport, tcp_flags, payload, has_ports) = match transport(p, off, next, total) {
            Some((sp, dp, fl, pl)) => (sp, dp, fl, pl, true),
            // Same tiny-first-fragment rule as v4.
            None if fragmented && (next == 6 || next == 17) => {
                let (sp, dp, has) = partial_ports(p, off);
                let fl = if next == 6 && p.len() > off + 13 {
                    p[off + 13]
                } else {
                    0
                };
                (sp, dp, fl, total.saturating_sub(off), has)
            }
            None => return None,
        };
        Some(Pkt {
            v6: true,
            proto: next,
            src,
            dst,
            sport,
            dport,
            tcp_flags,
            payload,
            tos_off: usize::MAX, // marker: v6 traffic class
            cksum_off: 0,
            ihl: off,
            has_ports,
            frag_id,
            fragmented,
            first_fragment: fragmented,
            frag_poisoned: false,
        })
    } else {
        None
    }
}

/// Ports from a transport header cut short: readable
/// exactly when four bytes are present.
fn partial_ports(p: &[u8], off: usize) -> (u16, u16, bool) {
    if p.len() >= off + 4 {
        (
            u16::from_be_bytes([p[off], p[off + 1]]),
            u16::from_be_bytes([p[off + 2], p[off + 3]]),
            true,
        )
    } else {
        (0, 0, false)
    }
}

fn transport(p: &[u8], off: usize, proto: u8, total: usize) -> Option<(u16, u16, u8, usize)> {
    match proto {
        6 => {
            if p.len() < off + 20 {
                return None;
            }
            let sport = u16::from_be_bytes([p[off], p[off + 1]]);
            let dport = u16::from_be_bytes([p[off + 2], p[off + 3]]);
            let flags = p[off + 13];
            let doff = ((p[off + 12] >> 4) as usize) * 4;
            // A lying data-offset must not make a data packet
            // look like a zero-payload control packet.
            let payload = if doff < 20 || off + doff > total {
                total.saturating_sub(off)
            } else {
                total.saturating_sub(off + doff)
            };
            Some((sport, dport, flags, payload))
        }
        17 => {
            if p.len() < off + 8 {
                return None;
            }
            let sport = u16::from_be_bytes([p[off], p[off + 1]]);
            let dport = u16::from_be_bytes([p[off + 2], p[off + 3]]);
            Some((sport, dport, 0, total.saturating_sub(off + 8)))
        }
        _ => None,
    }
}

/// Set DSCP EF on the packet and fix the IPv4 header checksum.
pub fn mark_ef(p: &mut [u8], info: &Pkt) {
    if !info.v6 {
        if p.len() < info.ihl {
            return;
        }
        p[1] = (p[1] & 0x03) | (46 << 2);
        p[10] = 0;
        p[11] = 0;
        let mut sum = 0u32;
        for i in (0..info.ihl).step_by(2) {
            sum += u16::from_be_bytes([p[i], p[i + 1]]) as u32;
        }
        while sum >> 16 != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        let ck = !(sum as u16);
        p[10..12].copy_from_slice(&ck.to_be_bytes());
    } else if p.len() >= 2 {
        // Traffic class spans the low nibble of byte 0 and the
        // high nibble of byte 1; its low two bits are the ECN,
        // which live in byte 1's high nibble — not in the low
        // bits of byte 1, which are flow label.
        let ecn = (p[1] >> 4) & 0x03;
        let tc = (46 << 2) | ecn;
        p[0] = (p[0] & 0xf0) | (tc >> 4);
        p[1] = (p[1] & 0x0f) | ((tc & 0x0f) << 4);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4_tcp(payload: usize) -> Vec<u8> {
        let total = 20 + 20 + payload;
        let mut p = vec![0u8; total];
        p[0] = 0x45;
        p[2..4].copy_from_slice(&(total as u16).to_be_bytes());
        p[9] = 6;
        p[12..16].copy_from_slice(&[10, 0, 0, 1]);
        p[16..20].copy_from_slice(&[10, 0, 0, 2]);
        p[20..22].copy_from_slice(&1234u16.to_be_bytes());
        p[22..24].copy_from_slice(&80u16.to_be_bytes());
        p[32] = 0x50; // data offset 20
        p[33] = 0x10; // ACK
        p
    }

    #[test]
    fn v4_tcp_basic() {
        let b = v4_tcp(100);
        let k = parse(&b).unwrap();
        assert!(!k.v6);
        assert_eq!(k.proto, 6);
        assert_eq!(k.sport, 1234);
        assert_eq!(k.dport, 80);
        assert_eq!(k.payload, 100);
        assert_eq!(k.tcp_flags, 0x10);
    }

    #[test]
    fn pure_ack() {
        let b = v4_tcp(0);
        let k = parse(&b).unwrap();
        assert_eq!(k.payload, 0);
    }

    #[test]
    fn lying_data_offset_stays_data() {
        let mut b = v4_tcp(100);
        b[32] = 0xf0; // claims 60-byte header
        let k = parse(&b).unwrap();
        assert!(k.payload > 0);
    }

    #[test]
    fn v6_with_hopbyhop() {
        let mut p = vec![0u8; 40 + 8 + 20 + 10];
        p[0] = 0x60;
        p[4..6].copy_from_slice(&(8 + 20 + 10u16).to_be_bytes());
        p[6] = 0; // hop-by-hop
        p[40] = 6; // next: tcp
        p[41] = 0; // len 0 -> 8 bytes
        p[48..50].copy_from_slice(&5555u16.to_be_bytes());
        p[50..52].copy_from_slice(&443u16.to_be_bytes());
        p[60] = 0x50;
        let k = parse(&p).unwrap();
        assert!(k.v6);
        assert_eq!(k.sport, 5555);
        assert_eq!(k.dport, 443);
        assert_eq!(k.payload, 10);
    }

    #[test]
    fn ef_mark_keeps_ecn_and_fixes_checksum() {
        let mut b = v4_tcp(10);
        b[1] = 0x02; // ECT(0)
        let k = parse(&b).unwrap();
        mark_ef(&mut b, &k);
        assert_eq!(b[1] >> 2, 46);
        assert_eq!(b[1] & 0x03, 0x02);
        let mut sum = 0u32;
        for i in (0..20).step_by(2) {
            sum += u16::from_be_bytes([b[i], b[i + 1]]) as u32;
        }
        while sum >> 16 != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        assert_eq!(sum as u16, 0xffff);
    }

    #[test]
    fn v4_first_fragment_keeps_ports() {
        let mut b = v4_tcp(100);
        // More-Fragments set, offset zero: a first fragment.
        b[6] = 0x20;
        b[7] = 0x00;
        let k = parse(&b).unwrap();
        assert!(k.has_ports);
        assert_eq!(k.sport, 1234);
        assert_eq!(k.dport, 80);
        // A later fragment (offset nonzero) has no ports.
        b[7] = 0x01;
        let k = parse(&b).unwrap();
        assert!(!k.has_ports);
    }

    #[test]
    fn v6_ef_mark_keeps_ecn() {
        let mut p = vec![0u8; 40 + 20];
        p[0] = 0x60;
        p[4..6].copy_from_slice(&20u16.to_be_bytes());
        p[6] = 6; // tcp
                  // Traffic class low bits (ECN) = 0b10, in byte 1's
                  // high nibble; byte 1's low nibble is flow label.
        p[1] = 0x20; // ECN = 2 (ECT(0)), flow label high bits 0
        p[48] = 0x50;
        let k = parse(&p).unwrap();
        assert!(k.v6);
        mark_ef(&mut p, &k);
        let tc = ((p[0] & 0x0f) << 4) | (p[1] >> 4);
        assert_eq!(tc >> 2, 46, "DSCP must be EF");
        assert_eq!(tc & 0x03, 2, "ECN must survive the marking");
    }

    #[test]
    fn mapped_normalization() {
        let mut a = [0u8; 16];
        a[10] = 0xff;
        a[11] = 0xff;
        a[12..].copy_from_slice(&[192, 168, 1, 5]);
        let (v6, n) = unmapped(true, a);
        assert!(!v6);
        assert_eq!(&n[..4], &[192, 168, 1, 5]);
    }

    #[test]
    fn fragment_identity_is_exact() {
        // Unfragmented, Don't-Fragment set: not a fragment.
        let mut b = v4_tcp(100);
        b[4..6].copy_from_slice(&0x1234u16.to_be_bytes());
        b[6] = 0x40;
        let k = parse(&b).unwrap();
        assert!(!k.fragmented);
        assert_eq!(k.frag_id, 0x1234);
        // First fragment: More-Fragments, offset zero, ports kept.
        b[6] = 0x20;
        let first = parse(&b).unwrap();
        assert!(first.fragmented && first.has_ports);
        assert_eq!((first.sport, first.dport), (1234, 80));
        // Later fragment of the same datagram: same key, no ports.
        b[6] = 0x00;
        b[7] = 0xB9; // offset 185 units = 1480 bytes
        let later = parse(&b).unwrap();
        assert!(later.fragmented && !later.has_ports);
        assert_eq!((later.sport, later.dport), (0, 0));
        assert_eq!(later.frag_key(), first.frag_key());
        assert_eq!(later.frag_key().4, 0x1234);
        // A different ID is a different datagram.
        b[5] = 0x35;
        assert_ne!(parse(&b).unwrap().frag_key(), first.frag_key());
    }

    #[test]
    fn v6_fragment_identity_is_exact() {
        // 40-byte header, fragment header, then TCP.
        let mut p = vec![0u8; 40 + 8 + 20];
        p[0] = 0x60;
        p[4..6].copy_from_slice(&28u16.to_be_bytes());
        p[6] = 44; // fragment header
        p[8] = 0x20; // src 2001:...
        p[24] = 0x20; // dst 2001:...
        p[40] = 6; // next: tcp
        p[44..48].copy_from_slice(&0xdead_beefu32.to_be_bytes());
        p[48..50].copy_from_slice(&5555u16.to_be_bytes());
        p[50..52].copy_from_slice(&443u16.to_be_bytes());
        p[60] = 0x50;
        // First fragment: offset zero, M bit set.
        p[43] = 0x01;
        let first = parse(&p).unwrap();
        assert!(first.fragmented && first.has_ports);
        assert_eq!(first.frag_id, 0xdead_beef);
        assert_eq!((first.sport, first.dport), (5555, 443));
        // Later fragment: offset 185 (0xB9 << 3), M clear.
        p[42] = 0x05;
        p[43] = 0xc8;
        let later = parse(&p).unwrap();
        assert!(later.fragmented && !later.has_ports);
        assert_eq!(later.frag_key(), first.frag_key());
    }

    #[test]
    fn tiny_first_fragment_still_names_its_ports() {
        // 8-byte first fragment (ports + sequence start, no
        // flags): used to be unparseable, so it never seeded
        // and the whole datagram bypassed Limit and Block.
        let mut b = v4_tcp(0);
        b.truncate(20 + 8);
        b[2..4].copy_from_slice(&28u16.to_be_bytes());
        b[4..6].copy_from_slice(&0x1234u16.to_be_bytes());
        b[6] = 0x20; // More-Fragments, offset zero
        let k = parse(&b).unwrap();
        assert!(k.fragmented && k.first_fragment && k.has_ports);
        assert_eq!((k.sport, k.dport), (1234, 80));
        assert_eq!(k.frag_id, 0x1234);
        // Four transport bytes are enough for the ports.
        b.truncate(20 + 4);
        b[2..4].copy_from_slice(&24u16.to_be_bytes());
        let k = parse(&b).unwrap();
        assert!(k.has_ports);
        assert_eq!((k.sport, k.dport), (1234, 80));
        // Under four: parses as a portless first fragment
        // (the engine poisons it), never as a pass.
        b.truncate(20 + 2);
        b[2..4].copy_from_slice(&22u16.to_be_bytes());
        let k = parse(&b).unwrap();
        assert!(k.fragmented && k.first_fragment && !k.has_ports);
        assert_eq!((k.sport, k.dport), (0, 0));
        // The same truncation unfragmented stays
        // unparseable: fail-open for non-fragments only.
        b[6] = 0x00;
        assert!(parse(&b).is_none());
        // A tiny UDP first fragment (ports, no length yet).
        let mut u = vec![0u8; 20 + 4];
        u[0] = 0x45;
        u[2..4].copy_from_slice(&24u16.to_be_bytes());
        u[6] = 0x20;
        u[9] = 17;
        u[20..22].copy_from_slice(&5353u16.to_be_bytes());
        u[22..24].copy_from_slice(&53u16.to_be_bytes());
        let k = parse(&u).unwrap();
        assert!(k.has_ports && k.first_fragment);
        assert_eq!((k.sport, k.dport), (5353, 53));
    }

    #[test]
    fn tiny_v6_first_fragment_still_names_its_ports() {
        let mut p = vec![0u8; 40 + 8 + 8];
        p[0] = 0x60;
        p[4..6].copy_from_slice(&16u16.to_be_bytes());
        p[6] = 44;
        p[40] = 6;
        p[43] = 0x01; // offset zero, M set
        p[44..48].copy_from_slice(&0xdead_beefu32.to_be_bytes());
        p[48..50].copy_from_slice(&5555u16.to_be_bytes());
        p[50..52].copy_from_slice(&443u16.to_be_bytes());
        let k = parse(&p).unwrap();
        assert!(k.fragmented && k.first_fragment && k.has_ports);
        assert_eq!((k.sport, k.dport), (5555, 443));
        assert_eq!(k.frag_id, 0xdead_beef);
    }

    #[test]
    fn truncated_rejected() {
        assert!(parse(&[0u8; 5]).is_none());
        assert!(parse(&[]).is_none());
    }
}
