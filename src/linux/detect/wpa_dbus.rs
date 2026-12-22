//! wpa_supplicant over its own D-Bus API (`fi.w1.wpa_supplicant1`, root only).
//!
//! Used where there is no control socket: Fedora and openSUSE start NetworkManager's supplicant
//! without one. The API gives the same things as the socket, so the results use the same types.

use std::rc::Rc;
use std::time::Instant;

use super::bus::{Args, Bus, BusError, BusFault, BusResult, SetVal, Val};
use super::wpa::{SavedNet, Status, Supplicant, config_ssid, join_bssids, parse_bssid_list};
use crate::types::{Bssid, Radio, ScanOutcome};

/// Bus name of wpa_supplicant (also the name of its root interface).
pub const SERVICE: &str = "fi.w1.wpa_supplicant1";
const ROOT: &str = "/fi/w1/wpa_supplicant1";
const INTERFACE: &str = "fi.w1.wpa_supplicant1.Interface";
const BSS: &str = "fi.w1.wpa_supplicant1.BSS";
const NETWORK: &str = "fi.w1.wpa_supplicant1.Network";

/// The wpa_supplicant client over D-Bus.
pub struct DbusClient {
    bus: Rc<dyn Bus>,
    iface: String,
    /// Object path of the interface; it changes when the supplicant or the card restarts.
    path: String,
    /// Whether `Roam` exists, once known.
    roams: Option<bool>,
    /// Start of the marker clock.
    epoch: Instant,
}

impl DbusClient {
    /// Finds `iface` in the running wpa_supplicant.
    ///
    /// Output: the client, or why D-Bus cannot be used (not running, not root, not its interface).
    pub fn open(bus: Rc<dyn Bus>, iface: &str) -> Result<DbusClient, String> {
        if !bus.has_owner(SERVICE) {
            return Err("D-Bus: wpa_supplicant is not there".to_string());
        }
        let path = find_interface(bus.as_ref(), iface).map_err(|e| format!("D-Bus: {e}"))?;
        Ok(DbusClient { bus, iface: iface.to_string(), path, roams: None, epoch: Instant::now() })
    }

    /// Runs `op` on the interface's path; when the object is gone, finds it again and retries.
    fn on_iface<T>(&mut self, op: impl Fn(&dyn Bus, &str) -> BusResult<T>) -> BusResult<T> {
        let first = op(self.bus.as_ref(), &self.path);
        if !matches!(&first, Err(e) if object_gone(e)) {
            return first;
        }
        self.path = find_interface(self.bus.as_ref(), &self.iface)?;
        op(self.bus.as_ref(), &self.path)
    }

    /// Calls `method` of the interface.
    fn call(&mut self, method: &str, args: &Args) -> BusResult<Vec<Val>> {
        self.on_iface(|bus, path| bus.call(SERVICE, path, INTERFACE, method, args))
    }

    /// Reads property `prop` of the interface.
    fn prop(&mut self, prop: &str) -> BusResult<Val> {
        self.on_iface(|bus, path| bus.get(SERVICE, path, INTERFACE, prop))
    }

    /// The properties of every BSS object. An object that vanished meanwhile is skipped; a
    /// supplicant that stopped answering ends the list.
    fn bss_props(&mut self) -> Vec<Val> {
        let Ok(list) = self.prop("BSSs") else { return Vec::new() };
        let mut all = Vec::new();
        for path in list.items().iter().filter_map(Val::as_str) {
            match self.bus.get_all(SERVICE, path, BSS) {
                Ok(p) => all.push(p),
                Err(e) if e.fault == BusFault::Refused => {}
                Err(_) => break,
            }
        }
        all
    }

    /// The object path of network block `id`.
    fn network_path(&self, id: &str) -> String {
        format!("{}/Networks/{id}", self.path)
    }

    /// The settings of the network block at `path`.
    fn network_settings(&self, path: &str) -> BusResult<Val> {
        self.bus.get(SERVICE, path, NETWORK, "Properties")
    }
}

