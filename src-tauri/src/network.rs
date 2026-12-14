//! Identifies the network this laptop is on, without special permissions, so the Host
//! can listen only on networks the user has approved (security review F2).
//!
//! A network is identified by the hardware (MAC) address of its default router, read
//! from `/proc/net/route` and `/proc/net/arp`. This works for Wi-Fi and wired networks
//! alike. It is not a strong authenticator, since someone on a hostile network can
//! imitate a router's MAC, but it stops the Host from listening by accident on hotel,
//! café or other unknown networks. Packets are still authenticated by the pairing key.

use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, UdpSocket};

const RTF_UP: u32 = 0x1;
const RTF_GATEWAY: u32 = 0x2;
const ATF_COM: u32 = 0x2;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkId {
    /// Lowercase MAC address of the default router.
    pub id: String,
    /// Human-readable description, e.g. "router 192.168.8.1 via wlo1".
    pub label: String,
}

/// The network of the current default route, or `None` when offline, when there is
/// no router (e.g. a direct cable), or before the router's address has been resolved.
pub fn current() -> Option<NetworkId> {
    let route = std::fs::read_to_string("/proc/net/route").ok()?;
    let (interface, gateway) = default_gateway(&route)?;
    let arp = std::fs::read_to_string("/proc/net/arp").ok()?;
    match gateway_mac(&arp, gateway, &interface) {
        Some(mac) => Some(NetworkId {
            id: mac,
            label: format!("router {gateway} via {interface}"),
        }),
        None => {
            resolve(gateway);
            None
        }
    }
}

/// Asks the kernel to resolve the router's MAC: one empty datagram to the router's
/// discard port, which any system sends to its router routinely anyway.
fn resolve(gateway: Ipv4Addr) {
    if let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) {
        let _ = socket.send_to(&[], (gateway, 9));
    }
}

/// The interface and router of the lowest-metric default route.
fn default_gateway(route: &str) -> Option<(String, Ipv4Addr)> {
    route
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [
                interface,
                destination,
                gateway,
                flags,
                _,
                _,
                metric,
                mask,
                ..,
            ] = fields.as_slice()
            else {
                return None;
            };
            let flags = u32::from_str_radix(flags, 16).ok()?;
            if *destination != "00000000"
                || *mask != "00000000"
                || flags & (RTF_UP | RTF_GATEWAY) != RTF_UP | RTF_GATEWAY
            {
                return None;
            }
            // The kernel prints the address as a host-order (little-endian) integer.
            let gateway = Ipv4Addr::from(u32::from_str_radix(gateway, 16).ok()?.to_le_bytes());
            let metric: u32 = metric.parse().ok()?;
            Some((metric, interface.to_string(), gateway))
        })
        .min_by_key(|(metric, _, _)| *metric)
        .map(|(_, interface, gateway)| (interface, gateway))
}

/// The router's MAC from the ARP table, if resolved on that interface.
fn gateway_mac(arp: &str, gateway: Ipv4Addr, interface: &str) -> Option<String> {
    let gateway = gateway.to_string();
    arp.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [ip, _, flags, mac, _, device] = fields.as_slice() else {
            return None;
        };
        let flags = u32::from_str_radix(flags.trim_start_matches("0x"), 16).ok()?;
        let mac = mac.to_ascii_lowercase();
        let valid = mac.len() == 17
            && mac
                .split(':')
                .all(|part| part.len() == 2 && part.chars().all(|c| c.is_ascii_hexdigit()))
            && mac != "00:00:00:00:00:00";
        (*ip == gateway && *device == interface && flags & ATF_COM != 0 && valid).then_some(mac)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROUTE: &str = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0
eth0\t00000000\t0108A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
wlo1\t00000000\tFE01A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0
wlo1\t0001A8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF\t0\t0\t0
";

    const ARP: &str = "\
IP address       HW type     Flags       HW address            Mask     Device
192.168.1.254    0x1         0x2         BC:9A:8E:E7:C8:14     *        wlo1
192.168.8.1      0x1         0x2         94:83:c4:01:02:03     *        eth0
192.168.8.7      0x1         0x0         00:00:00:00:00:00     *        eth0
";

    #[test]
    fn picks_the_lowest_metric_default_route() {
        assert_eq!(
            default_gateway(ROUTE),
            Some(("eth0".to_string(), Ipv4Addr::new(192, 168, 8, 1)))
        );
        let wifi_only: String = ROUTE
            .lines()
            .filter(|l| !l.starts_with("eth0"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            default_gateway(&wifi_only),
            Some(("wlo1".to_string(), Ipv4Addr::new(192, 168, 1, 254)))
        );
    }

    #[test]
    fn no_default_route_means_unknown_network() {
        let local_only = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n\
                          wlo1\t0001A8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF\n";
        assert_eq!(default_gateway(local_only), None);
        // A point-to-point default route (some VPNs) has no router to identify.
        let tunnel = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n\
                      wg0\t00000000\t00000000\t0001\t0\t0\t0\t00000000\n";
        assert_eq!(default_gateway(tunnel), None);
    }

    #[test]
    fn reads_only_resolved_router_entries_on_the_route_interface() {
        let router = Ipv4Addr::new(192, 168, 1, 254);
        assert_eq!(
            gateway_mac(ARP, router, "wlo1").as_deref(),
            Some("bc:9a:8e:e7:c8:14")
        );
        assert_eq!(gateway_mac(ARP, router, "eth0"), None, "wrong interface");
        assert_eq!(
            gateway_mac(ARP, Ipv4Addr::new(192, 168, 8, 7), "eth0"),
            None,
            "incomplete"
        );
        assert_eq!(
            gateway_mac(ARP, Ipv4Addr::new(10, 0, 0, 1), "wlo1"),
            None,
            "absent"
        );
        assert_eq!(
            gateway_mac("garbage\nnot an arp line", router, "wlo1"),
            None
        );
    }
}
