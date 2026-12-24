//! Network tables and adapters: who owns which socket, which
//! local addresses are physical, and where the default route is.

use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
use windows_sys::Win32::NetworkManagement::IpHelper::*;
use windows_sys::Win32::Networking::WinSock::*;

use super::etw::IpClass;

/// One owned socket, normalized for both families.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Sock {
    pub pid: u32,
    pub proto: u8, // 6 tcp, 17 udp
    pub v6: bool,
    pub local: [u8; 16],
    pub lport: u16,
    pub remote: [u8; 16],
    pub rport: u16,
    pub state: u32, // MIB_TCP_STATE; 0 for udp
}

fn port_be(v: u32) -> u16 {
    // Table ports are network order in the low word.
    ((v & 0xff) << 8 | ((v >> 8) & 0xff)) as u16
}

fn v4_bytes(v: u32) -> [u8; 16] {
    let b = v.to_le_bytes(); // network order in memory
    let mut out = [0u8; 16];
    out[..4].copy_from_slice(&b);
    out
}

/// One family/protocol table, or None when Windows would
/// not answer. Failure used to read as an empty table, and
/// the sampler published that empty port map over the good
/// one, wiping engine attribution for a whole scan cycle
/// (a capped or blocked app's packets passed unshaped
/// until the next scan). None lets the caller keep the
/// previous map instead.
fn read_table(family: u32, tcp: bool) -> Option<Vec<Sock>> {
    let table_kind = if tcp {
        TCP_TABLE_OWNER_PID_ALL
    } else {
        UDP_TABLE_OWNER_PID
    };
    unsafe {
        // Size-then-fill, retried: if the table grows between
        // the two calls the fill answers ERROR_INSUFFICIENT_
        // BUFFER (122). Returning empty there emptied the
        // engine's fallback attribution for a whole scan cycle.
        const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
        let mut buf = super::AlignedBuf::new(0);
        let mut filled = false;
        for _ in 0..3 {
            let mut size = 0u32;
            if tcp {
                GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, family, table_kind, 0);
            } else {
                GetExtendedUdpTable(std::ptr::null_mut(), &mut size, 0, family, table_kind, 0);
            }
            buf.resize(size as usize + 4096);
            let mut fill_size = buf.len() as u32;
            let rc = if tcp {
                GetExtendedTcpTable(
                    buf.as_mut_ptr() as *mut _,
                    &mut fill_size,
                    0,
                    family,
                    table_kind,
                    0,
                )
            } else {
                GetExtendedUdpTable(
                    buf.as_mut_ptr() as *mut _,
                    &mut fill_size,
                    0,
                    family,
                    table_kind,
                    0,
                )
            };
            if rc == ERROR_SUCCESS {
                filled = true;
                break;
            }
            if rc != ERROR_INSUFFICIENT_BUFFER {
                return None;
            }
        }
        if !filled {
            return None;
        }
        let n = *(buf.as_ptr() as *const u32) as usize;
        let mut out = Vec::with_capacity(n.min(8192));
        if family == AF_INET as u32 {
            if tcp {
                let rows = buf.as_ptr().add(4) as *const MIB_TCPROW_OWNER_PID;
                let fit = buf.len().saturating_sub(4) / std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
                for i in 0..n.min(fit) {
                    let r = &*rows.add(i);
                    out.push(Sock {
                        pid: r.dwOwningPid,
                        proto: 6,
                        v6: false,
                        local: v4_bytes(r.dwLocalAddr),
                        lport: port_be(r.dwLocalPort),
                        remote: v4_bytes(r.dwRemoteAddr),
                        rport: port_be(r.dwRemotePort),
                        state: r.dwState,
                    });
                }
            } else {
                let rows = buf.as_ptr().add(4) as *const MIB_UDPROW_OWNER_PID;
                let fit = buf.len().saturating_sub(4) / std::mem::size_of::<MIB_UDPROW_OWNER_PID>();
                for i in 0..n.min(fit) {
                    let r = &*rows.add(i);
                    out.push(Sock {
                        pid: r.dwOwningPid,
                        proto: 17,
                        v6: false,
                        local: v4_bytes(r.dwLocalAddr),
                        lport: port_be(r.dwLocalPort),
                        remote: [0; 16],
                        rport: 0,
                        state: 0,
                    });
                }
            }
        } else if tcp {
            let rows = buf.as_ptr().add(4) as *const MIB_TCP6ROW_OWNER_PID;
            let fit = buf.len().saturating_sub(4) / std::mem::size_of::<MIB_TCP6ROW_OWNER_PID>();
            for i in 0..n.min(fit) {
                let r = &*rows.add(i);
                out.push(Sock {
                    pid: r.dwOwningPid,
                    proto: 6,
                    v6: true,
                    local: r.ucLocalAddr,
                    lport: port_be(r.dwLocalPort),
                    remote: r.ucRemoteAddr,
                    rport: port_be(r.dwRemotePort),
                    state: r.dwState,
                });
            }
        } else {
            let rows = buf.as_ptr().add(4) as *const MIB_UDP6ROW_OWNER_PID;
            let fit = buf.len().saturating_sub(4) / std::mem::size_of::<MIB_UDP6ROW_OWNER_PID>();
            for i in 0..n.min(fit) {
                let r = &*rows.add(i);
                out.push(Sock {
                    pid: r.dwOwningPid,
                    proto: 17,
                    v6: true,
                    local: r.ucLocalAddr,
                    lport: port_be(r.dwLocalPort),
                    remote: [0; 16],
                    rport: 0,
                    state: 0,
                });
            }
        }
        Some(out)
    }
}

