//! `/proc/net` tcp and udp tables. The address word is the kernel's little-endian hex, and the
//! port is a separate hex field that is not byte-swapped.

use super::Protocol;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub(super) struct ParsedSocket {
    pub protocol: Protocol,
    pub address: IpAddr,
    pub port: u16,
    pub inode: u64,
    pub uid: u32,
    pub tcp_listen: bool,
    pub udp_bind: bool,
}

pub(super) fn parse(text: &str, protocol: Protocol, ipv6: bool) -> Option<Vec<ParsedSocket>> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.contains("local_address") {
            continue;
        }
        rows.push(parse_line(line, protocol, ipv6)?);
    }
    Some(rows)
}

fn parse_line(line: &str, protocol: Protocol, ipv6: bool) -> Option<ParsedSocket> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    if fields.len() < 10 {
        return None;
    }
    let (address, port) = parse_endpoint(fields[1], ipv6)?;
    let state = u8::from_str_radix(fields[3], 16).ok()?;
    let uid = fields[7].parse().ok()?;
    let inode = fields[9].parse().ok()?;
    Some(ParsedSocket {
        protocol,
        address,
        port,
        inode,
        uid,
        tcp_listen: protocol == Protocol::Tcp && state == 0x0A,
        udp_bind: protocol == Protocol::Udp && matches!(state, 0x01 | 0x07),
    })
}

fn parse_endpoint(text: &str, ipv6: bool) -> Option<(IpAddr, u16)> {
    let (address, port) = text.rsplit_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let address = if ipv6 {
        parse_ipv6(address)?
    } else {
        parse_ipv4(address)?
    };
    Some((address, port))
}

fn parse_ipv4(hex: &str) -> Option<IpAddr> {
    if hex.len() != 8 {
        return None;
    }
    let word = u32::from_str_radix(hex, 16).ok()?;
    Some(IpAddr::V4(Ipv4Addr::from(word.to_le_bytes())))
}

