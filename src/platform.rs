//! The seams between the OS-free engine and each operating system.
//!
//! The engine only talks to these traits. Every OS module (`crate::linux`, `crate::macos`,
//! `crate::windows`) implements them for the real machine, and the simulation tests implement
//! them over a fake world. A trait method that a stack cannot support returns a neutral value,
//! and the matching capability in `Caps` is off, so the engine never calls it in earnest.

use std::net::Ipv4Addr;

use crate::types::{Bssid, Caps, Link, Radio, ScanOutcome};

/// Radio control: the Wi-Fi stack (wpa_supplicant, NetworkManager, iwd, CoreWLAN, Native Wifi).
pub trait Wifi {
    /// Human name of the stack and how it is reached, e.g. `wpa_supplicant (control socket)`.
    fn name(&self) -> String;
    /// What this stack can do right now.
    fn caps(&mut self) -> Caps;
    /// The current link.
    fn link(&mut self) -> Link;
    /// Signal of the radio in use in dBm, when known.
    fn signal(&mut self) -> Option<i32>;
    /// Starts a scan.
    fn scan(&mut self) -> ScanOutcome;
    /// Radios of the last scan (all network names).
    fn radios(&mut self) -> Vec<Radio>;
    /// A marker taken before a scan, for `heard_since`.
    fn scan_mark(&mut self) -> u64;
    /// How many radios the scans since `mark` heard (0 = nothing at all).
    fn heard_since(&mut self, mark: u64) -> usize;
    /// Asks the stack to move to radio `bssid` of the network in use. Output: request accepted.
    fn roam(&mut self, bssid: &Bssid) -> bool;
    /// Ids of saved networks with this name (wpa_supplicant network ids).
    fn networks_named(&mut self, ssid: &str) -> Vec<String>;
    /// The keep-off list of saved network `id`.
    fn keep_off(&mut self, id: &str) -> Vec<Bssid>;
    /// Replaces the keep-off list of saved network `id`. Output: success.
    fn set_keep_off(&mut self, id: &str, list: &[Bssid]) -> bool;
    /// Reconnects to the network in use (or lets the stack pick).
    fn reconnect(&mut self);
    /// True when the stack's daemon answers.
    fn daemon_alive(&mut self) -> bool;
    /// Name of the stack's daemon for log sentences (`wpa_supplicant`, `NetworkManager`, ...).
    fn daemon_name(&self) -> String;
    /// Asks the stack to switch to the saved network named `ssid`. Output: request accepted.
    fn switch_network(&mut self, ssid: &str) -> bool;
    /// Names of saved networks (to check a name group at start).
    fn saved_names(&mut self) -> Vec<String>;
}

/// Reachability and traffic, measured through the Wi-Fi interface.
pub trait Net {
    /// One ICMP echo to `target` through the Wi-Fi interface. Output: answered in time.
    fn ping(&mut self, target: Ipv4Addr, timeout: f64) -> bool;
    /// `count` echoes `interval` s apart, then waits `wait` s. Output: answers received.
    fn ping_burst(&mut self, target: Ipv4Addr, count: u32, interval: f64, wait: f64) -> u32;
    /// A TCP connect to `target:port` from a socket bound to the Wi-Fi interface.
    fn tcp_check(&mut self, target: Ipv4Addr, port: u16, timeout: f64) -> bool;
    /// One ICMP echo through the default route, not bound to Wi-Fi (kill-switch VPN check).
    fn ping_default_route(&mut self, target: Ipv4Addr, timeout: f64) -> bool;
    /// True when another physical network interface (Ethernet) has a link.
    fn other_physical_up(&mut self) -> bool;
    /// The Wi-Fi interface's IPv4 gateway.
    fn gateway(&mut self) -> Option<Ipv4Addr>;
    /// Bytes sent so far on the Wi-Fi interface.
    fn tx_bytes(&mut self) -> Option<u64>;
}

/// The card itself: is it there, is it switched off, did it log errors, and resetting it.
pub trait Card {
    /// True when the Wi-Fi interface exists.
    fn present(&mut self) -> bool;
    /// The interface name (for log sentences).
    fn iface(&self) -> String;
    /// True when the radio is switched off (rfkill, OS Wi-Fi switch).
    fn radio_off(&mut self) -> bool;
    /// Card errors in the kernel log during the last `window` s: (count, last line).
    /// `None` when this OS has no kernel log to read.
    fn kernel_errors(&mut self, window: f64) -> Option<(u32, String)>;
    /// Resets the card at `level` (1 or 2). Output: what happened, one step per line.
    fn reset(&mut self, level: u8) -> String;
    /// The marker to store while `reset(level)` runs (what to undo if stopped halfway).
    fn reset_marker(&self, level: u8) -> String;
    /// Finishes a reset cut off halfway, given its stored marker. Output: what was done.
    fn finish_reset(&mut self, marker: &str) -> String;
    /// After a reset: puts back what the OS may not (e.g. a lost default route). Output: a
    /// sentence for the log when something was repaired.
    fn after_reset(&mut self) -> Option<String>;
}

/// The speed test of one radio, and the HTTPS check that opens the speed check (R10).
pub trait SpeedTest {
    /// Measures the link in use. Output: (download, upload) in bytes per second; (0, 0) on failure.
    fn run(&mut self) -> (u64, u64);
    /// True when an HTTPS request to the speed-test host completes (not just a TCP handshake).
    fn reachable(&mut self) -> bool;
    /// True when the speed test can run on this machine (its tool exists).
    fn available(&mut self) -> bool;
}

/// What an OS module hands to the engine for one Wi-Fi interface.
pub struct Devices {
    /// Radio control.
    pub wifi: Box<dyn Wifi>,
    /// Probes and counters.
    pub net: Box<dyn Net>,
    /// Card health and reset.
    pub card: Box<dyn Card>,
    /// Name of the Wi-Fi interface these work on.
    pub iface: String,
}

/// Opens the Wi-Fi interface and stack of this machine (dispatches to the OS module).
///
/// Input: the settings (interface and stack may be forced there). Output: the devices, or a
/// sentence saying what is missing right now (no interface, no running stack); the caller retries.
pub fn open(cfg: &crate::config::Settings) -> Result<Devices, String> {
    #[cfg(target_os = "linux")]
    return crate::linux::open(cfg);
    #[cfg(target_os = "macos")]
    return crate::macos::open(cfg);
    #[cfg(windows)]
    return crate::windows::open(cfg);
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = cfg;
        Err("this operating system is not supported".to_string())
    }
}

/// Finishes a card reset that a stopped watcher left halfway, when that keeps `open` from
/// finding the card. Output: what was done, or `None` when there was nothing to finish.
pub fn finish_cut_off_reset(cfg: &crate::config::Settings) -> Option<String> {
    #[cfg(target_os = "linux")]
    return crate::linux::finish_cut_off_reset(cfg);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cfg;
        None
    }
}
