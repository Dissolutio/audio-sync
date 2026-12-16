//! Identifies the network this laptop is on, without special permissions, so the Host
//! can listen only on networks the user has approved (security review F2).
//!
//! A network is identified by the hardware (MAC) address of its default router, read
//! from `/proc/net/route` and `/proc/net/arp`. This works for Wi-Fi and wired networks
//! alike. It is not a strong authenticator, since someone on a hostile network can
//! imitate a router's MAC, but it stops the Host from listening by accident on hotel,
//! café or other unknown networks. Packets are still authenticated by the pairing key.
//!
//! For display only, a network is also named the way the user knows it: its Wi-Fi
//! name (SSID), or the NetworkManager connection name for a wired link. Anyone can name
//! a Wi-Fi network anything, so names never decide trust.

use serde::{Deserialize, Serialize};
use std::{
    net::{Ipv4Addr, UdpSocket},
    path::Path,
    process::{Command, Stdio},
    sync::Mutex,
    time::{Duration, Instant},
};

/// How long a looked-up network name is reused before asking NetworkManager again.
const NAME_CACHE: Duration = Duration::from_secs(10);
/// Longest a name lookup command may run.
const NAME_TIMEOUT: Duration = Duration::from_millis(1500);
/// Longest name shown (SSIDs are at most 32 bytes; connection names are free text).
const NAME_MAX_CHARS: usize = 64;

const RTF_UP: u32 = 0x1;
const RTF_GATEWAY: u32 = 0x2;
const ATF_COM: u32 = 0x2;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkId {
    /// Lowercase MAC address of the default router.
    pub id: String,
    /// Human-readable description, e.g. `Wi-Fi “Beryl-7” (router 192.168.8.1)`.
    pub label: String,
    /// The Wi-Fi name or wired connection name, when known.
    #[serde(default)]
    pub name: Option<String>,
}

/// The network of the current default route, or `None` when offline, when there is
/// no router (e.g. a direct cable), or before the router's address has been resolved.
/// Cheap (reads two `/proc` files); the label is technical. See [`current_named`].
pub fn current() -> Option<NetworkId> {
    identify().map(|(network, _, _)| network)
}

/// Like [`current`], with the label naming the network as the user knows it.
pub fn current_named() -> Option<NetworkId> {
    let (mut network, interface, gateway) = identify()?;
    if let Some(link) = link_name(&interface, &network.id) {
        network.label = link.label(gateway);
        network.name = Some(link.name);
    }
    Some(network)
}

fn identify() -> Option<(NetworkId, String, Ipv4Addr)> {
    let route = std::fs::read_to_string("/proc/net/route").ok()?;
    let (interface, gateway) = default_gateway(&route)?;
    let arp = std::fs::read_to_string("/proc/net/arp").ok()?;
    match gateway_mac(&arp, gateway, &interface) {
        Some(mac) => Some((
            NetworkId {
                id: mac,
                label: format!("router {gateway} via {interface}"),
                name: None,
            },
            interface,
            gateway,
        )),
        None => {
            resolve(gateway);
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LinkName {
    wifi: bool,
    name: String,
}

impl LinkName {
    fn label(&self, gateway: Ipv4Addr) -> String {
        let kind = if self.wifi { "Wi-Fi" } else { "Wired" };
        format!("{kind} “{}” (router {gateway})", self.name)
    }
}

/// Last looked-up name, keyed by interface and router, so the UI's once-a-second
/// refresh doesn't start a process each time.
static NAME: Mutex<Option<CachedName>> = Mutex::new(None);

struct CachedName {
    interface: String,
    router: String,
    at: Instant,
    name: Option<LinkName>,
}

fn link_name(interface: &str, router: &str) -> Option<LinkName> {
    let mut cache = NAME.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cached) = cache.as_ref()
        && cached.interface == interface
        && cached.router == router
        && cached.at.elapsed() < NAME_CACHE
    {
        return cached.name.clone();
    }
    let wifi = Path::new("/sys/class/net")
        .join(interface)
        .join("wireless")
        .exists();
    let name = if wifi {
        run(
            "nmcli",
            &[
                "-t",
                "-f",
                "IN-USE,SSID",
                "device",
                "wifi",
                "list",
                "ifname",
                interface,
                "--rescan",
                "no",
            ],
        )
        .and_then(|out| active_ssid(&out))
        .or_else(|| run("iw", &["dev", interface, "link"]).and_then(|out| iw_ssid(&out)))
    } else {
        run(
            "nmcli",
            &[
                "-t",
                "-f",
                "GENERAL.CONNECTION",
                "device",
                "show",
                interface,
            ],
        )
        .and_then(|out| connection_name(&out))
    }
    .and_then(|name| clean(&name))
    .map(|name| LinkName { wifi, name });
    *cache = Some(CachedName {
        interface: interface.to_string(),
        router: router.to_string(),
        at: Instant::now(),
        name: name.clone(),
    });
    name
}

/// Runs a lookup command (no shell) and returns its stdout, or `None` if it is
/// missing, fails, or takes longer than [`NAME_TIMEOUT`].
fn run(program: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + NAME_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    let mut output = String::new();
    std::io::Read::read_to_string(child.stdout.as_mut()?, &mut output).ok()?;
    Some(output)
}

/// Splits one `nmcli -t` line into fields: `:` separates them, `\:` and `\\` are
/// escaped characters.
fn terse_fields(line: &str) -> Vec<String> {
    let mut fields = vec![String::new()];
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(escaped) = chars.next() {
                    fields.last_mut().unwrap().push(escaped);
                }
            }
            ':' => fields.push(String::new()),
            c => fields.last_mut().unwrap().push(c),
        }
    }
    fields
}