/// Asks for the object path of `iface`.
fn find_interface(bus: &dyn Bus, iface: &str) -> BusResult<String> {
    let reply = bus.call(SERVICE, ROOT, SERVICE, "GetInterface", &Args::Str(iface.to_string()))?;
    reply.first().and_then(Val::as_str).map(str::to_string).ok_or_else(|| BusError {
        fault: BusFault::Refused,
        name: String::new(),
        message: "GetInterface gave no object".to_string(),
    })
}

/// True when an error says that the object or its interface no longer exists.
fn object_gone(e: &BusError) -> bool {
    e.fault == BusFault::NoService
        || ["UnknownMethod", "UnknownObject", "UnknownInterface"].iter().any(|n| e.name.ends_with(n))
}

/// The last part of an object path (the id of a network block); `None` for `/` (no object).
fn last_part(path: &str) -> Option<String> {
    path.rsplit('/').next().filter(|p| !p.is_empty()).map(str::to_string)
}

/// Converts the properties of a BSS object to a radio.
///
/// Input: `BSSID` and `SSID` as bytes, `Frequency` in MHz, `Signal` in dBm. Output: `None` when
/// the address or the signal is missing.
pub fn radio_from_props(props: &Val) -> Option<Radio> {
    Some(Radio {
        bssid: Bssid::from_bytes(&props.get("BSSID")?.bytes()?)?,
        ssid: props
            .get("SSID")
            .and_then(Val::bytes)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default(),
        freq: props.int("Frequency").and_then(|f| u32::try_from(f).ok()).unwrap_or(0),
        level: i32::try_from(props.int("Signal")?).ok()?,
    })
}

