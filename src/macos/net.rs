//! The `Net` trait on macOS: probes through the Wi-Fi interface, its gateway and its traffic
//! counter, and whether another physical interface is in use.

use std::ffi::CStr;
use std::io;
use std::net::Ipv4Addr;
use std::ptr;
use std::time::Duration;

use crate::command;
use crate::macos_util::{ByteCounter, is_other_physical_name, parse_route_gateway};
use crate::platform::Net;
use crate::unix_icmp;

/// Probes and counters of the Wi-Fi interface.
pub struct MacNet {
    iface: String,
    sent: ByteCounter,
}

impl MacNet {
    /// Creates the probes. Input: the Wi-Fi interface name.
    pub fn new(iface: &str) -> MacNet {
        MacNet { iface: iface.to_string(), sent: ByteCounter::default() }
    }
}

impl Net for MacNet {
    /// One echo through the Wi-Fi interface. Inputs: target, seconds to wait. Output: answered.
    fn ping(&mut self, target: Ipv4Addr, timeout: f64) -> bool {
        // unix_icmp::ping: one ICMP echo bound to the interface; true when answered in time.
        unix_icmp::ping(Some(&self.iface), target, timeout)
    }

    /// Several echoes through the Wi-Fi interface. Inputs: target, how many, seconds between
    /// them, seconds to wait after the last. Output: answers received.
    fn ping_burst(&mut self, target: Ipv4Addr, count: u32, interval: f64, wait: f64) -> u32 {
        // unix_icmp::ping_burst: the same echo, `count` times; returns the number of answers.
        unix_icmp::ping_burst(Some(&self.iface), target, count, interval, wait)
    }

    /// A TCP connect through the Wi-Fi interface. Inputs: target, port, seconds to wait.
    /// Output: connected.
    fn tcp_check(&mut self, target: Ipv4Addr, port: u16, timeout: f64) -> bool {
        // unix_icmp::tcp_check: a connect from a socket bound to the interface.
        unix_icmp::tcp_check(Some(&self.iface), target, port, timeout)
    }

    /// One echo through the default route. Inputs: target, seconds to wait. Output: answered.
    fn ping_default_route(&mut self, target: Ipv4Addr, timeout: f64) -> bool {
        // unix_icmp::ping without an interface: the socket is not bound.
        unix_icmp::ping(None, target, timeout)
    }

    /// Output: true when another physical interface could carry IPv4 traffic.
    ///
    /// It must be up and hold a routable IPv4 address. The flags alone are not enough: unused
    /// Thunderbolt ports stay "running" on macOS without a cable.
    fn other_physical_up(&mut self) -> bool {
        with_interfaces(|list| {
            list.iter().any(|e| {
                is_other_physical_name(&e.name, &self.iface)
                    && e.up
                    && e.ipv4.is_some_and(|a| !a.is_link_local() && !a.is_unspecified())
            })
        })
        .unwrap_or(false)
    }

    /// Output: the gateway of the default route scoped to the Wi-Fi interface.
    fn gateway(&mut self) -> Option<Ipv4Addr> {
        // command::run_words: `route -n get` prints the route as `key: value` lines; `-ifscope`
        // asks for the Wi-Fi interface's own route even when a VPN or Ethernet is preferred.
        let words = ["/sbin/route", "-n", "get", "-ifscope", &self.iface, "default"];
        let out = command::run_words(&words, Duration::from_secs(3));
        if !out.ok {
            return None;
        }
        parse_route_gateway(&out.stdout, &self.iface)
    }

    /// Output: bytes sent on the Wi-Fi interface, as a total that survives 32-bit wraps.
    fn tx_bytes(&mut self) -> Option<u64> {
        let raw =
            with_interfaces(|list| list.iter().filter(|e| e.name == self.iface).find_map(|e| e.sent_bytes))
                .ok()??;
        Some(self.sent.update(raw))
    }
}

/// One `getifaddrs` entry. An interface has one entry per address family.
struct Entry {
    name: String,
    up: bool,
    /// The address, on IPv4 entries.
    ipv4: Option<Ipv4Addr>,
    /// The 32-bit sent-bytes counter, on link-level entries.
    sent_bytes: Option<u32>,
}

/// Reads all interface entries and hands them to `f`.
///
/// Input: what to do with the entries. Output: its result, or the OS error.
fn with_interfaces<T>(f: impl FnOnce(&[Entry]) -> T) -> io::Result<T> {
    let mut head: *mut libc::ifaddrs = ptr::null_mut();
    // SAFETY: getifaddrs only writes the list head to the valid pointer it is given.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut entries = Vec::new();
    let mut cursor = head;
    // SAFETY: getifaddrs succeeded, so `cursor` is null or a valid entry until freeifaddrs.
    while let Some(raw) = unsafe { cursor.as_ref() } {
        // SAFETY: `raw` comes from the live list.
        entries.push(unsafe { read_entry(raw) });
        cursor = raw.ifa_next;
    }
    // SAFETY: `head` came from getifaddrs, is freed once, and the entries are owned copies.
    unsafe { libc::freeifaddrs(head) };
    Ok(f(&entries))
}

/// Copies what the watcher needs out of one raw entry.
///
/// Input: the raw entry. Output: the owned copy.
///
/// # Safety
/// `raw` must belong to a list from `getifaddrs` that has not been freed.
unsafe fn read_entry(raw: &libc::ifaddrs) -> Entry {
    // SAFETY: ifa_name is a NUL-terminated string that lives as long as the list.
    let name = unsafe { CStr::from_ptr(raw.ifa_name) }.to_string_lossy().into_owned();
    let wanted = (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_uint;
    let up = raw.ifa_flags & wanted == wanted;
    // SAFETY: ifa_addr is null or a valid socket address; the family field is always there.
    let family = unsafe { raw.ifa_addr.as_ref() }.map(|a| libc::c_int::from(a.sa_family));
    let ipv4 = (family == Some(libc::AF_INET)).then(|| {
        // SAFETY: an AF_INET address is a sockaddr_in; read_unaligned needs no alignment.
        let addr = unsafe { ptr::read_unaligned(raw.ifa_addr.cast::<libc::sockaddr_in>()) };
        Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr))
    });
    let sent_bytes = (family == Some(libc::AF_LINK) && !raw.ifa_data.is_null()).then(|| {
        // SAFETY: on macOS ifa_data of an AF_LINK entry points to a struct if_data.
        unsafe { ptr::read_unaligned(raw.ifa_data.cast::<libc::if_data>()) }.ifi_obytes
    });
    Entry { name, up, ipv4, sent_bytes }
}