/// Join the four family/protocol tables, or None if any one
/// failed: a partial table published whole would wipe the
/// failed family's attribution just as an empty one did.
fn combine_tables(parts: Vec<Option<Vec<Sock>>>) -> Option<Vec<Sock>> {
    let mut v = Vec::new();
    for part in parts {
        v.extend(part?);
    }
    Some(v)
}

/// All owned TCP + UDP sockets, both families, or None when
/// any table read failed (keep the previous scan).
pub fn sockets_checked() -> Option<Vec<Sock>> {
    combine_tables(vec![
        read_table(AF_INET as u32, true),
        read_table(AF_INET6 as u32, true),
        read_table(AF_INET as u32, false),
        read_table(AF_INET6 as u32, false),
    ])
}

pub struct Adapter {
    pub if_index: u32,
    pub if_type: u32,
    pub guid: String,
    pub name: String,
    pub v4: Vec<u32>,
    pub v6: Vec<[u8; 16]>,
    /// OperStatus == Up. A down adapter's stale addresses must
    /// not classify traffic or receive Game Boost tweaks.
    pub up: bool,
}

fn virtual_adapter(desc: &str) -> bool {
    let d = desc.to_lowercase();
    [
        "virtual",
        "hyper-v",
        "tap",
        "vpn",
        "loopback",
        "vmware",
        "virtualbox",
        "wan miniport",
    ]
    .iter()
    .any(|k| d.contains(k))
}

/// Physical-adapter address sets for the traffic classifier.
pub fn ip_class(adapters: &[Adapter]) -> IpClass {
    let mut c = IpClass::default();
    for a in adapters {
        let wire = a.up
            && (a.if_type == IF_TYPE_ETHERNET_CSMACD || a.if_type == IF_TYPE_IEEE80211)
            && !virtual_adapter(&a.name);
        if wire {
            c.v4_wire.extend(a.v4.iter().copied());
            // Dual-stack sockets report v4 rides as mapped v6
            // local addresses; without the mapped form those
            // bytes classify as tunnel and the rows stop summing
            // to the header.
            for v4 in &a.v4 {
                let mut m = [0u8; 16];
                m[10] = 0xff;
                m[11] = 0xff;
                m[12..].copy_from_slice(&v4.to_ne_bytes());
                c.v6_wire.insert(m);
            }
            for v6 in &a.v6 {
                c.v6_wire.insert(*v6);
            }
        }
    }
    c
}

