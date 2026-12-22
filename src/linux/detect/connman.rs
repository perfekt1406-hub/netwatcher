//! ConnMan (`net.connman` on D-Bus): link health only.
//!
//! ConnMan owns wpa_supplicant and joins networks by itself, so nothing here goes past it: the
//! watcher reads the link, diagnoses, reconnects and resets, and radios are left to ConnMan.

use std::rc::Rc;
use std::time::Duration;

use super::bus::{Args, Bus, BusFault, SetVal, Val};
use super::iface::Iface;
use crate::platform::Wifi;
use crate::types::{Bssid, Caps, Link, LinkState, Radio, ScanOutcome};

/// Bus name of ConnMan.
pub const SERVICE: &str = "net.connman";
const MANAGER: &str = "net.connman.Manager";
const TECHNOLOGY: &str = "net.connman.Technology";
const WIFI: &str = "/net/connman/technology/wifi";
const SERVICE_IFACE: &str = "net.connman.Service";
/// Tries to switch Wi-Fi on again after switching it off, one second apart.
const POWER_TRIES: u32 = 4;

/// The ConnMan stack.
pub struct ConnmanWifi {
    bus: Rc<dyn Bus>,
    iface: Iface,
    /// Object path of the service (network) last in use.
    last: Option<String>,
}

impl ConnmanWifi {
    /// The stack for `iface`.
    pub fn new(bus: Rc<dyn Bus>, iface: Iface) -> ConnmanWifi {
        ConnmanWifi { bus, iface, last: None }
    }

    /// The Wi-Fi networks ConnMan lists for this interface: (object path, properties).
    fn services(&self) -> Option<Vec<(String, Val)>> {
        let reply = self.bus.call(SERVICE, "/", MANAGER, "GetServices", &Args::None).ok()?;
        let entry = |item: &Val| {
            let f = item.items();
            Some((f.first()?.as_str()?.to_string(), f.get(1)?.clone()))
        };
        let ours = |props: &Val| {
            let on = props.get("Ethernet").and_then(|e| e.text("Interface"));
            props.text("Type") == Some("wifi") && on.is_none_or(|i| i == self.iface.name())
        };
        Some(reply.first()?.items().iter().filter_map(entry).filter(|(_, p)| ours(p)).collect())
    }

    /// The network in use, when there is one.
    fn current(&self) -> Option<(String, Val)> {
        let up = |p: &Val| matches!(p.text("State"), Some("ready" | "online"));
        self.services()?.into_iter().find(|(_, p)| up(p))
    }

    /// Switches Wi-Fi on or off in ConnMan. Output: it is (or already was) as asked.
    fn set_power(&self, on: bool) -> bool {
        let args = Args::Prop("Powered".to_string(), SetVal::Bool(on));
        match self.bus.call(SERVICE, WIFI, TECHNOLOGY, "SetProperty", &args) {
            Ok(_) => true,
            Err(e) => e.name.ends_with(".AlreadyEnabled") || e.name.ends_with(".AlreadyDisabled"),
        }
    }

    /// Asks for a connection to the network at `path`; ConnMan answers only once connected, so
    /// running out of time counts as taken.
    fn connect(&self, path: &str) -> bool {
        match self.bus.call(SERVICE, path, SERVICE_IFACE, "Connect", &Args::None) {
            Ok(_) => true,
            Err(e) => e.fault == BusFault::Timeout || e.name.ends_with(".InProgress"),
        }
    }
}

impl Wifi for ConnmanWifi {
    /// The stack and how it is reached, for the log.
    fn name(&self) -> String {
        "ConnMan (D-Bus)".to_string()
    }

    /// What works here, with the reasons for what does not.
    fn caps(&mut self) -> Caps {
        Caps::link_health("ConnMan manages the radios itself")
    }

    /// The current link.
    fn link(&mut self) -> Link {
        if let Some((path, props)) = self.current() {
            self.last = Some(path);
            let ssid = props.text("Name").map(str::to_string);
            return Link { ssid, ..Link::bare(LinkState::Connected) };
        }
        let wifi = self.bus.call(SERVICE, WIFI, TECHNOLOGY, "GetProperties", &Args::None).ok();
        let powered = wifi.as_ref().and_then(|r| r.first()?.get("Powered")?.as_bool());
        if powered == Some(false) {
            return Link::bare(LinkState::RadioOff);
        }
        Link::bare(self.iface.missing_state())
    }

    /// ConnMan's strength is the dBm value plus 120, at most 100.
    fn signal(&mut self) -> Option<i32> {
        let (_, props) = self.current()?;
        i32::try_from(props.int("Strength")? - 120).ok()
    }

    /// Starts a scan; a scan already under way is `Busy`, not a refusal.
    fn scan(&mut self) -> ScanOutcome {
        match self.bus.call(SERVICE, WIFI, TECHNOLOGY, "Scan", &Args::None) {
            Ok(_) => ScanOutcome::Started,
            // Scan answers when the scan is over, which can take longer than a call may.
            Err(e) if e.fault == BusFault::Timeout => ScanOutcome::Started,
            Err(e) if e.name.ends_with(".InProgress") => ScanOutcome::Busy,
            Err(e) => ScanOutcome::Refused(e.to_string()),
        }
    }

    /// Radios known from the last scans (empty when the stack does not list them).
    fn radios(&mut self) -> Vec<Radio> {
        Vec::new()
    }

    /// A marker taken before a scan, for `heard_since`.
    fn scan_mark(&mut self) -> u64 {
        0
    }

