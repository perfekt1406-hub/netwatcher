//! `Net` for Linux: probes bound to the Wi-Fi interface, its own gateway from the kernel's
//! routing table, and its traffic counter.
//!
//! The gateway is read per interface, never "the default route of the machine", so a plugged-in
//! Ethernet cable or a VPN is not mistaken for the Wi-Fi's router.

use std::net::Ipv4Addr;
use std::rc::Rc;

use super::iface::{self, Roots, Tracker};
use crate::platform::Net;
use crate::unix_icmp;

/// Route flag: the route is usable (`RTF_UP`).
const FLAG_UP: u32 = 0x1;
/// Route flag: the route goes through a gateway (`RTF_GATEWAY`).
const FLAG_GATEWAY: u32 = 0x2;

/// An IPv4 default route through one interface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefaultRoute {
    /// The interface it leaves through.
    pub iface: String,
    /// The router.
    pub gateway: Ipv4Addr,
    /// Its priority; lower wins.
    pub metric: u32,
}

/// Reads one line of `/proc/net/route`. Output: `None` unless it is a usable default route.
fn parse_route(line: &str) -> Option<DefaultRoute> {
    // Iface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT; the addresses and
    // the flags are hexadecimal.
    let f: Vec<&str> = line.split_whitespace().collect();
    let hex = |i: usize| u32::from_str_radix(f.get(i)?, 16).ok();
    let (destination, gateway, flags, mask) = (hex(1)?, hex(2)?, hex(3)?, hex(7)?);
    let wanted = FLAG_UP | FLAG_GATEWAY;
    // The mask matters: a VPN's 0.0.0.0/1 also has destination 0.
    if destination != 0 || mask != 0 || flags & wanted != wanted {
        return None;
    }
    // The kernel prints the network-order address as one native integer, so its bytes in native
    // order are the address again.
    let gateway = Ipv4Addr::from(gateway.to_ne_bytes());
    Some(DefaultRoute { iface: f[0].to_string(), gateway, metric: f.get(6)?.parse().ok()? })
}

/// The best (lowest metric) default route through `iface` in the text of `/proc/net/route`.
fn best_route(table: &str, iface: &str) -> Option<DefaultRoute> {
    table.lines().skip(1).filter_map(parse_route).filter(|r| r.iface == iface).min_by_key(|r| r.metric)
}

/// The IPv4 default route through `iface` right now.
///
/// Output: `None` when there is none, or when the table cannot be read (no IPv4 at all).
pub fn default_route(roots: &Roots, iface: &str) -> Option<DefaultRoute> {
    let table = std::fs::read_to_string(roots.proc.join("net/route")).ok()?;
    best_route(&table, iface)
}

/// `Net` over the interface followed by a tracker.
pub struct LinuxNet {
    tracker: Rc<Tracker>,
}

impl LinuxNet {
    /// Probes through the interface `tracker` follows.
    pub fn new(tracker: Rc<Tracker>) -> LinuxNet {
        LinuxNet { tracker }
    }
}

impl Net for LinuxNet {
    fn ping(&mut self, target: Ipv4Addr, timeout: f64) -> bool {
        unix_icmp::ping(Some(&self.tracker.current()), target, timeout)
    }

    fn ping_burst(&mut self, target: Ipv4Addr, count: u32, interval: f64, wait: f64) -> u32 {
        unix_icmp::ping_burst(Some(&self.tracker.current()), target, count, interval, wait)
    }

    fn tcp_check(&mut self, target: Ipv4Addr, port: u16, timeout: f64) -> bool {
        unix_icmp::tcp_check(Some(&self.tracker.current()), target, port, timeout)
    }

    fn ping_default_route(&mut self, target: Ipv4Addr, timeout: f64) -> bool {
        unix_icmp::ping(None, target, timeout)
    }

