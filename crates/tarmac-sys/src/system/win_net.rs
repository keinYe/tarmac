//! Which `GetIfTable2` rows are physical network interfaces. Identical to v3's
//! `cmd/tarmac-native/net.go`, and unit-tested on every host.

use super::NetCounters;

pub(crate) const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
pub(crate) const IF_TYPE_TUNNEL: u32 = 131;
pub(crate) const FLAG_HARDWARE_INTERFACE: u8 = 1 << 0;
pub(crate) const FLAG_FILTER_INTERFACE: u8 = 1 << 1;

#[derive(Debug, Clone)]
pub(crate) struct NetInterface {
    pub hardware: bool,
    pub filter: bool,
    pub kind: u32,
    pub alias: String,
    pub description: String,
    pub in_octets: u64,
    pub out_octets: u64,
}

const VIRTUAL_KEYWORDS: [&str; 15] = [
    "vethernet",
    "loopback",
    "hyper-v virtual",
    "wsl",
    "wireguard",
    "tailscale",
    "zerotier",
    "tap-windows",
    "wintun",
    "vmware",
    "virtualbox",
    "vboxnet",
    "npcap",
    "teredo",
    "isatap",
];

/// Keeps hardware interfaces and excludes NDIS filter layers, loopback, tunnels and known
/// virtual adapters so traffic is not double-counted. A disconnected adapter is kept: its
/// counters are history, and dropping them would make the total step backward.
pub(crate) fn is_physical(item: &NetInterface) -> bool {
    if !item.hardware
        || item.filter
        || item.kind == IF_TYPE_SOFTWARE_LOOPBACK
        || item.kind == IF_TYPE_TUNNEL
    {
        return false;
    }
    let alias = item.alias.to_lowercase();
    let description = item.description.to_lowercase();
    !VIRTUAL_KEYWORDS
        .iter()
        .any(|keyword| alias.contains(keyword) || description.contains(keyword))
}

pub(crate) fn sum(items: impl IntoIterator<Item = NetInterface>) -> NetCounters {
    items
        .into_iter()
        .filter(is_physical)
        .fold(NetCounters::default(), |total, item| NetCounters {
            rx: total.rx.wrapping_add(item.in_octets),
            tx: total.tx.wrapping_add(item.out_octets),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(
        hardware: bool,
        filter: bool,
        kind: u32,
        alias: &str,
        description: &str,
        in_octets: u64,
        out_octets: u64,
    ) -> NetInterface {
        NetInterface {
            hardware,
            filter,
            kind,
            alias: alias.into(),
            description: description.into(),
            in_octets,
            out_octets,
        }
    }

    #[test]
    fn sum_filters_non_physical_interfaces() {
        let items = vec![
            item(
                true,
                false,
                6,
                "Ethernet",
                "Realtek PCIe GbE Family Controller",
                1000,
                200,
            ),
            // Disconnected Wi-Fi retains historical counters so totals never step backward.
            item(true, false, 71, "Wi-Fi", "Intel(R) Wi-Fi 6 AX201", 500, 50),
            item(
                true,
                true,
                6,
                "Ethernet-WFP",
                "WFP Native MAC Layer LightWeight Filter",
                9000,
                9000,
            ),
            item(
                false,
                false,
                6,
                "Hyper-V Switch",
                "Microsoft Hyper-V Switch",
                7000,
                7000,
            ),
            item(
                true,
                false,
                IF_TYPE_SOFTWARE_LOOPBACK,
                "Loopback Pseudo-Interface 1",
                "Software Loopback",
                7000,
                7000,
            ),
            item(
                true,
                false,
                IF_TYPE_TUNNEL,
                "Tunnel",
                "Microsoft Teredo Tunneling Adapter",
                7000,
                7000,
            ),
            item(
                true,
                false,
                6,
                "vEthernet (WSL)",
                "Hyper-V Virtual Ethernet Adapter",
                7000,
                7000,
            ),
            item(true, false, 6, "wg0", "WireGuard Tunnel", 7000, 7000),
            item(true, false, 6, "Tailscale", "Tailscale Tunnel", 7000, 7000),
            item(
                true,
                false,
                6,
                "VMnet8",
                "VMware Virtual Ethernet Adapter",
                7000,
                7000,
            ),
        ];
        assert_eq!(sum(items), NetCounters { rx: 1500, tx: 250 });
        assert_eq!(sum(Vec::new()), NetCounters::default());
    }

    #[test]
    fn flag_bits_match_mib_if_row2() {
        assert_eq!(FLAG_HARDWARE_INTERFACE, 0b01);
        assert_eq!(FLAG_FILTER_INTERFACE, 0b10);
    }
}
