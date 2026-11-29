//! Link-layer identity for a directly connected device.
//!
//! Windows' neighbour table says which hardware address an IP address was
//! last seen at. An entry that is stale or being probed still names the
//! device packets to that address go to, so it counts; only an entry
//! Windows couldn't resolve has no address to give.
use crate::stream_gate::Peer;

#[cfg(not(windows))]
pub fn hardware_address(_: Peer) -> Option<String> {
    None
}

#[cfg(windows)]
pub fn hardware_address(peer: Peer) -> Option<String> {
    use windows::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIpNetTable2};
    use windows::Win32::Networking::WinSock::{NlnsIncomplete, NlnsUnreachable, AF_INET, AF_INET6};
    let family = if peer.ip.is_ipv4() { AF_INET } else { AF_INET6 };
    let mut table = std::ptr::null_mut();
    unsafe {
        GetIpNetTable2(family, &mut table).ok().ok()?;
        let rows =
            std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize);
        let mut found = rows.iter().filter_map(|row| {
            let ip: std::net::IpAddr = if family == AF_INET {
                row.Address.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes().into()
            } else {
                row.Address.Ipv6.sin6_addr.u.Byte.into()
            };
            let len = row.PhysicalAddressLength as usize;
            (ip == peer.ip
                && (peer.scope == 0 || row.InterfaceIndex == peer.scope)
                && ![NlnsUnreachable, NlnsIncomplete].contains(&row.State)
                && len > 0)
                .then(|| row.PhysicalAddress.get(..len))
                .flatten()
        });
        let mac = found
            .next()
            .filter(|a| found.all(|b| a == &b) && a.iter().any(|b| *b != 0))
            .map(|addr| addr.iter().map(|b| format!("{b:02x}")).collect());
        FreeMibTable(table.cast());
        mac
    }
}