impl Supplicant for DbusClient {
    /// Names this transport for the log.
    fn transport(&self) -> &'static str {
        "D-Bus"
    }

    /// True when the supplicant answers for this interface.
    fn ping(&mut self) -> bool {
        self.prop("State").is_ok()
    }

    /// Reads the link state; `None` without an answer.
    fn status(&mut self) -> Option<Status> {
        let state = self.prop("State").ok()?.as_str()?.to_ascii_uppercase();
        let mut status = Status { state, ..Status::default() };
        // "/" stands for "no BSS" and "no network".
        let bss = self.prop("CurrentBSS").ok().and_then(|v| v.as_str().map(str::to_string));
        if let Some(path) = bss.filter(|p| p != "/") {
            let radio = self.bus.get_all(SERVICE, &path, BSS).ok().as_ref().and_then(radio_from_props);
            if let Some(r) = radio {
                status.freq = r.freq;
                status.bssid = Some(r.bssid);
                status.ssid = Some(r.ssid).filter(|s| !s.is_empty());
            }
        }
        let net = self.prop("CurrentNetwork").ok().and_then(|v| v.as_str().map(str::to_string));
        if let Some(path) = net.filter(|p| p != "/") {
            status.id = last_part(&path);
            if status.ssid.is_none() {
                // A hidden network: its radio may be listed without a name.
                let settings = self.network_settings(&path).ok();
                status.ssid = settings.as_ref().and_then(|s| s.text("ssid")).map(config_ssid);
            }
        }
        Some(status)
    }

    /// Signal of the link in dBm, when known.
    fn signal(&mut self) -> Option<i32> {
        let reply = self.call("SignalPoll", &Args::None).ok();
        let polled = reply.as_ref().and_then(|r| r.first()?.int("rssi"));
        let level = polled.or_else(|| {
            // Older versions have no SignalPoll: the level of the last scan is the next best.
            let bss = self.prop("CurrentBSS").ok()?;
            self.bus.get(SERVICE, bss.as_str()?, BSS, "Signal").ok()?.as_int()
        })?;
        i32::try_from(level).ok().filter(|l| (-120..0).contains(l))
    }

    /// Starts a scan; a scan already under way is `Busy`, not a refusal.
    fn scan(&mut self) -> ScanOutcome {
        if self.prop("Scanning").ok().and_then(|v| v.as_bool()) == Some(true) {
            return ScanOutcome::Busy;
        }
        let how = Args::Strings(vec![("Type".to_string(), "active".to_string())]);
        match self.call("Scan", &how) {
            Ok(_) => ScanOutcome::Started,
            Err(e) if e.fault == BusFault::Timeout => ScanOutcome::Refused(String::new()),
            // The request can also lose a race against the supplicant's own scan.
            Err(_) if self.prop("Scanning").ok().and_then(|v| v.as_bool()) == Some(true) => ScanOutcome::Busy,
            Err(e) if e.to_string().to_ascii_lowercase().contains("busy") => ScanOutcome::Busy,
            Err(e) => ScanOutcome::Refused(e.to_string()),
        }
    }

    /// Radios known from the last scans (empty when the stack does not list them).
    fn radios(&mut self) -> Vec<Radio> {
        self.bss_props().iter().filter_map(radio_from_props).collect()
    }

    /// A marker taken before a scan, for `heard_since`.
    fn mark(&mut self) -> u64 {
        self.epoch.elapsed().as_secs()
    }

    /// How many radios were heard since `mark`.
    fn heard_since(&mut self, mark: u64) -> usize {
        // Age: whole seconds since the radio was last heard.
        let props = self.bss_props();
        let passed = self.epoch.elapsed().as_secs().saturating_sub(mark);
        props
            .iter()
            .filter_map(|p| p.int("Age"))
            .filter(|a| u64::try_from(*a).is_ok_and(|a| a < passed))
            .count()
    }

    /// True when a move to one radio can be asked for.
    fn can_roam(&mut self) -> bool {
        if let Some(known) = self.roams {
            return known;
        }
        let xml = self.on_iface(|bus, path| {
            bus.call(SERVICE, path, "org.freedesktop.DBus.Introspectable", "Introspect", &Args::None)
        });
        let Some(text) = xml.ok().and_then(|r| r.first()?.as_str().map(str::to_string)) else {
            // Built without introspection: assume the current API.
            return true;
        };
        let known = text.contains("\"Roam\"");
        self.roams = Some(known);
        known
    }

    /// Asks for a move to radio `bssid`. Output: request taken.
    fn roam(&mut self, bssid: &Bssid) -> bool {
        self.call("Roam", &Args::Str(bssid.to_string())).is_ok()
    }

    /// All network blocks, read fresh.
    fn networks(&mut self) -> Vec<SavedNet> {
        let Ok(list) = self.prop("Networks") else { return Vec::new() };
        let mut nets = Vec::new();
        for path in list.items().iter().filter_map(Val::as_str) {
            let Ok(settings) = self.network_settings(path) else { continue };
            let (Some(id), Some(ssid)) = (last_part(path), settings.text("ssid")) else { continue };
            // wpa_supplicant gives every setting as text; "disabled" is 0, 1 or 2 (P2P only).
            let disabled = settings.text("disabled").is_some_and(|d| d != "0");
            nets.push(SavedNet { id, ssid: config_ssid(ssid), disabled });
        }
        nets
    }

    /// The keep-off list of network `id` (empty when unset or unsupported).
    fn keep_off(&mut self, id: &str) -> Vec<Bssid> {
        let Ok(settings) = self.network_settings(&self.network_path(id)) else { return Vec::new() };
        let list = settings.text("bssid_ignore").or(settings.text("bssid_blacklist"));
        parse_bssid_list(list.unwrap_or_default())
    }

    /// Replaces the keep-off list of network `id`. Output: accepted.
    fn set_keep_off(&mut self, id: &str, list: &[Bssid]) -> bool {
        let path = self.network_path(id);
        // bssid_blacklist: the name before wpa_supplicant 2.10.
        ["bssid_ignore", "bssid_blacklist"].iter().any(|key| {
            let value = SetVal::Strings(vec![(key.to_string(), join_bssids(list))]);
            self.bus.set(SERVICE, &path, NETWORK, "Properties", value).is_ok()
        })
    }

    /// Connects again to the best allowed network. Output: accepted.
    fn reassociate(&mut self) -> bool {
        self.call("Reassociate", &Args::None).is_ok()
    }

    /// Connects to block `id` only. Output: accepted.
    fn select(&mut self, id: &str) -> bool {
        let path = self.network_path(id);
        self.call("SelectNetwork", &Args::Path(path)).is_ok()
    }

    /// Allows block `id` again. Output: accepted.
    fn enable(&mut self, id: &str) -> bool {
        self.bus.set(SERVICE, &self.network_path(id), NETWORK, "Enabled", SetVal::Bool(true)).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{FakeBus, bytes, map, text};
    use super::super::wpa_socket::parse_scan_results;
    use super::*;

    const IF: &str = "/fi/w1/wpa_supplicant1/Interfaces/0";
    const PROP: &str = "fi.w1.wpa_supplicant1.Interface";

    /// Properties of a BSS object as wpa_supplicant sends them.
    fn bss(last: u8, name: &str, freq: i64, level: i64, age: i64) -> Val {
        map(&[
            ("BSSID", bytes(&[2, 0, 0, 0, 0, last])),
            ("SSID", bytes(name.as_bytes())),
            ("Frequency", Val::Int(freq)),
            ("Signal", Val::Int(level)),
            ("Age", Val::Int(age)),
        ])
    }

    /// A connected supplicant with two radios and one network block.
    fn client() -> (DbusClient, Rc<FakeBus>) {
        let bus = FakeBus::new();
        bus.own(SERVICE);
        bus.on(&format!("{ROOT} GetInterface wlan0"), text(IF));
        bus.on(&format!("{IF} Get {PROP}.State"), text("completed"));
        bus.on(&format!("{IF} Get {PROP}.Scanning"), Val::Bool(false));
        bus.on(&format!("{IF} Get {PROP}.CurrentBSS"), text(&format!("{IF}/BSSs/1")));
        bus.on(&format!("{IF} Get {PROP}.CurrentNetwork"), text(&format!("{IF}/Networks/3")));
        let paths = vec![text(&format!("{IF}/BSSs/1")), text(&format!("{IF}/BSSs/2"))];
        bus.on(&format!("{IF} Get {PROP}.BSSs"), Val::List(paths));
        bus.on(&format!("{IF}/BSSs/1 GetAll {BSS}"), bss(1, "lab-main", 5180, -52, 1));
        bus.on(&format!("{IF}/BSSs/2 GetAll {BSS}"), bss(3, "café", 2412, -77, 90));
        bus.on(&format!("{IF} Get {PROP}.Networks"), Val::List(vec![text(&format!("{IF}/Networks/3"))]));
        let settings = map(&[
            ("ssid", text("\"lab-main\"")),
            ("disabled", text("0")),
            ("bssid_ignore", text("02:00:00:00:00:09")),
        ]);
        bus.on(&format!("{IF}/Networks/3 Get {NETWORK}.Properties"), settings);
        (DbusClient::open(bus.clone(), "wlan0").unwrap(), bus)
    }

    mod reading {
        use super::*;

        #[test]
        fn it_gives_the_same_radios_as_the_text_parser() {
            let (mut c, _) = client();
            let rows = "02:00:00:00:00:01\t5180\t-52\t[ESS]\tlab-main\n\
                        02:00:00:00:00:03\t2412\t-77\t[ESS]\tcaf\\xc3\\xa9\n";
            assert_eq!(c.radios(), parse_scan_results(rows));
        }

        #[test]
        fn it_reads_the_status() {
            let (mut c, _) = client();
            let s = c.status().unwrap();
            assert!(s.completed());
            assert_eq!(s.ssid.as_deref(), Some("lab-main"));
            assert_eq!(s.freq, 5180);
            assert_eq!(s.id.as_deref(), Some("3"));
        }

        #[test]
        fn it_reads_a_disconnected_status() {
            let (mut c, bus) = client();
            bus.put(&format!("{IF} Get {PROP}.State"), text("disconnected"));
            bus.put(&format!("{IF} Get {PROP}.CurrentBSS"), text("/"));
            bus.put(&format!("{IF} Get {PROP}.CurrentNetwork"), text("/"));
            let s = c.status().unwrap();
            assert_eq!(s, Status { state: "DISCONNECTED".into(), ..Status::default() });
        }

        #[test]
        fn it_reads_blocks_and_keep_off_lists() {
            let (mut c, _) = client();
            let nets = c.networks();
            assert_eq!(nets, [SavedNet { id: "3".into(), ssid: "lab-main".into(), disabled: false }]);
            assert_eq!(c.keep_off("3"), [Bssid::parse("02:00:00:00:00:09").unwrap()]);
        }

        #[test]
        fn it_counts_only_radios_younger_than_the_mark() {
            let (mut c, _) = client();
            c.epoch = Instant::now().checked_sub(std::time::Duration::from_secs(20)).unwrap();
            assert_eq!(c.heard_since(14), 1);
        }

        #[test]
        fn it_finds_the_interface_again_after_a_restart() {
            let (mut c, bus) = client();
            let gone = "org.freedesktop.DBus.Error.UnknownObject";
            bus.fail(&format!("{IF} Get {PROP}.State"), BusFault::Refused, gone);
            let new = "/fi/w1/wpa_supplicant1/Interfaces/1";
            bus.put(&format!("{ROOT} GetInterface wlan0"), text(new));
            bus.on(&format!("{new} Get {PROP}.State"), text("scanning"));
            assert!(c.ping());
            assert_eq!(c.path, new);
        }
    }

    mod acting {
        use super::*;

        #[test]
        fn it_tells_busy_from_refused() {
            let (mut c, bus) = client();
            let scan = format!("{IF} Scan Type=active");
            bus.accept(&scan);
            assert_eq!(c.scan(), ScanOutcome::Started);
            bus.fail(&scan, BusFault::Refused, "fi.w1.wpa_supplicant1.Interface.ScanError");
            assert!(matches!(c.scan(), ScanOutcome::Refused(_)));
            bus.put(&format!("{IF} Get {PROP}.Scanning"), Val::Bool(true));
            assert_eq!(c.scan(), ScanOutcome::Busy);
        }

        #[test]
        fn it_falls_back_to_the_old_keep_off_name() {
            let (mut c, bus) = client();
            let set =
                |key: &str| format!("{IF}/Networks/3 Set {NETWORK}.Properties={{{key}=02:00:00:00:00:01}}");
            bus.accept(&set("bssid_blacklist"));
            assert!(c.set_keep_off("3", &[Bssid::parse("02:00:00:00:00:01").unwrap()]));
            assert!(bus.asked().contains(&set("bssid_ignore")));
        }

        #[test]
        fn it_knows_a_version_without_roam() {
            let (mut c, bus) = client();
            assert!(c.can_roam());
            bus.put(&format!("{IF} Introspect"), text("<method name=\"Scan\"/>"));
            assert!(!c.can_roam());
        }

        #[test]
        fn it_says_why_it_cannot_open() {
            let bus = FakeBus::new();
            assert!(DbusClient::open(bus.clone(), "wlan0").err().unwrap().contains("not there"));
            bus.own(SERVICE);
            bus.fail(&format!("{ROOT} GetInterface wlan0"), BusFault::Denied, "AccessDenied");
            assert!(DbusClient::open(bus, "wlan0").err().unwrap().contains("AccessDenied"));
        }
    }
}