fn parse_ipv6(hex: &str) -> Option<IpAddr> {
    if hex.len() != 32 {
        return None;
    }
    let mut bytes = [0u8; 16];
    for (index, chunk) in hex.as_bytes().chunks(8).enumerate() {
        let text = std::str::from_utf8(chunk).ok()?;
        let word = u32::from_str_radix(text, 16).ok()?;
        bytes[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    Some(IpAddr::V6(Ipv6Addr::from(bytes)))
}

#[cfg(test)]
mod tests {
    use super::super::{
        inventory_from, Account, LivePid, Protocol, RawComputer, RawHolder, RawOs, RawSection,
        Section,
    };
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use std::path::PathBuf;

    const TCP: &str = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0A0200C0:C0E3 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 10 1 0000000000000000 100 0 0 10 0
   1: 0A0200C0:C0E3 00000000:0000 06 00000000:00000000 00:00000000 00000000     0        0 0 1 0000000000000000 100 0 0 10 0
   2: 0B0200C0:C0E3 0C0200C0:01BB 01 00000000:00000000 00:00000000 00000000  1000        0 20 1 0000000000000000 100 0 0 10 0
";

    const TCP6: &str = "\
  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: B80D0120000000000000000010000000:C0E3 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 30 1 0000000000000000 100 0 0 10 0
";

    const UDP: &str = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0A0200C0:C0E3 00000000:0000 07 00000000:00000000 00:00000000 00000000  1000        0 40 1 0000000000000000 100 0 0 10 0
   1: 0B0200C0:C0E3 0C0200C0:01BB 01 00000000:00000000 00:00000000 00000000  1000        0 41 1 0000000000000000 100 0 0 10 0
   2: 0C0200C0:C0E3 00000000:0000 06 00000000:00000000 00:00000000 00000000  1000        0 42 1 0000000000000000 100 0 0 10 0
";

    #[test]
    fn time_wait_is_not_listen_and_only_a_real_listen_pid_remains() {
        assert_eq!(rdx_control::PUBLIC_PORT, 0xC0E3);
        let tcp = parse(TCP, Protocol::Tcp, false).expect("tcp table");
        assert!(tcp[0].tcp_listen);
        assert_eq!(tcp[0].port, rdx_control::PUBLIC_PORT);
        assert_eq!(tcp[0].address, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)));
        assert_eq!(tcp[0].inode, 10);
        assert_eq!(tcp[0].uid, 0);
        assert_eq!(tcp[2].uid, 1000);
        assert!(!tcp[1].tcp_listen, "TIME_WAIT labeled as listen");
        assert_eq!(tcp[1].inode, 0);
        assert!(!tcp[2].tcp_listen, "established labeled as listen");
        assert_eq!(tcp[2].address, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 11)));
        assert_eq!(tcp[2].inode, 20);

        let tcp6 = parse(TCP6, Protocol::Tcp, true).expect("tcp6 table");
        assert!(tcp6[0].tcp_listen);
        assert_eq!(
            tcp6[0].address,
            IpAddr::V6(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 0x10))
        );

        let udp = parse(UDP, Protocol::Udp, false).expect("udp table");
        assert!(udp[0].udp_bind);
        assert!(udp[1].udp_bind);
        assert!(!udp[2].udp_bind);
        assert!(!udp[0].tcp_listen);

        let owners = [(10u64, 9u32), (20, 9), (30, 9), (40, 9), (41, 9), (42, 9)];
        let mut holders = Vec::new();
        for row in tcp.iter().chain(&tcp6).chain(&udp) {
            let pid = owners
                .iter()
                .find(|(inode, _)| *inode == row.inode)
                .map(|(_, pid)| *pid)
                .unwrap_or(0);
            holders.push(RawHolder {
                protocol: row.protocol,
                address: row.address,
                port: row.port,
                pid,
                image: Some(PathBuf::from("/usr/bin/other")),
                account: Account::Unix { uid: 1000 },
                tcp_listen: row.tcp_listen,
                udp_bind: row.udp_bind,
            });
        }
        let found = inventory_from(RawComputer {
            processes: RawSection::Read(Vec::new()),
            holders: RawSection::Read(holders),
            controls: Vec::new(),
            windows: RawOs::NotThisOs,
            macos: RawOs::NotThisOs,
            linux: RawOs::NotThisOs,
        });
        let Section::Read(rows) = &found.holders else {
            panic!("holders unread");
        };
        let keys: Vec<_> = rows
            .iter()
            .map(|row| (row.protocol, row.address, row.pid.map(LivePid::get)))
            .collect();
        assert_eq!(
            keys,
            vec![
                (
                    Protocol::Tcp,
                    crate::host_inventory::HolderAddress::Ip(IpAddr::V4(Ipv4Addr::new(
                        192, 0, 2, 10
                    ))),
                    Some(9),
                ),
                (
                    Protocol::Tcp,
                    crate::host_inventory::HolderAddress::Ip(IpAddr::V6(Ipv6Addr::new(
                        0x2001, 0x0db8, 0, 0, 0, 0, 0, 0x10,
                    ))),
                    Some(9),
                ),
                (
                    Protocol::Udp,
                    crate::host_inventory::HolderAddress::Ip(IpAddr::V4(Ipv4Addr::new(
                        192, 0, 2, 10
                    ))),
                    Some(9),
                ),
                (
                    Protocol::Udp,
                    crate::host_inventory::HolderAddress::Ip(IpAddr::V4(Ipv4Addr::new(
                        192, 0, 2, 11
                    ))),
                    Some(9),
                ),
            ]
        );
    }

    #[test]
    fn a_short_proc_net_line_rejects_the_whole_table() {
        let text = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0A0200C0:C0E3 00000000:0000 0A
";
        assert!(parse(text, Protocol::Tcp, false).is_none());
    }
}