/// The adapter list, or None when Windows would not answer.
/// Failure used to read as "no adapters", and the sampler
/// published that empty address class over the good one,
/// classifying every physical address as tunnel traffic
/// until the next scan. None lets the caller keep the
/// previous class. ERROR_NO_DATA (232) is a real answer —
/// no adapter addresses exist — and reads as an empty list.
pub fn adapters_checked() -> Option<Vec<Adapter>> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 16 * 1024u32;
    let mut buf = super::AlignedBuf::new(size as usize);
    let family = AF_UNSPEC as u32;
    // Retry while the adapter list keeps outgrowing the buffer
    // (an adapter arriving mid-call): one retry was not enough
    // on a busy machine and the whole list read as empty.
    let mut rc = ERROR_BUFFER_OVERFLOW;
    for _ in 0..4 {
        rc = unsafe {
            GetAdaptersAddresses(
                family,
                flags,
                std::ptr::null(),
                buf.as_mut_ptr() as *mut _,
                &mut size,
            )
        };
        if rc != ERROR_BUFFER_OVERFLOW {
            break;
        }
        buf.resize(size as usize);
    }
    if rc == 232 {
        // ERROR_NO_DATA: genuinely no adapter addresses.
        return Some(Vec::new());
    }
    if rc != ERROR_SUCCESS {
        return None;
    }
    let mut out = Vec::new();
    unsafe {
        let mut cur = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !cur.is_null() {
            let a = &*cur;
            // AdapterName is the one ANSI field in this struct
            // (a GUID string); Description and the rest are wide.
            // Reading it as UTF-16 produced a garbage GUID that
            // matched nothing in the registry.
            let guid = {
                let mut b = Vec::new();
                let mut p = a.AdapterName;
                while !p.is_null() && *p != 0 {
                    b.push(*p);
                    p = p.add(1);
                }
                String::from_utf8_lossy(&b).into_owned()
            };
            let name = if a.Description.is_null() {
                String::new()
            } else {
                super::from_wide(std::slice::from_raw_parts(
                    a.Description as *const u16,
                    wcslen(a.Description as *const u16),
                ))
            };
            let mut v4 = Vec::new();
            let mut v6 = Vec::new();
            let mut ua = a.FirstUnicastAddress;
            while !ua.is_null() {
                let u = &*ua;
                let sa = u.Address.lpSockaddr;
                if !sa.is_null() {
                    if (*sa).sa_family == AF_INET {
                        let sin = sa as *const SOCKADDR_IN;
                        v4.push((*sin).sin_addr.S_un.S_addr);
                    } else if (*sa).sa_family == AF_INET6 {
                        let sin6 = sa as *const SOCKADDR_IN6;
                        v6.push((*sin6).sin6_addr.u.Byte);
                    }
                }
                ua = u.Next;
            }
            out.push(Adapter {
                if_index: a.Anonymous1.Anonymous.IfIndex,
                if_type: a.IfType,
                guid,
                name,
                v4,
                v6,
                up: a.OperStatus == 1, // IfOperStatusUp
            });
            cur = a.Next;
        }
    }
    Some(out)
}

/// The adapter list; empty when the read fails. For callers
/// with no previous list to keep.
pub fn adapters() -> Vec<Adapter> {
    adapters_checked().unwrap_or_default()
}

unsafe fn wcslen(p: *const u16) -> usize {
    let mut n = 0;
    while *p.add(n) != 0 {
        n += 1;
    }
    n
}

/// The adapter the Game Boost tweaks should target: the one
/// carrying the default route — unless that is a VPN or other
/// virtual tunnel, in which case the physical Ethernet/Wi-Fi
/// adapter underneath is the real target.
pub fn default_adapter(adapters: &[Adapter]) -> Option<&Adapter> {
    let physical = |a: &Adapter| {
        (a.if_type == IF_TYPE_ETHERNET_CSMACD || a.if_type == IF_TYPE_IEEE80211)
            && !virtual_adapter(&a.name)
    };
    let dest = u32::from_le_bytes([8, 8, 8, 8]);
    let mut idx = 0u32;
    let rc = unsafe { GetBestInterface(dest, &mut idx) };
    if rc == ERROR_SUCCESS {
        if let Some(a) = adapters.iter().find(|a| a.if_index == idx) {
            if physical(a) || !adapters.iter().any(&physical) {
                return Some(a);
            }
        }
    }
    // Up only: a down adapter as tweak target or gateway
    // source is a wrong answer wearing a right shape.
    adapters
        .iter()
        .find(|a| physical(a) && a.up && !a.v4.is_empty())
}

