//! Linux network interfaces: what kind each one is, from /sys/class/net, and
//! which virtual ones are worth a series.
//!
//! Virtual interfaces carry traffic that is also counted on the physical NIC
//! (a bridge, a bond, a VLAN, a tunnel), so their kinds (`virtual`, `vpn`,
//! `tailscale`) stay out of totals. A container runtime makes and drops
//! interfaces all day, and a series once registered stays: veth pairs and
//! VM taps are never recorded, and the number of virtual interfaces is capped.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]
use crate::sys;
use std::path::Path;

/// Virtual interfaces and tunnels recorded in one run of the daemon, and how many of
/// them may be a container engine's own networks (`br-<12 hex digits>`),
/// which come and go with the projects they belong to.
pub const MAX_VIRTUAL: usize = 16;
pub const MAX_ENGINE_BRIDGES: usize = 8;

const IFF_UP: u64 = 1;
const IFF_LOOPBACK: u64 = 8;

/// The kind of interface `name` (the `if.<name>` info value), None for one
/// that is not recorded. `in_container`: this is a container's own network
/// namespace, where the uplink is one end of a veth pair (or a macvlan).
pub fn kind(net_root: &Path, name: &str, in_container: bool) -> Option<&'static str> {
    let dir = net_root.join(name);
    let has = |f: &str| dir.join(f).exists();
    if name.starts_with("tailscale") {
        return Some("tailscale");
    }
    if name.starts_with("wg") {
        return Some("vpn");
    }
    if has("device") {
        // Skip VF/slave NICs whose master is itself a device-backed NIC
        // (e.g. Azure Accelerated Networking MANA/Mellanox VF enslaved
        // under hv_netvsc eth0) so total rx/tx rates are not doubled;
        // virtual masters (br0, bond0) lack `master/device`.
        if has("master/device") {
            return None;
        }
        return Some(if has("wireless") || has("phy80211") { "wifi" } else { "ether" });
    }
    let read = |f: &str| sys::read_small(dir.join(f));
    if read("flags").and_then(|s| hex(&s)).is_some_and(|f| f & IFF_LOOPBACK != 0) {
        return None;
    }
    // a tap under a bridge is a virtual machine's port
    if has("tun_flags") {
        return if has("master") { None } else { Some("vpn") };
    }
    let uevent = read("uevent").unwrap_or_default();
    let devtype = uevent.lines().find_map(|l| l.strip_prefix("DEVTYPE=")).unwrap_or("");
    if devtype == "wireguard" {
        return Some("vpn");
    }
    if has("bridge") || has("bonding") || devtype == "vlan" {
        return Some("virtual");
    }
    // the container's uplink: linked to an interface in another namespace,
    // and not a port of a bridge in here (containers in this container)
    let linked = matches!((read("ifindex"), read("iflink")), (Some(a), Some(b)) if a != b);
    (in_container && linked && uplink_name(name) && !has("master")).then_some("ether")
}

/// What container engines call a container's own interfaces: eth0, net1
/// (further Kubernetes networks), host0 (systemd-nspawn). The veths that a
/// cluster node in a container, or a container on the host's network, sees
/// of other containers (cali..., lxc..., veth...) are none.
fn uplink_name(name: &str) -> bool {
    ["eth", "net", "host"].iter().any(|p| name.strip_prefix(p).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))
}

/// Whether interfaces of this kind count against `MAX_VIRTUAL`: programs
/// make them under ever new names.
pub fn capped(kind: &str) -> bool {
    matches!(kind, "virtual" | "vpn")
}

/// Whether a virtual interface is up and has carried traffic.
pub fn in_use(net_root: &Path, name: &str) -> bool {
    let read = |f: &str| sys::read_small(net_root.join(name).join(f));
    let bytes = |f: &str| read(f).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    // a bridge with no port, or only dead ones, is "down"; a tunnel "unknown"
    read("flags").and_then(|s| hex(&s)).is_some_and(|f| f & IFF_UP != 0)
        && read("operstate").as_deref() != Some("down")
        && bytes("statistics/rx_bytes").saturating_add(bytes("statistics/tx_bytes")) > 0
}

fn hex(s: &str) -> Option<u64> {
    u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()
}

/// A container engine's bridge named after its network's id.
pub fn engine_bridge(name: &str) -> bool {
    name.strip_prefix("br-").is_some_and(|h| h.len() == 12 && h.bytes().all(|c| c.is_ascii_hexdigit()))
}

