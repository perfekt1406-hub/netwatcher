//! iwd (`net.connman.iwd` on D-Bus).
//!
//! iwd's normal API names the connected radio and its signal, but lists only one signal per
//! network and cannot move to a chosen radio. So the watcher watches, diagnoses, reconnects and
//! resets there, and iwd does the roaming. In developer mode (`iwd -E`) the `StationDebug`
//! interface adds the list of radios and `Roam`.

use std::rc::Rc;
use std::time::Duration;

use super::bus::{Args, Bus, BusError, BusFault, BusResult, SetVal, Val};
use super::iface::Iface;
use crate::platform::Wifi;
use crate::types::{Bssid, Caps, Link, LinkState, Radio, ScanOutcome};

/// Bus name of iwd.
pub const SERVICE: &str = "net.connman.iwd";
const DEVICE: &str = "net.connman.iwd.Device";
const STATION: &str = "net.connman.iwd.Station";
const DIAGNOSTIC: &str = "net.connman.iwd.StationDiagnostic";
const DEBUG: &str = "net.connman.iwd.StationDebug";
const NETWORK: &str = "net.connman.iwd.Network";
const KNOWN: &str = "net.connman.iwd.KnownNetwork";
const ACCESS_POINT: &str = "net.connman.iwd.BasicServiceSet";

/// Seconds to wait for a move: iwd scans before it roams.
const STEER_LIMIT: u32 = 15;
/// Tries to switch the device on again after switching it off, one second apart.
const POWER_TRIES: u32 = 4;

/// The iwd stack.
pub struct IwdWifi {
    bus: Rc<dyn Bus>,
    iface: Iface,
    /// Object path of the device; it changes when iwd or the card restarts.
    device: Option<String>,
    /// Object path of the network last in use, to go back to.
    last_network: Option<String>,
    /// True while a reconnect of ours is under way: iwd joins nothing by itself until it is done.
    rejoining: bool,
}

/// Object path of the iwd device named `iface`.
///
/// Inputs: the bus, the interface name. Output: `None` when iwd does not run or lacks it.
pub fn find_device(bus: &dyn Bus, iface: &str) -> Option<String> {
    if !bus.has_owner(SERVICE) {
        return None;
    }
    let objects = bus.managed_objects(SERVICE).ok()?;
    let named = |props: &Val| props.get(DEVICE).and_then(|d| d.text("Name")) == Some(iface);
    objects.entries().iter().find(|(_, o)| named(o)).map(|(path, _)| path.clone())
}

/// iwd signal strengths come in hundredths of a dBm.
///
/// Input: such a value. Output: whole dBm.
pub fn centi_dbm(value: i64) -> Option<i32> {
    i32::try_from(value / 100).ok()
}

/// Radios from the reply of `StationDebug.GetNetworks`.
///
/// Inputs: `{network path: [{Address, Frequency, RSSI}]}`, and a lookup from network path to name.
pub fn debug_radios(networks: &Val, name_of: impl Fn(&str) -> Option<String>) -> Vec<Radio> {
    let mut radios = Vec::new();
    for (path, list) in networks.entries() {
        let Some(ssid) = name_of(path) else { continue };
        radios.extend(list.items().iter().filter_map(|b| {
            Some(Radio {
                bssid: Bssid::parse(b.text("Address")?)?,
                ssid: ssid.clone(),
                freq: b.int("Frequency").and_then(|f| u32::try_from(f).ok()).unwrap_or(0),
                level: i32::try_from(b.int("RSSI")?).ok()?,
            })
        }));
    }
    radios
}

/// True when a call was taken: it succeeded, or iwd is still busy with it (`Connect` and `Roam`
/// answer only when they are done).
fn taken(result: &BusResult<Vec<Val>>) -> bool {
    match result {
        Ok(_) => true,
        Err(e) => e.fault == BusFault::Timeout || e.name.ends_with(".InProgress"),
    }
}