    /// Any interface with hardware behind it and a carrier counts, other than the watched one
    /// and its siblings on the same card. Bridges, tunnels and containers have no hardware.
    fn other_physical_up(&mut self) -> bool {
        let roots = self.tracker.roots();
        let own = self.tracker.current();
        let own_device = self.tracker.device().map(|d| d.path);
        // Without a list nothing can be ruled out, so assume another interface may be up: the
        // caller then does not credit the Wi-Fi with an answer that came another way.
        let Ok(names) = iface::all_interfaces(roots) else { return true };
        names.iter().filter(|n| **n != own).any(|n| {
            let dir = roots.net_dir(n);
            let Ok(device) = dir.join("device").canonicalize() else { return false };
            // Reading `carrier` fails (EINVAL) while an interface is off: no link then.
            let carrier = std::fs::read_to_string(dir.join("carrier")).is_ok_and(|c| c.trim() == "1");
            carrier && Some(device) != own_device
        })
    }

    fn gateway(&mut self) -> Option<Ipv4Addr> {
        default_route(self.tracker.roots(), &self.tracker.current()).map(|r| r.gateway)
    }

    fn tx_bytes(&mut self) -> Option<u64> {
        let file = self.tracker.roots().net_dir(&self.tracker.current()).join("statistics/tx_bytes");
        std::fs::read_to_string(file).ok()?.trim().parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::iface::fake::Tree;

    /// Ethernet and Wi-Fi defaults, a VPN's half-default, a down route and a LAN route.
    const ROUTES: &str = include_str!("../../tests/fixtures/linux/sys/proc_net_route");

    /// A `LinuxNet` over `tree`, watching `name`.
    fn net(tree: &Tree, name: &str) -> LinuxNet {
        LinuxNet::new(Rc::new(Tracker::new(tree.roots.clone(), name)))
    }

    // The fixture holds addresses as a little-endian kernel prints them.
    #[cfg(target_endian = "little")]
    mod routes {
        use super::*;

        #[test]
        fn it_takes_the_wifi_gateway_and_not_the_ethernet_one() {
            assert_eq!(best_route(ROUTES, "wlan0").unwrap().gateway, Ipv4Addr::new(192, 0, 2, 1));
            assert_eq!(best_route(ROUTES, "eth0").unwrap().gateway, Ipv4Addr::new(198, 51, 100, 1));
        }

        #[test]
        fn it_prefers_the_lowest_metric() {
            assert_eq!(best_route(ROUTES, "wlan0").unwrap().metric, 600);
        }

        #[test]
        fn it_ignores_half_defaults_and_routes_that_are_down() {
            assert_eq!(best_route(ROUTES, "tun0"), None);
            assert_eq!(best_route(ROUTES, "wlan1"), None);
        }
    }

    mod other_interfaces {
        use super::*;

        /// Wi-Fi on `wlan0`, plus `eth0` with hardware and the given carrier.
        fn machine(carrier: &str) -> Tree {
            let t = Tree::new();
            let card = t.device("pci", "0000:03:00.0", "iwlwifi");
            let wired = t.device("pci", "0000:02:00.0", "e1000e");
            t.interface("wlan0", Some(&card), true);
            t.interface("eth0", Some(&wired), false);
            std::fs::write(t.roots.net_dir("eth0").join("carrier"), carrier).unwrap();
            t
        }

        #[test]
        fn it_sees_a_plugged_in_cable() {
            assert!(net(&machine("1\n"), "wlan0").other_physical_up());
            assert!(!net(&machine("0\n"), "wlan0").other_physical_up());
        }

        #[test]
        fn it_ignores_tunnels_and_the_cards_own_siblings() {
            let t = machine("0\n");
            let card = t.roots.sys.join("devices/0000:03:00.0");
            t.interface("tun0", None, false);
            t.interface("p2p0", Some(&card), true);
            for name in ["tun0", "p2p0"] {
                std::fs::write(t.roots.net_dir(name).join("carrier"), "1\n").unwrap();
            }
            assert!(!net(&t, "wlan0").other_physical_up());
        }
    }

    mod counters {
        use super::*;

        #[test]
        fn it_reads_the_bytes_sent() {
            let t = Tree::new();
            t.interface("wlan0", None, true);
            let stats = t.roots.net_dir("wlan0").join("statistics");
            std::fs::create_dir_all(&stats).unwrap();
            std::fs::write(stats.join("tx_bytes"), "123456\n").unwrap();
            assert_eq!(net(&t, "wlan0").tx_bytes(), Some(123_456));
            assert_eq!(net(&t, "wlan9").tx_bytes(), None);
        }
    }
}