/// The `found` virtual interfaces to record beside the `known` ones of this
/// run: named ones first, engine bridges last, within the caps.
pub fn admit(known: &[String], mut found: Vec<String>) -> Vec<String> {
    found.retain(|n| !known.contains(n));
    found.sort_by(|a, b| (engine_bridge(a), a.as_str()).cmp(&(engine_bridge(b), b.as_str())));
    let (mut total, mut engine) = (known.len(), known.iter().filter(|n| engine_bridge(n)).count());
    found.retain(|n| {
        let eng = engine_bridge(n);
        let ok = total < MAX_VIRTUAL && !(eng && engine >= MAX_ENGINE_BRIDGES);
        if ok {
            total += 1;
            engine += usize::from(eng);
        }
        ok
    });
    found
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn put(root: &Path, p: &str, body: &str) {
        let path = root.join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn kinds_of_physical_virtual_and_tunnel_interfaces() {
        let tmp = crate::store::TmpDir::new("netkind");
        let r = &tmp.0;
        let link = |to: &str, at: &str| std::os::unix::fs::symlink(to, r.join(at)).unwrap();
        put(r, "eth0/device/vendor", "0x1414\n");
        put(r, "ens1/device/vendor", "0x1414\n");
        link("../eth0", "ens1/master");
        put(r, "wlan0/device/vendor", "0x8086\n");
        put(r, "wlan0/wireless/empty", "");
        put(r, "br0/bridge/bridge_id", "8000.0\n");
        put(r, "eth1/device/vendor", "0x10ec\n");
        link("../br0", "eth1/master");
        put(r, "bond0/bonding/mode", "802.3ad 4\n");
        put(r, "eth0.20/uevent", "DEVTYPE=vlan\nINTERFACE=eth0.20\n");
        put(r, "tailscale0/mtu", "1280\n");
        put(r, "wg0/mtu", "1420\n");
        put(r, "mullvad/uevent", "DEVTYPE=wireguard\n");
        put(r, "tun0/tun_flags", "0x1001\n");
        put(r, "vnet3/tun_flags", "0x1002\n");
        link("../br0", "vnet3/master");
        put(r, "lo/flags", "0x9\n");
        put(r, "dummy0/ifindex", "9\n");
        put(r, "dummy0/iflink", "9\n");
        // a container's end on the host, under its bridge
        put(r, "veth12ab/ifindex", "12\n");
        put(r, "veth12ab/iflink", "2\n");
        link("../br0", "veth12ab/master");
        for (n, want) in [
            ("eth0", Some("ether")),
            ("ens1", None),
            ("wlan0", Some("wifi")),
            ("br0", Some("virtual")),
            ("eth1", Some("ether")),
            ("bond0", Some("virtual")),
            ("eth0.20", Some("virtual")),
            ("tailscale0", Some("tailscale")),
            ("wg0", Some("vpn")),
            ("mullvad", Some("vpn")),
            ("tun0", Some("vpn")),
            ("vnet3", None),
            ("lo", None),
            ("dummy0", None),
            ("veth12ab", None),
        ] {
            assert_eq!(kind(r, n, false), want, "{n}");
            assert_eq!(kind(r, n, true), want, "{n} in a container");
        }
        // the container's own end: its NIC, seen from inside
        put(r, "eth9/flags", "0x1003\n");
        put(r, "eth9/ifindex", "2\n");
        put(r, "eth9/iflink", "12\n");
        assert_eq!(kind(r, "eth9", true), Some("ether"));
        assert_eq!(kind(r, "eth9", false), None);
        // another container's, seen from one on the host's network
        put(r, "cali0a1b2c/ifindex", "14\n");
        put(r, "cali0a1b2c/iflink", "2\n");
        assert_eq!(kind(r, "cali0a1b2c", true), None);
    }

    #[test]
    fn a_virtual_interface_counts_once_it_is_up_and_carried_traffic() {
        let tmp = crate::store::TmpDir::new("netuse");
        let r = &tmp.0;
        put(r, "docker0/flags", "0x1003\n");
        put(r, "docker0/operstate", "down\n");
        put(r, "docker0/statistics/rx_bytes", "18000000000\n");
        assert!(!in_use(r, "docker0"));
        put(r, "docker0/operstate", "up\n");
        assert!(in_use(r, "docker0"));
        put(r, "tun0/flags", "0x10d1\n");
        put(r, "tun0/operstate", "unknown\n");
        put(r, "tun0/statistics/rx_bytes", "0\n");
        put(r, "tun0/statistics/tx_bytes", "0\n");
        assert!(!in_use(r, "tun0"));
        put(r, "tun0/statistics/tx_bytes", "48\n");
        assert!(in_use(r, "tun0"));
        put(r, "tun0/flags", "0x10d0\n");
        assert!(!in_use(r, "tun0"));
        assert!(!in_use(r, "gone"));
    }

    #[test]
    fn engine_bridges_cannot_crowd_out_named_ones_or_grow_without_end() {
        let eng = |i: usize| format!("br-{i:012x}");
        let mut known: Vec<String> = Vec::new();
        let mut found: Vec<String> = (0..20).map(eng).collect();
        found.push("docker0".into());
        let first = admit(&known, found);
        assert_eq!(first[0], "docker0");
        assert_eq!(first.len(), 1 + MAX_ENGINE_BRIDGES);
        known.extend(first);
        // new networks every hour: none of them, but a VLAN still fits
        assert!(admit(&known, (100..140).map(eng).collect()).is_empty());
        assert_eq!(admit(&known, vec![eng(500), "eth0.20".into(), "docker0".into()]), ["eth0.20"]);
        let many = admit(&known, (0..40).map(|i| format!("eth0.{i}")).collect());
        assert_eq!(known.len() + many.len(), MAX_VIRTUAL);
        assert!(!engine_bridge("br-lan") && !engine_bridge("br0"));
    }
}
