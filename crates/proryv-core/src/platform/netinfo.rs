//! Адаптеры и маршруты через WinAPI. Раньше для этого запускался PowerShell: каждый
//! запрос занимал секунды, и окно на это время зависало.

use std::net::Ipv4Addr;

use windows_sys::Win32::{
    NetworkManagement::{
        IpHelper::{
            FreeMibTable, GetAdaptersAddresses, GetIpForwardTable2, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
            GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH, MIB_IPFORWARD_TABLE2,
        },
        Ndis::IfOperStatusUp,
    },
    Networking::WinSock::{AF_INET, AF_UNSPEC, SOCKADDR_IN},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adapter {
    pub index: u32,
    pub index_v6: u32,
    pub description: String,
    pub v4: Vec<Ipv4Addr>,
    pub metric: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefaultRoute {
    pub index: u32,
    pub metric: u32,
}

/// Строка UTF-16 с нулём в конце.
unsafe fn wide(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut n = 0;
    while *p.add(n) != 0 {
        n += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
}

/// Работающие сетевые адаптеры.
pub fn adapters() -> Vec<Adapter> {
    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 32 * 1024u32;
    // Список мог вырасти между вызовами — пробуем несколько раз. u64 — ради выравнивания.
    for _ in 0..4 {
        let mut buf = vec![0u64; size as usize / 8 + 1];
        let first = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        let err = unsafe { GetAdaptersAddresses(AF_UNSPEC as u32, flags, std::ptr::null(), first, &mut size) };
        if err == ERROR_BUFFER_OVERFLOW {
            continue;
        }
        if err != 0 {
            return vec![];
        }
        let mut out = Vec::new();
        let mut p = first as *const IP_ADAPTER_ADDRESSES_LH;
        while !p.is_null() {
            let a = unsafe { &*p };
            if a.OperStatus == IfOperStatusUp {
                let mut v4 = Vec::new();
                let mut u = a.FirstUnicastAddress;
                while !u.is_null() {
                    let sa = unsafe { (*u).Address.lpSockaddr };
                    if !sa.is_null() && unsafe { (*sa).sa_family } == AF_INET {
                        let sin = unsafe { &*sa.cast::<SOCKADDR_IN>() };
                        v4.push(Ipv4Addr::from(u32::from_be(unsafe { sin.sin_addr.S_un.S_addr })));
                    }
                    u = unsafe { (*u).Next };
                }
                out.push(Adapter {
                    index: unsafe { a.Anonymous1.Anonymous.IfIndex },
                    index_v6: a.Ipv6IfIndex,
                    description: unsafe { wide(a.Description) },
                    v4,
                    metric: a.Ipv4Metric,
                });
            }
            p = a.Next;
        }
        return out;
    }
    vec![]
}

/// Маршруты IPv4 «в интернет» (0.0.0.0/0).
pub fn default_routes() -> Vec<DefaultRoute> {
    let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
    if unsafe { GetIpForwardTable2(AF_INET, &mut table) } != 0 || table.is_null() {
        return vec![];
    }
    let rows = unsafe { std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize) };
    let out = rows
        .iter()
        .filter(|r| r.DestinationPrefix.PrefixLength == 0)
        .map(|r| DefaultRoute { index: r.InterfaceIndex, metric: r.Metric })
        .collect();
    unsafe { FreeMibTable(table.cast()) };
    out
}

/// IPv4 адаптера с лучшим маршрутом в интернет, который не VPN.
pub fn pick_direct(adapters: &[Adapter], routes: &[DefaultRoute], is_tunnel: impl Fn(&str) -> bool) -> Option<Ipv4Addr> {
    routes
        .iter()
        .filter_map(|r| {
            let a = adapters.iter().find(|a| a.index == r.index)?;
            let ip = *a.v4.iter().find(|ip| !ip.is_link_local() && !ip.is_loopback())?;
            (!is_tunnel(&a.description)).then_some((r.metric.saturating_add(a.metric), ip))
        })
        .min_by_key(|(m, _)| *m)
        .map(|(_, ip)| ip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_skips_vpn_and_takes_lowest_metric() {
        let a = |index, d: &str, ip: [u8; 4], metric| Adapter { index, index_v6: index, description: d.into(), v4: vec![ip.into()], metric };
        let list = [a(1, "sing-tun Tunnel", [172, 19, 0, 1], 0), a(2, "Realtek", [192, 168, 1, 5], 25), a(3, "Wi-Fi", [192, 168, 1, 9], 50)];
        let routes = [1, 2, 3].map(|index| DefaultRoute { index, metric: 0 });
        assert_eq!(pick_direct(&list, &routes, |d| d.contains("Tunnel")), Some(Ipv4Addr::new(192, 168, 1, 5)));
        assert_eq!(pick_direct(&list[..1], &routes, |d| d.contains("Tunnel")), None);
    }

    #[test]
    fn real_adapters_are_read_quickly() {
        let t = std::time::Instant::now();
        assert!(!adapters().is_empty(), "хотя бы loopback есть всегда");
        default_routes();
        assert!(t.elapsed().as_millis() < 1500);
    }
}