impl IwdWifi {
    /// The stack for `iface`, whose device iwd has at `device`.
    pub fn new(bus: Rc<dyn Bus>, iface: Iface, device: String) -> IwdWifi {
        IwdWifi { bus, iface, device: Some(device), last_network: None, rejoining: false }
    }

    /// Runs `op` on the device's path; when that fails for a reason other than iwd's own errors,
    /// finds the device again and retries once.
    fn on_device<T>(&mut self, op: impl Fn(&dyn Bus, &str) -> BusResult<T>) -> BusResult<T> {
        if let Some(path) = &self.device {
            let first = op(self.bus.as_ref(), path);
            let own_error =
                |e: &BusError| e.fault == BusFault::Timeout || e.name.starts_with("net.connman.iwd.");
            match &first {
                Err(e) if !own_error(e) => {}
                _ => return first,
            }
        }
        self.device = find_device(self.bus.as_ref(), self.iface.name());
        let Some(path) = &self.device else {
            return Err(BusError {
                fault: BusFault::NoService,
                name: String::new(),
                message: format!("iwd has no device {}", self.iface.name()),
            });
        };
        op(self.bus.as_ref(), path)
    }

    /// Calls `method` of `interface` on the device.
    fn call(&mut self, interface: &str, method: &str, args: &Args) -> BusResult<Vec<Val>> {
        self.on_device(|bus, path| bus.call(SERVICE, path, interface, method, args))
    }

    /// The diagnostics of the connected radio.
    fn diagnostics(&mut self) -> Option<Val> {
        self.call(DIAGNOSTIC, "GetDiagnostics", &Args::None).ok()?.into_iter().next()
    }

    /// Every iwd object (empty when it does not answer).
    fn objects(&self) -> Val {
        self.bus.managed_objects(SERVICE).unwrap_or(Val::Map(Vec::new()))
    }

    /// True when iwd runs in developer mode.
    fn developer_mode(&mut self) -> bool {
        self.on_device(|bus, path| bus.get_all(SERVICE, path, DEBUG)).is_ok()
    }

    /// Networks seen now, with the signal of their strongest radio in dBm, best first.
    fn ordered_networks(&mut self) -> Vec<(String, i32)> {
        let reply = self.call(STATION, "GetOrderedNetworks", &Args::None).unwrap_or_default();
        let Some(list) = reply.first() else { return Vec::new() };
        let entry = |item: &Val| {
            let f = item.items();
            Some((f.first()?.as_str()?.to_string(), centi_dbm(f.get(1)?.as_int()?)?))
        };
        list.items().iter().filter_map(entry).collect()
    }

    /// Asks for a connection to the network at `path`.
    fn connect(&self, path: &str) -> bool {
        taken(&self.bus.call(SERVICE, path, NETWORK, "Connect", &Args::None))
    }

