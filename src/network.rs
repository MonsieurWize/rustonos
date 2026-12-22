//! Network card enumeration and selection.
//!
//! A Windows PC often has several IPv4 cards: the real Ethernet/Wi-Fi adapter plus virtual
//! adapters for Hyper-V, WSL, VPNs and VMs. Sonos discovery and the media-server URLs must use
//! the card that shares the speaker's LAN, so the user can pick one explicitly in Settings.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

/// One usable IPv4 network card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interface {
    pub name: String,
    pub ip: Ipv4Addr,
}

impl Interface {
    /// Whether the adapter name looks like a virtual/VM/VPN card rather than the physical LAN.
    pub fn is_virtual(&self) -> bool {
        is_virtual_name(&self.name)
    }
}

/// The card currently used for discovery and media URLs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Current {
    pub ip: IpAddr,
    /// Matching card from [`interfaces`], when one could be identified.
    pub interface: Option<Interface>,
    /// True when the user has not chosen a card (or the saved card is gone) and we picked one.
    pub automatic: bool,
}

fn is_virtual_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    const VIRTUAL_HINTS: &[&str] = &[
        "vethernet",
        "hyper-v",
        "virtual",
        "vmware",
        "virtualbox",
        "vbox",
        "docker",
        "veth",
        "br-",
        "wsl",
        "tailscale",
        "zerotier",
        "loopback",
        "default switch",
        "natdev",
        "utun",
        "tun",
        "tap",
    ];
    VIRTUAL_HINTS.iter().any(|hint| lower.contains(hint))
}

/// Lists non-loopback IPv4 cards, physical adapters first so automatic mode prefers Ethernet/Wi-Fi.
pub fn interfaces() -> Vec<Interface> {
    let mut list = Vec::new();
    if let Ok(addrs) = if_addrs::get_if_addrs() {
        for iface in addrs {
            let IpAddr::V4(v4) = iface.ip() else {
                continue;
            };
            if v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() {
                continue;
            }
            list.push(Interface {
                name: iface.name,
                ip: v4,
            });
        }
    }
    list.sort_by_cached_key(|iface| {
        (
            iface.is_virtual(),
            !iface.ip.is_private(),
            iface.name.to_ascii_lowercase(),
            iface.ip,
        )
    });
    list
}

/// Resolves the selected card name (or automatic when `None`/missing) to an IP and a card.
pub fn choose(interfaces: &[Interface], selected: Option<&str>) -> Current {
    if let Some(name) = selected {
        if let Some(iface) = interfaces.iter().find(|iface| iface.name == name) {
            return Current {
                ip: IpAddr::V4(iface.ip),
                interface: Some(iface.clone()),
                automatic: false,
            };
        }
    }
    if let Some(iface) = best_automatic(interfaces) {
        return Current {
            ip: IpAddr::V4(iface.ip),
            interface: Some(iface.clone()),
            automatic: true,
        };
    }
    Current {
        ip: fallback_ipv4(),
        interface: None,
        automatic: true,
    }
}

/// Automatic pick: physical private-LAN card first, then any private card, then any card.
fn best_automatic(interfaces: &[Interface]) -> Option<&Interface> {
    interfaces
        .iter()
        .find(|iface| !iface.is_virtual() && iface.ip.is_private())
        .or_else(|| interfaces.iter().find(|iface| iface.ip.is_private()))
        .or_else(|| interfaces.first())
}

/// Automatic IPv4 when no interface list is available: let the routing table pick a source.
fn fallback_ipv4() -> IpAddr {
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(SocketAddr::V4(addr)) = sock.local_addr() {
                return IpAddr::V4(*addr.ip());
            }
        }
    }
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface(name: &str, ip: &str) -> Interface {
        Interface {
            name: name.into(),
            ip: ip.parse().unwrap(),
        }
    }

    #[test]
    fn automatic_prefers_physical_lan_over_virtual_adapters() {
        let interfaces = vec![
            iface("vEthernet (Default Switch)", "192.168.112.1"),
            iface("vEthernet (NatDev)", "192.168.50.1"),
            iface("Ethernet", "192.168.68.66"),
        ];
        let current = choose(&interfaces, None);
        assert!(current.automatic);
        assert_eq!(current.ip, IpAddr::V4("192.168.68.66".parse().unwrap()));
        assert_eq!(current.interface.unwrap().name, "Ethernet");
    }

    #[test]
    fn explicit_selection_wins_and_missing_selection_falls_back() {
        let interfaces = vec![
            iface("vEthernet (Default Switch)", "192.168.112.1"),
            iface("Ethernet", "192.168.68.66"),
        ];
        let chosen = choose(&interfaces, Some("vEthernet (Default Switch)"));
        assert!(!chosen.automatic);
        assert_eq!(chosen.ip, IpAddr::V4("192.168.112.1".parse().unwrap()));

        let missing = choose(&interfaces, Some("Unplugged USB"));
        assert!(missing.automatic);
        assert_eq!(missing.interface.unwrap().name, "Ethernet");
    }

    #[test]
    fn virtual_names_are_detected() {
        assert!(iface("vEthernet (NatDev)", "192.168.50.1").is_virtual());
        assert!(iface("Tailscale", "100.64.0.1").is_virtual());
        assert!(!iface("Ethernet", "192.168.68.66").is_virtual());
        assert!(!iface("Wi-Fi", "192.168.68.70").is_virtual());
    }
}