/// The SSID marked in use in `nmcli -t -f IN-USE,SSID device wifi list` output.
fn active_ssid(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let fields = terse_fields(line);
        (fields.len() == 2 && fields[0] == "*" && !fields[1].is_empty()).then(|| fields[1].clone())
    })
}

/// The SSID in `iw dev <interface> link` output.
fn iw_ssid(output: &str) -> Option<String> {
    output
        .lines()
        .find_map(|line| line.trim().strip_prefix("SSID: ").map(str::to_string))
}

/// The connection in `nmcli -t -f GENERAL.CONNECTION device show` output.
fn connection_name(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let fields = terse_fields(line);
        (fields.len() == 2 && fields[0] == "GENERAL.CONNECTION" && fields[1] != "--")
            .then(|| fields[1].clone())
    })
}

/// Makes a network-supplied name safe and readable to show: no control characters,
/// trimmed, and at most [`NAME_MAX_CHARS`] characters.
fn clean(name: &str) -> Option<String> {
    let name: String = name
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let mut short: String = name.chars().take(NAME_MAX_CHARS).collect();
    if name.chars().count() > NAME_MAX_CHARS {
        short.push('…');
    }
    Some(short)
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
    fn reads_the_active_wifi_name_from_nmcli() {
        let output = " :Neighbours\\: 5G\n*:Beryl-7\n :\n";
        assert_eq!(active_ssid(output).as_deref(), Some("Beryl-7"));
        let escaped = "*:It Hertz when IP\\: \\\\o/\n";
        assert_eq!(
            active_ssid(escaped).as_deref(),
            Some("It Hertz when IP: \\o/")
        );
        assert_eq!(active_ssid(" :Beryl-7\n"), None, "not connected");
        assert_eq!(active_ssid("*:\n"), None, "hidden network");
    }

    #[test]
    fn reads_wifi_name_from_iw_and_wired_connection_from_nmcli() {
        let iw =
            "Connected to bc:9a:8e:e7:c8:14 (on wlo1)\n\tSSID: It Hertz when IP\n\tfreq: 2457\n";
        assert_eq!(iw_ssid(iw).as_deref(), Some("It Hertz when IP"));
        assert_eq!(iw_ssid("Not connected.\n"), None);
        assert_eq!(
            connection_name("GENERAL.CONNECTION:Wired connection 1\n").as_deref(),
            Some("Wired connection 1")
        );
        assert_eq!(connection_name("GENERAL.CONNECTION:--\n"), None);
    }

    #[test]
    fn names_are_cleaned_and_labelled_for_display() {
        assert_eq!(
            clean("  Beryl-7\u{1b}[31m\n").as_deref(),
            Some("Beryl-7 [31m")
        );
        assert_eq!(clean("\t\n"), None);
        let long = "x".repeat(100);
        assert_eq!(clean(&long).unwrap().chars().count(), NAME_MAX_CHARS + 1);
        let router = Ipv4Addr::new(192, 168, 8, 1);
        let wifi = LinkName {
            wifi: true,
            name: "Beryl-7".into(),
        };
        assert_eq!(wifi.label(router), "Wi-Fi “Beryl-7” (router 192.168.8.1)");
        let wired = LinkName {
            wifi: false,
            name: "Wired connection 1".into(),
        };
        assert_eq!(
            wired.label(router),
            "Wired “Wired connection 1” (router 192.168.8.1)"
        );
    }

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