    /// Makes iwd join networks by itself again. `Disconnect` turns that off until the next
    /// successful `Connect`; without developer mode only a power cycle of the device undoes it.
    fn resume_autoconnect(&mut self) {
        let set = |prop_iface: &'static str, prop: &'static str, on: bool| {
            move |bus: &dyn Bus, path: &str| bus.set(SERVICE, path, prop_iface, prop, SetVal::Bool(on))
        };
        if self.on_device(set(DEBUG, "AutoConnect", true)).is_ok() {
            return;
        }
        // Failures show as "not connected", which the engine's card check handles.
        let _ = self.on_device(set(DEVICE, "Powered", false));
        // Left off, the card would look like Wi-Fi the user switched off, and stay off for good.
        for attempt in 1..=POWER_TRIES {
            if self.on_device(set(DEVICE, "Powered", true)).is_ok() {
                return;
            }
            if attempt < POWER_TRIES {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }

    /// Fills in name, radio and frequency of the connection at network `path`.
    fn connected_link(&mut self, station: &Val, path: Option<&str>) -> Link {
        let mut link = Link::bare(LinkState::Connected);
        if let Some(p) = path {
            let name = self.bus.get(SERVICE, p, NETWORK, "Name").ok();
            link.ssid = name.as_ref().and_then(Val::as_str).map(str::to_string);
            link.net_id = Some(p.to_string());
            self.last_network = Some(p.to_string());
        }
        if let Some(d) = self.diagnostics() {
            link.bssid = d.text("ConnectedBss").and_then(Bssid::parse);
            link.freq = d.int("Frequency").and_then(|f| u32::try_from(f).ok()).unwrap_or(0);
        }
        if link.bssid.is_none() {
            let ap = station.text("ConnectedAccessPoint");
            let address = ap.and_then(|p| self.bus.get(SERVICE, p, ACCESS_POINT, "Address").ok());
            link.bssid = address.as_ref().and_then(Val::as_str).and_then(Bssid::parse);
        }
        link
    }
}

impl Wifi for IwdWifi {
    /// The stack and how it is reached, for the log.
    fn name(&self) -> String {
        "iwd (D-Bus)".to_string()
    }

    /// What works here, with the reasons for what does not.
    fn caps(&mut self) -> Caps {
        let developer = self.developer_mode();
        let mut reasons = vec!["iwd has no keep-off list".to_string()];
        if !developer {
            reasons.push(
                "iwd lists radios and moves to a chosen one only in developer mode, so it roams by itself"
                    .to_string(),
            );
        }
        Caps {
            scan: true,
            list_radios: developer,
            steer: developer,
            steer_timeout: if developer { STEER_LIMIT } else { 0 },
            keep_off: false,
            bssid: true,
            user_disconnect: false,
            self_joins: true,
            reasons,
        }
    }

    /// The current link.
    fn link(&mut self) -> Link {
        let Ok(station) = self.on_device(|bus, path| bus.get_all(SERVICE, path, STATION)) else {
            // The Station interface goes away while the device is powered off.
            let powered = self.on_device(|bus, path| bus.get(SERVICE, path, DEVICE, "Powered"));
            if powered.ok().and_then(|v| v.as_bool()) == Some(false) {
                return Link::bare(LinkState::RadioOff);
            }
            return Link::bare(self.iface.missing_state());
        };
        match station.text("State") {
            Some("connected" | "roaming") => {
                self.rejoining = false;
                let path = station.text("ConnectedNetwork").map(str::to_string);
                self.connected_link(&station, path.as_deref())
            }
            state => {
                // Our Connect was taken but failed afterwards.
                if state == Some("disconnected") && std::mem::take(&mut self.rejoining) {
                    self.resume_autoconnect();
                }
                Link::bare(LinkState::Disconnected)
            }
        }
    }

    /// Signal of the link in dBm, when known.
    fn signal(&mut self) -> Option<i32> {
        if let Some(rssi) = self.diagnostics().and_then(|d| d.int("RSSI")) {
            return i32::try_from(rssi).ok();
        }
        // No diagnostics: the connected network's strongest radio.
        let station = self.on_device(|bus, path| bus.get_all(SERVICE, path, STATION)).ok()?;
        let current = station.text("ConnectedNetwork")?;
        self.ordered_networks().into_iter().find(|(p, _)| p == current).map(|(_, level)| level)
    }

    /// Starts a scan; a scan already under way is `Busy`, not a refusal.
    fn scan(&mut self) -> ScanOutcome {
        match self.call(STATION, "Scan", &Args::None) {
            Ok(_) => ScanOutcome::Started,
            Err(e) if e.name.ends_with(".Busy") || e.name.ends_with(".InProgress") => ScanOutcome::Busy,
            Err(e) if e.fault == BusFault::Timeout => ScanOutcome::Refused(String::new()),
            Err(e) => ScanOutcome::Refused(e.to_string()),
        }
    }

    /// Radios known from the last scans (empty when the stack does not list them).
    fn radios(&mut self) -> Vec<Radio> {
        let Ok(reply) = self.call(DEBUG, "GetNetworks", &Args::None) else { return Vec::new() };
        let Some(networks) = reply.first() else { return Vec::new() };
        let objects = self.objects();
        debug_radios(networks, |path| Some(objects.get(path)?.get(NETWORK)?.text("Name")?.to_string()))
    }

    /// A marker taken before a scan, for `heard_since`.
    fn scan_mark(&mut self) -> u64 {
        0
    }

    /// iwd does not say when a network was heard, but forgets one after about 30 s: what it lists
    /// now is the count. Without developer mode this counts names, not radios.
    fn heard_since(&mut self, _mark: u64) -> usize {
        self.radios().len().max(self.ordered_networks().len())
    }

    /// Asks for a move to radio `bssid`. Output: request taken.
    fn roam(&mut self, bssid: &Bssid) -> bool {
        taken(&self.call(DEBUG, "Roam", &Args::Bytes(bssid.octets().to_vec())))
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
        let Some(network) = self.last_network.clone() else {
            self.resume_autoconnect();
            return;
        };
        // Connect alone does nothing while iwd believes it is connected. "Not connected" is the
        // one harmless failure of Disconnect, and any other shows in the Connect after it.
        let _ = self.call(STATION, "Disconnect", &Args::None);
        self.rejoining = self.connect(&network);
        if !self.rejoining {
            self.resume_autoconnect();
        }
    }

    /// True when the daemons behind this stack answer.
    fn daemon_alive(&mut self) -> bool {
        self.bus.has_owner(SERVICE) && self.bus.managed_objects(SERVICE).is_ok()
    }

    /// The daemon to name in log sentences.
    fn daemon_name(&self) -> String {
        "iwd".to_string()
    }

    /// Moves to the saved network `ssid`. Output: request taken.
    fn switch_network(&mut self, ssid: &str) -> bool {
        let objects = self.objects();
        let device = self.device.clone();
        // Only networks iwd has credentials for: any other would ask an agent for a password.
        let target = objects.entries().iter().find(|(_, o)| {
            o.get(NETWORK).is_some_and(|n| {
                n.text("Name") == Some(ssid)
                    && n.text("Device") == device.as_deref()
                    && n.text("KnownNetwork").is_some()
            })
        });
        target.is_some_and(|(path, _)| self.connect(path))
    }

    /// Names of the saved networks.
    fn saved_names(&mut self) -> Vec<String> {
        let objects = self.objects();
        let name = |o: &Val| Some(o.get(KNOWN)?.text("Name")?.to_string());
        objects.entries().iter().filter_map(|(_, o)| name(o)).collect()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::testing::{FakeBus, map, text};
    use super::*;

    /// Device path in the canned world.
    pub const DEV: &str = "/net/connman/iwd/0/3";
    const NET: &str = "/net/connman/iwd/0/3/6c61622d6d61696e_psk";
    const OTHER: &str = "/net/connman/iwd/0/3/6c61622d6775657374_psk";

    /// A network object; `known` says whether iwd has credentials for it.
    fn network(name: &str, known: bool) -> Val {
        let mut props = vec![("Name", text(name)), ("Device", text(DEV))];
        if known {
            props.push(("KnownNetwork", text("/net/connman/iwd/known")));
        }
        map(&[(NETWORK, map(&props))])
    }

    /// iwd with device `iface`, connected to `lab-main`.
    pub fn iwd_bus(iface: &str) -> Rc<FakeBus> {
        let bus = FakeBus::new();
        bus.own(SERVICE);
        let objects = map(&[
            (DEV, map(&[(DEVICE, map(&[("Name", text(iface))]))])),
            (NET, network("lab-main", true)),
            (OTHER, network("lab-guest", true)),
            ("/net/connman/iwd/0/3/x_psk", network("stranger", false)),
            ("/net/connman/iwd/known", map(&[(KNOWN, map(&[("Name", text("lab-main"))]))])),
        ]);
        bus.on("/ GetManagedObjects", objects);
        let station = map(&[("State", text("connected")), ("ConnectedNetwork", text(NET))]);
        bus.on(&format!("{DEV} GetAll {STATION}"), station);
        bus.on(&format!("{NET} Get {NETWORK}.Name"), text("lab-main"));
        let diag = map(&[
            ("ConnectedBss", text("02:00:00:00:00:01")),
            ("Frequency", Val::Int(5180)),
            ("RSSI", Val::Int(-58)),
        ]);
        bus.on(&format!("{DEV} GetDiagnostics"), diag);
        let order = |p: &str, s: i64| Val::List(vec![text(p), Val::Int(s)]);
        bus.on(&format!("{DEV} GetOrderedNetworks"), Val::List(vec![order(NET, -6500), order(OTHER, -7100)]));
        bus
    }

    /// The stack over that bus.
    fn stack() -> (IwdWifi, Rc<FakeBus>) {
        let bus = iwd_bus("lo");
        (IwdWifi::new(bus.clone(), Iface::new("lo"), DEV.into()), bus)
    }

    /// Adds developer mode to the bus.
    fn developer(bus: &FakeBus) {
        bus.on(&format!("{DEV} GetAll {DEBUG}"), map(&[("AutoConnect", Val::Bool(true))]));
        let radio = |a: &str, rssi: i64| {
            map(&[("Address", text(a)), ("Frequency", Val::Int(5180)), ("RSSI", Val::Int(rssi))])
        };
        let list = Val::List(vec![radio("02:00:00:00:00:01", -58), radio("02:00:00:00:00:02", -49)]);
        bus.on(&format!("{DEV} GetNetworks"), map(&[(NET, list)]));
    }

    mod reading {
        use super::*;

        #[test]
        fn it_converts_hundredths_of_dbm() {
            assert_eq!(centi_dbm(-6500), Some(-65));
        }

        #[test]
        fn it_finds_the_device_by_name() {
            let (_, bus) = stack();
            assert_eq!(find_device(bus.as_ref(), "lo").as_deref(), Some(DEV));
            assert_eq!(find_device(bus.as_ref(), "wlan9"), None);
        }

        #[test]
        fn it_reports_the_connected_radio() {
            let (mut w, _) = stack();
            let l = w.link();
            assert!(l.connected());
            assert_eq!(l.ssid.as_deref(), Some("lab-main"));
            assert_eq!(l.bssid.unwrap().as_str(), "02:00:00:00:00:01");
            assert_eq!(l.freq, 5180);
            assert_eq!(w.signal(), Some(-58));
        }

        #[test]
        fn it_uses_the_network_signal_without_diagnostics() {
            let (mut w, bus) = stack();
            bus.fail(&format!("{DEV} GetDiagnostics"), BusFault::Refused, "net.connman.iwd.Failed");
            assert_eq!(w.signal(), Some(-65));
        }

        #[test]
        fn it_sees_a_device_powered_off() {
            let (mut w, bus) = stack();
            let gone = "org.freedesktop.DBus.Error.UnknownInterface";
            bus.fail(&format!("{DEV} GetAll {STATION}"), BusFault::Refused, gone);
            bus.on(&format!("{DEV} Get {DEVICE}.Powered"), Val::Bool(false));
            assert_eq!(w.link().state, LinkState::RadioOff);
        }
    }

    mod capabilities {
        use super::*;

        #[test]
        fn it_leaves_roaming_to_iwd_and_says_so() {
            let (mut w, _) = stack();
            let c = w.caps();
            assert!(!c.can_choose() && !c.keep_off && c.bssid);
            assert!(c.off_sentence().unwrap().contains("developer mode"));
            assert!(w.radios().is_empty());
        }

        #[test]
        fn it_lists_and_steers_in_developer_mode() {
            let (mut w, bus) = stack();
            developer(&bus);
            assert!(w.caps().can_choose());
            let r = w.radios();
            assert_eq!(r.len(), 2);
            assert_eq!((r[1].ssid.as_str(), r[1].level), ("lab-main", -49));
            bus.accept(&format!("{DEV} Roam 020000000002"));
            assert!(w.roam(&Bssid::parse("02:00:00:00:00:02").unwrap()));
        }
    }

    mod acting {
        use super::*;

        #[test]
        fn it_tells_busy_from_refused() {
            let (mut w, bus) = stack();
            let scan = format!("{DEV} Scan");
            bus.fail(&scan, BusFault::Refused, "net.connman.iwd.Busy");
            assert_eq!(w.scan(), ScanOutcome::Busy);
            bus.fail(&scan, BusFault::Refused, "net.connman.iwd.Failed");
            assert!(matches!(w.scan(), ScanOutcome::Refused(_)));
        }

        #[test]
        fn it_reconnects_to_the_network_in_use() {
            let (mut w, bus) = stack();
            w.link();
            bus.accept(&format!("{DEV} Disconnect"));
            // iwd answers Connect only when it is connected: running out of time is no failure.
            bus.fail(&format!("{NET} Connect"), BusFault::Timeout, "");
            w.reconnect();
            assert!(bus.asked().contains(&format!("{NET} Connect")));
            assert!(!bus.asked().iter().any(|c| c.contains("Powered")));
        }

        #[test]
        fn it_restores_autoconnect_when_connecting_fails() {
            let (mut w, bus) = stack();
            w.link();
            bus.accept(&format!("{DEV} Disconnect"));
            bus.fail(&format!("{NET} Connect"), BusFault::Refused, "net.connman.iwd.Failed");
            bus.accept(&format!("{DEV} Set {DEVICE}.Powered=true"));
            w.reconnect();
            let asked = bus.asked();
            assert!(asked.contains(&format!("{DEV} Set {DEVICE}.Powered=true")));
        }

        #[test]
        fn it_restores_autoconnect_when_connecting_fails_later() {
            let (mut w, bus) = stack();
            w.link();
            bus.accept(&format!("{DEV} Disconnect"));
            bus.fail(&format!("{NET} Connect"), BusFault::Timeout, "");
            w.reconnect();
            let on = format!("{DEV} Set {DEVICE}.Powered=true");
            bus.accept(&on);
            bus.put(&format!("{DEV} GetAll {STATION}"), map(&[("State", text("connecting"))]));
            w.link();
            assert!(!bus.asked().contains(&on));
            bus.put(&format!("{DEV} GetAll {STATION}"), map(&[("State", text("disconnected"))]));
            w.link();
            w.link();
            assert_eq!(bus.asked().iter().filter(|c| **c == on).count(), 1);
        }

        #[test]
        fn it_leaves_a_later_disconnect_by_the_user_alone() {
            let (mut w, bus) = stack();
            w.link();
            bus.accept(&format!("{DEV} Disconnect"));
            bus.fail(&format!("{NET} Connect"), BusFault::Timeout, "");
            w.reconnect();
            w.link();
            bus.put(&format!("{DEV} GetAll {STATION}"), map(&[("State", text("disconnected"))]));
            w.link();
            assert!(!bus.asked().iter().any(|c| c.contains("Powered")));
        }

        #[test]
        fn it_does_not_leave_the_card_powered_off() {
            let (mut w, bus) = stack();
            let on = format!("{DEV} Set {DEVICE}.Powered=true");
            bus.fail_once(&on, BusFault::Refused, "net.connman.iwd.Failed");
            w.reconnect();
            assert_eq!(bus.asked().iter().filter(|c| **c == on).count(), 2);
        }

        #[test]
        fn it_switches_only_to_networks_with_credentials() {
            let (mut w, bus) = stack();
            bus.accept(&format!("{OTHER} Connect"));
            assert!(w.switch_network("lab-guest"));
            assert!(!w.switch_network("stranger"));
            assert_eq!(w.saved_names(), ["lab-main"]);
        }
    }
}