/// Format an address for display, in the canonical form (RFC
/// 5952 for v6; mapped v4 shown as plain v4) so it matches the
/// names table and what other tools print.
pub fn ip_str(v6: bool, bytes: &[u8; 16]) -> String {
    if !v6 {
        std::net::Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]).to_string()
    } else {
        let a = std::net::Ipv6Addr::from(*bytes);
        match a.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => a.to_string(),
        }
    }
}
/// End the open IPv4 TCP connections of every process whose image
/// path is `path` (lowercase). The firewall's block applies to new
/// connections only; without this an app kept talking over the
/// connections it already had. Returns how many were reset.
/// (Windows offers no such call for IPv6; those end on their own
/// once the firewall stops their traffic from being re-authorized.)
pub fn reset_tcp_of(path: &str) -> usize {
    let mut size = 0u32;
    let mut reset = 0;
    unsafe {
        GetExtendedTcpTable(
            std::ptr::null_mut(),
            &mut size,
            0,
            AF_INET as u32,
            TCP_TABLE_OWNER_PID_CONNECTIONS,
            0,
        );
        let mut buf = super::AlignedBuf::new(size as usize + 4096);
        // Pass the buffer's real length every call and retry
        // while the table outgrows it: passing the needed size
        // back used to fail the whole reset silently.
        let mut rc = ERROR_BUFFER_OVERFLOW;
        for _ in 0..4 {
            let mut cap = buf.len() as u32;
            rc = GetExtendedTcpTable(
                buf.as_mut_ptr() as *mut _,
                &mut cap,
                0,
                AF_INET as u32,
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            );
            if rc != ERROR_BUFFER_OVERFLOW {
                break;
            }
            buf.resize(cap as usize + 4096);
        }
        if rc != ERROR_SUCCESS {
            return 0;
        }
        let n = (*(buf.as_ptr() as *const u32) as usize).min(65_536);
        let rows = buf.as_ptr().add(4) as *const MIB_TCPROW_OWNER_PID;
        let mut paths: std::collections::HashMap<u32, bool> = std::collections::HashMap::new();
        for i in 0..n {
            let r = &*rows.add(i);
            let mine = *paths.entry(r.dwOwningPid).or_insert_with(|| {
                super::proc::path_of(r.dwOwningPid)
                    .map(|p| p.to_lowercase() == path)
                    .unwrap_or(false)
            });
            if !mine {
                continue;
            }
            let row = MIB_TCPROW_LH {
                Anonymous: MIB_TCPROW_LH_0 {
                    dwState: MIB_TCP_STATE_DELETE_TCB as u32,
                },
                dwLocalAddr: r.dwLocalAddr,
                dwLocalPort: r.dwLocalPort,
                dwRemoteAddr: r.dwRemoteAddr,
                dwRemotePort: r.dwRemotePort,
            };
            if SetTcpEntry(&row) == 0 {
                reset += 1;
            }
        }
    }
    reset
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sock(pid: u32) -> Sock {
        Sock {
            pid,
            proto: 6,
            v6: false,
            local: [0; 16],
            lport: 0,
            remote: [0; 16],
            rport: 0,
            state: 0,
        }
    }

    #[test]
    fn combine_tables_exact() {
        // All four answered: every row, in order.
        let v = combine_tables(vec![
            Some(vec![sock(1), sock(2)]),
            Some(vec![]),
            Some(vec![sock(3)]),
            Some(vec![]),
        ])
        .unwrap();
        assert_eq!(v.iter().map(|s| s.pid).collect::<Vec<_>>(), vec![1, 2, 3]);
        // One failure anywhere: no table at all, so the
        // caller keeps the previous scan whole.
        for i in 0..4 {
            let mut parts: Vec<Option<Vec<Sock>>> = (0..4).map(|_| Some(vec![sock(1)])).collect();
            parts[i] = None;
            assert!(combine_tables(parts).is_none(), "part {i}");
        }
        // Genuinely no sockets is an answer, not a failure.
        assert_eq!(
            combine_tables(vec![Some(vec![]), Some(vec![]), Some(vec![]), Some(vec![])])
                .unwrap()
                .len(),
            0
        );
    }
}