    /// How many radios were heard since `mark`.
    fn heard_since(&mut self, _mark: u64) -> usize {
        self.services().map_or(0, |s| s.len())
    }

    /// Asks for a move to radio `bssid`. Output: request taken.
    fn roam(&mut self, _bssid: &Bssid) -> bool {
        false
    }

    /// Ids of the network blocks named `ssid` (empty without a keep-off list).
    fn networks_named(&mut self, _ssid: &str) -> Vec<String> {
        Vec::new()
    }

    /// The keep-off list of network `id` (empty when unset or unsupported).
    fn keep_off(&mut self, _id: &str) -> Vec<Bssid> {
        Vec::new()
    }

    /// Replaces the keep-off list of network `id`. Output: accepted.
    fn set_keep_off(&mut self, _id: &str, _list: &[Bssid]) -> bool {
        false
    }

    /// Connects again to the network in use.
    fn reconnect(&mut self) {
        if let Some(path) = self.last.clone() {
            // A network that is already down refuses Disconnect; Connect is what counts.
            let _ = self.bus.call(SERVICE, &path, SERVICE_IFACE, "Disconnect", &Args::None);
            if self.connect(&path) {
                return;
            }
        }
        // Switching Wi-Fi off and on makes ConnMan pick a network by itself again.
        self.set_power(false);
        // ConnMan refuses "on" while "off" is under way, and remembers "off" across restarts.
        for attempt in 1..=POWER_TRIES {
            if self.set_power(true) {
                return;
            }
            if attempt < POWER_TRIES {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }

    /// True when the daemons behind this stack answer.
    fn daemon_alive(&mut self) -> bool {
        self.bus.has_owner(SERVICE) && self.services().is_some()
    }

    /// The daemon to name in log sentences.
    fn daemon_name(&self) -> String {
        "ConnMan".to_string()
    }

    /// Moves to the saved network `ssid`. Output: request taken.
    fn switch_network(&mut self, ssid: &str) -> bool {
        let saved = |p: &Val| p.get("Favorite").and_then(Val::as_bool) == Some(true);
        let all = self.services().unwrap_or_default();
        let target = all.iter().find(|(_, p)| p.text("Name") == Some(ssid) && saved(p));
        target.is_some_and(|(path, _)| self.connect(path))
    }

    /// Empty: ConnMan lists only networks in range, so a missing name would prove nothing.
    fn saved_names(&mut self) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{FakeBus, map, text};
    use super::*;

    const HOME: &str = "/net/connman/service/wifi_home";

    /// One entry of `GetServices`.
    fn service(path: &str, name: &str, state: &str, iface: &str) -> Val {
        let props = map(&[
            ("Type", text("wifi")),
            ("Name", text(name)),
            ("State", text(state)),
            ("Strength", Val::Int(62)),
            ("Favorite", Val::Bool(true)),
            ("Ethernet", map(&[("Interface", text(iface))])),
        ]);
        Val::List(vec![text(path), props])
    }

    /// The stack for `lo` with these services.
    fn stack(services: Vec<Val>) -> (ConnmanWifi, Rc<FakeBus>) {
        let bus = FakeBus::new();
        bus.own(SERVICE);
        bus.on("/ GetServices", Val::List(services));
        (ConnmanWifi::new(bus.clone(), Iface::new("lo")), bus)
    }

    mod link {
        use super::*;

        #[test]
        fn it_reads_the_connected_network() {
            let (mut w, _) = stack(vec![service(HOME, "lab-main", "online", "lo")]);
            let l = w.link();
            assert!(l.connected());
            assert_eq!(l.ssid.as_deref(), Some("lab-main"));
            assert_eq!(w.signal(), Some(-58));
        }

        #[test]
        fn it_ignores_another_interface() {
            let (mut w, _) = stack(vec![service(HOME, "lab-main", "online", "wlan9")]);
            assert_eq!(w.link().state, LinkState::Disconnected);
        }

        #[test]
        fn it_sees_wifi_switched_off() {
            let (mut w, bus) = stack(Vec::new());
            bus.on(&format!("{WIFI} GetProperties"), map(&[("Powered", Val::Bool(false))]));
            assert_eq!(w.link().state, LinkState::RadioOff);
        }
    }

    mod acting {
        use super::*;

        #[test]
        fn it_offers_link_health_only() {
            let (mut w, _) = stack(Vec::new());
            let c = w.caps();
            assert!(!c.can_choose() && !c.keep_off && c.self_joins);
            assert!(c.off_sentence().unwrap().contains("ConnMan"));
        }

        #[test]
        fn it_reconnects_to_the_last_network() {
            let (mut w, bus) = stack(vec![service(HOME, "lab-main", "ready", "lo")]);
            w.link();
            bus.accept(&format!("{HOME} Connect"));
            w.reconnect();
            assert!(!bus.asked().iter().any(|c| c.contains("Powered")));
        }

        #[test]
        fn it_power_cycles_when_connecting_is_refused() {
            let (mut w, bus) = stack(vec![service(HOME, "lab-main", "ready", "lo")]);
            w.link();
            // ConnMan refuses "on" while it is still busy with "off".
            let on = format!("{WIFI} SetProperty Powered=true");
            bus.fail_once(&on, BusFault::Refused, "net.connman.Error.InProgress");
            w.reconnect();
            assert_eq!(bus.asked().iter().filter(|c| **c == on).count(), 2);
        }
    }
}
