//! NetworkManager.
//!
//! Work is split by who knows best. Radio-level work (signal, scan, radios, roam, keep-off) goes
//! to the daemon under NetworkManager: its wpa_supplicant (`wpa`) or iwd (`iwd`). NetworkManager
//! takes an outside roam as a normal roam. Connection-level work (reconnect, name switch, "did
//! the user disconnect?") goes to `nmcli`, because NetworkManager holds those decisions.
//!
//! When the daemon underneath cannot be reached, `nmcli` alone still lists radios, but cannot
//! steer: its only lock is the profile's `bssid`, which is saved and stops all roaming.

use std::rc::Rc;
use std::time::Duration;

use super::iface::Iface;
use super::iwd::IwdWifi;
use super::wpa::{Status, Supplicant, ids_named, supplicant_caps};
use crate::command::{self, Output};
use crate::platform::Wifi;
use crate::types::{Bssid, Caps, Link, LinkState, Radio, ScanOutcome};

/// Bus name of NetworkManager.
pub const SERVICE: &str = "org.freedesktop.NetworkManager";
/// Longest wait for one `nmcli` command.
const NMCLI_LIMIT: Duration = Duration::from_secs(10);
/// Device state "unmanaged" (the user or another program took the device from NetworkManager).
const UNMANAGED: u32 = 10;
/// Device state "unavailable" (Wi-Fi switched off, or no supplicant).
const UNAVAILABLE: u32 = 20;
/// Device state "disconnected".
const DISCONNECTED: u32 = 30;
/// Device state "activated".
const ACTIVATED: u32 = 100;
/// Device state reason "disconnected by user or client" (`nmcli con down`, the applets).
const BY_USER: u32 = 39;
/// Profile type of Wi-Fi networks.
const WIFI_TYPE: &str = "802-11-wireless";

/// Runs `nmcli` with the given arguments.
pub trait Nmcli {
    /// Output: exit success and what it printed.
    fn run(&self, args: &[&str]) -> Output;
}

/// The real `nmcli`.
pub struct SystemNmcli;

impl Nmcli for SystemNmcli {
    /// Runs `nmcli` with `args`.
    fn run(&self, args: &[&str]) -> Output {
        // command::run: no shell, LC_ALL=C (nmcli translates its state words), a time limit.
        command::run(&["nmcli".to_string()], args, NMCLI_LIMIT)
    }
}

/// The daemon that does the radio work under NetworkManager.
pub enum RadioLayer {
    /// wpa_supplicant, over either transport.
    Wpa(Box<dyn Supplicant>),
    /// iwd.
    Iwd(Box<IwdWifi>),
    /// None reachable, and why: `nmcli` has to do.
    NmcliOnly(String),
}

/// Looks for the radio layer (again).
pub type FindLayer = Box<dyn Fn() -> RadioLayer>;

/// The NetworkManager stack.
pub struct NmWifi {
    nmcli: Rc<dyn Nmcli>,
    iface: Iface,
    find: FindLayer,
    layer: RadioLayer,
    /// Network name last in use, to reconnect to.
    last_ssid: Option<String>,
    /// The daemon that did not answer the last `daemon_alive`.
    silent: Option<&'static str>,
}

/// Splits one line of `nmcli -t`: fields end at `:`; `\:` and `\\` are literal characters.
///
/// Input: the line. Output: the fields, unescaped.
pub fn split_terse(line: &str) -> Vec<String> {
    let mut fields = vec![String::new()];
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == ':' {
            fields.push(String::new());
            continue;
        }
        let literal = if c == '\\' { chars.next().unwrap_or(c) } else { c };
        if let Some(field) = fields.last_mut() {
            field.push(literal);
        }
    }
    fields
}

/// NetworkManager's signal percentage back to dBm. It maps -100..-40 dBm onto 0..100 %, so
/// everything stronger than -40 reads as -40.
///
/// Input: 0..=100. Output: `-40 - ceil(3 * (100 - pct) / 5)`.
pub fn percent_to_dbm(pct: u8) -> i32 {
    let missing = 100 - i32::from(pct.min(100));
    -40 - (3 * missing + 4) / 5
}

/// Parses `nmcli -t -f BSSID,SSID,FREQ,SIGNAL[,ACTIVE] dev wifi list`.
///
/// Output: the radios, each with "in use" (false when the field is not there).
pub fn parse_wifi_list(text: &str) -> Vec<(Radio, bool)> {
    text.lines()
        .filter_map(|line| {
            let f = split_terse(line);
            let radio = Radio {
                bssid: Bssid::parse(f.first()?)?,
                ssid: f.get(1)?.clone(),
                freq: f.get(2)?.split_whitespace().next()?.parse().ok()?,
                level: percent_to_dbm(f.get(3)?.parse().ok()?),
            };
            Some((radio, f.get(4).is_some_and(|a| a == "yes")))
        })
        .collect()
}

/// True when NetworkManager manages `iface`.
///
/// Inputs: `nmcli`, the interface name. Output: an error when `nmcli` is missing or fails, which
/// says nothing about who manages the interface.
pub fn manages(nmcli: &dyn Nmcli, iface: &str) -> Result<bool, String> {
    let out = nmcli.run(&["-t", "-f", "DEVICE,TYPE,STATE", "dev"]);
    if !out.ok {
        return Err(format!(
            "NetworkManager runs, but nmcli gives no answer ({}); without nmcli, set WIFI_GUARD_BACKEND",
            out.text()
        ));
    }
    Ok(out.stdout.lines().map(split_terse).any(|f| {
        f.first().is_some_and(|d| d == iface)
            && f.get(1).is_some_and(|t| t == "wifi")
            && f.get(2).is_some_and(|s| !s.starts_with("unmanaged"))
    }))
}

/// What NetworkManager says about the device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DeviceState {
    state: u32,
    reason: u32,
    /// False after a deliberate disconnect of the device: NetworkManager then waits for the user.
    autoconnect: bool,
}

/// Parses `nmcli -t -f GENERAL.STATE,GENERAL.REASON,GENERAL.AUTOCONNECT dev show IF`.
fn parse_device(text: &str) -> DeviceState {
    let value = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(':'));
    // "30 (disconnected)": the number is the part that never changes.
    let number =
        |key: &str| value(key).and_then(|v| v.split_whitespace().next()?.parse().ok()).unwrap_or_default();
    DeviceState {
        state: number("GENERAL.STATE"),
        reason: number("GENERAL.REASON"),
        autoconnect: value("GENERAL.AUTOCONNECT") != Some("no"),
    }
}

/// One saved Wi-Fi profile.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Profile {
    uuid: String,
    /// Unix time it was last active (0 = never).
    used: u64,
}

/// Parses `nmcli -t -f NAME,UUID,TYPE,TIMESTAMP con show`.
///
/// Output: the Wi-Fi profiles, most recently used first.
fn parse_profiles(text: &str) -> Vec<Profile> {
    let mut all: Vec<Profile> = text
        .lines()
        .map(split_terse)
        .filter(|f| f.get(2).is_some_and(|t| t == WIFI_TYPE))
        .filter_map(|f| {
            Some(Profile {
                uuid: f.get(1)?.clone(),
                used: f.get(3).and_then(|t| t.parse().ok()).unwrap_or(0),
            })
        })
        .collect();
    all.sort_by_key(|p| std::cmp::Reverse(p.used));
    all
}

impl NmWifi {
    /// The stack for `iface`; `find` looks for the daemon that does the radio work.
    pub fn new(nmcli: Rc<dyn Nmcli>, iface: Iface, find: FindLayer) -> NmWifi {
        let layer = find();
        NmWifi { nmcli, iface, find, layer, last_ssid: None, silent: None }
    }

    /// Looks for the radio layer again when there is none or it stopped answering.
    fn refresh_layer(&mut self) {
        let fine = match &mut self.layer {
            RadioLayer::Wpa(c) => c.ping(),
            RadioLayer::Iwd(w) => w.daemon_alive(),
            RadioLayer::NmcliOnly(_) => false,
        };
        if !fine {
            self.layer = (self.find)();
        }
    }

    /// The device state, or `None` when `nmcli` gives none.
    fn device(&self) -> Option<DeviceState> {
        let fields = "GENERAL.STATE,GENERAL.REASON,GENERAL.AUTOCONNECT";
        let out = self.nmcli.run(&["-t", "-f", fields, "dev", "show", self.iface.name()]);
        out.ok.then(|| parse_device(&out.stdout))
    }

    /// Radios in NetworkManager's list, without starting a scan.
    fn list(&self) -> Vec<(Radio, bool)> {
        let fields = "BSSID,SSID,FREQ,SIGNAL,ACTIVE";
        let out = self.nmcli.run(&[
            "-t",
            "-f",
            fields,
            "dev",
            "wifi",
            "list",
            "ifname",
            self.iface.name(),
            "--rescan",
            "no",
        ]);
        parse_wifi_list(&out.stdout)
    }

    /// The link while the radio layer reports no connection, or cannot be asked.
    ///
    /// Input `silent`: the radio layer gave no answer, so NetworkManager's word counts alone.
    fn link_from_nm(&self, silent: bool) -> Link {
        let Some(dev) = self.device() else { return Link::bare(self.iface.missing_state()) };
        match dev.state {
            ACTIVATED if silent => self.active_link(),
            UNMANAGED => Link::bare(LinkState::UserDisconnected),
            DISCONNECTED if !dev.autoconnect || dev.reason == BY_USER => {
                Link::bare(LinkState::UserDisconnected)
            }
            UNAVAILABLE if self.switched_off() => Link::bare(LinkState::RadioOff),
            _ => Link::bare(LinkState::Disconnected),
        }
    }

    /// The connected link as `nmcli` lists it.
    fn active_link(&self) -> Link {
        let mut link = Link::bare(LinkState::Connected);
        if let Some((r, _)) = self.list().into_iter().find(|(_, active)| *active) {
            link.ssid = Some(r.ssid).filter(|s| !s.is_empty());
            link.bssid = Some(r.bssid);
            link.freq = r.freq;
        }
        link
    }

    /// True when Wi-Fi is switched off in NetworkManager or by a hardware switch.
    fn switched_off(&self) -> bool {
        let out = self.nmcli.run(&["-t", "-f", "WIFI-HW,WIFI", "radio"]);
        out.ok && out.stdout.lines().any(|l| split_terse(l).iter().any(|f| f == "disabled"))
    }

    /// The saved Wi-Fi profiles, most recently used first.
    fn profiles(&self) -> Vec<Profile> {
        parse_profiles(&self.nmcli.run(&["-t", "-f", "NAME,UUID,TYPE,TIMESTAMP", "con", "show"]).stdout)
    }

    /// The network name of a profile; `None` when it is bound to another interface.
    fn profile_ssid(&self, uuid: &str) -> Option<String> {
        let fields = "802-11-wireless.ssid,connection.interface-name";
        let out = self.nmcli.run(&["-t", "-f", fields, "con", "show", "uuid", uuid]);
        let value = |key: &str| {
            // `con show` prints one property per line, and nmcli escapes only its tables.
            out.stdout.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(':')).map(str::to_string)
        };
        let bound = value("connection.interface-name").unwrap_or_default();
        if !bound.is_empty() && bound != self.iface.name() {
            return None;
        }
        value("802-11-wireless.ssid")
    }

    /// The most recently used profile for network `ssid`. Profile names are free text, so the
    /// network name inside each profile decides.
    fn profile_for(&self, ssid: &str) -> Option<String> {
        self.profiles().into_iter().map(|p| p.uuid).find(|u| self.profile_ssid(u).as_deref() == Some(ssid))
    }

    /// Activates the profile for `ssid`. Output: NetworkManager took the request.
    fn activate(&self, ssid: &str) -> bool {
        let Some(uuid) = self.profile_for(ssid) else { return false };
        // --wait 0: only ask; the engine watches the link itself.
        self.nmcli.run(&["--wait", "0", "con", "up", "uuid", &uuid, "ifname", self.iface.name()]).ok
    }

    /// Asks NetworkManager to scan. It limits how often that may happen, which is no fault.
    fn nm_scan(&self) -> ScanOutcome {
        let out = self.nmcli.run(&["dev", "wifi", "rescan", "ifname", self.iface.name()]);
        if out.ok {
            return ScanOutcome::Started;
        }
        let why = out.text();
        if why.contains("immediately following previous scan") || why.contains("already scanning") {
            return ScanOutcome::Busy;
        }
        ScanOutcome::Refused(why.lines().next().unwrap_or_default().to_string())
    }
}

impl Wifi for NmWifi {
    /// The stack and how it is reached, for the log.
    fn name(&self) -> String {
        match &self.layer {
            RadioLayer::Wpa(c) => format!("NetworkManager (wpa_supplicant, {})", c.transport()),
            RadioLayer::Iwd(_) => "NetworkManager (iwd)".to_string(),
            RadioLayer::NmcliOnly(_) => "NetworkManager (nmcli only)".to_string(),
        }
    }

    /// What works here, with the reasons for what does not.
    fn caps(&mut self) -> Caps {
        self.refresh_layer();
        let base = match &mut self.layer {
            RadioLayer::Wpa(c) => supplicant_caps(c.as_mut()),
            RadioLayer::Iwd(w) => w.caps(),
            RadioLayer::NmcliOnly(why) => Caps {
                steer: false,
                steer_timeout: 0,
                keep_off: false,
                reasons: vec![format!("wpa_supplicant behind NetworkManager cannot be reached: {why}")],
                ..Caps::full()
            },
        };
        // NetworkManager shows a deliberate disconnect and joins networks by itself.
        Caps { user_disconnect: true, self_joins: true, ..base }
    }

    /// The current link.
    fn link(&mut self) -> Link {
        let (connected, silent) = match &mut self.layer {
            RadioLayer::Wpa(c) => {
                let status = c.status();
                let silent = status.is_none();
                (status.filter(Status::completed).map(|s| s.link(LinkState::Connected)), silent)
            }
            RadioLayer::Iwd(w) => {
                let link = Some(w.link()).filter(Link::connected);
                let silent = link.is_none() && !w.daemon_alive();
                (link, silent)
            }
            RadioLayer::NmcliOnly(_) => (None, true),
        };
        let link = connected.unwrap_or_else(|| self.link_from_nm(silent));
        if link.ssid.is_some() {
            self.last_ssid.clone_from(&link.ssid);
        }
        link
    }

    /// Signal of the link in dBm, when known.
    fn signal(&mut self) -> Option<i32> {
        match &mut self.layer {
            RadioLayer::Wpa(c) => c.signal(),
            RadioLayer::Iwd(w) => w.signal(),
            RadioLayer::NmcliOnly(_) => self.list().into_iter().find(|(_, on)| *on).map(|(r, _)| r.level),
        }
    }

    /// Starts a scan; a scan already under way is `Busy`, not a refusal.
    fn scan(&mut self) -> ScanOutcome {
        match &mut self.layer {
            RadioLayer::Wpa(c) => c.scan(),
            RadioLayer::Iwd(w) => w.scan(),
            RadioLayer::NmcliOnly(_) => self.nm_scan(),
        }
    }

    /// Radios known from the last scans (empty when the stack does not list them).
    fn radios(&mut self) -> Vec<Radio> {
        match &mut self.layer {
            RadioLayer::Wpa(c) => c.radios(),
            RadioLayer::Iwd(w) => w.radios(),
            RadioLayer::NmcliOnly(_) => self.list().into_iter().map(|(r, _)| r).collect(),
        }
    }

    /// A marker taken before a scan, for `heard_since`.
    fn scan_mark(&mut self) -> u64 {
        match &mut self.layer {
            RadioLayer::Wpa(c) => c.mark(),
            _ => 0,
        }
    }

    /// With `nmcli` only, what NetworkManager still lists is the count: it drops radios that
    /// scans no longer hear, but only after a while, so this errs towards "the card is fine".
    fn heard_since(&mut self, mark: u64) -> usize {
        match &mut self.layer {
            RadioLayer::Wpa(c) => c.heard_since(mark),
            RadioLayer::Iwd(w) => w.heard_since(mark),
            RadioLayer::NmcliOnly(_) => self.list().len(),
        }
    }

    /// Asks for a move to radio `bssid`. Output: request taken.
    fn roam(&mut self, bssid: &Bssid) -> bool {
        match &mut self.layer {
            RadioLayer::Wpa(c) => c.roam(bssid),
            RadioLayer::Iwd(w) => w.roam(bssid),
            RadioLayer::NmcliOnly(_) => false,
        }
    }

    /// Ids of the network blocks named `ssid` (empty without a keep-off list).
    fn networks_named(&mut self, ssid: &str) -> Vec<String> {
        match &mut self.layer {
            RadioLayer::Wpa(c) => ids_named(c.as_mut(), ssid),
            _ => Vec::new(),
        }
    }

    /// The keep-off list of network `id` (empty when unset or unsupported).
    fn keep_off(&mut self, id: &str) -> Vec<Bssid> {
        match &mut self.layer {
            RadioLayer::Wpa(c) => c.keep_off(id),
            _ => Vec::new(),
        }
    }

    /// Replaces the keep-off list of network `id`. Output: accepted.
    fn set_keep_off(&mut self, id: &str, list: &[Bssid]) -> bool {
        match &mut self.layer {
            RadioLayer::Wpa(c) => c.set_keep_off(id, list),
            _ => false,
        }
    }

    /// Connects again to the network in use.
    fn reconnect(&mut self) {
        if self.last_ssid.clone().is_some_and(|s| self.activate(&s)) {
            return;
        }
        // No network known, or its profile is gone: NetworkManager picks the best profile. A
        // refusal shows as "still not connected", which the engine handles.
        let _ = self.nmcli.run(&["--wait", "0", "con", "up", "ifname", self.iface.name()]);
    }

    /// True when the daemons behind this stack answer.
    fn daemon_alive(&mut self) -> bool {
        let out = self.nmcli.run(&["-t", "-f", "RUNNING", "general"]);
        if !out.ok || out.stdout.trim() != "running" {
            self.silent = Some("NetworkManager");
            return false;
        }
        let (name, answers) = match &mut self.layer {
            RadioLayer::Wpa(c) => ("wpa_supplicant", c.ping()),
            RadioLayer::Iwd(w) => ("iwd", w.daemon_alive()),
            RadioLayer::NmcliOnly(_) => ("NetworkManager", true),
        };
        self.silent = (!answers).then_some(name);
        self.silent.is_none()
    }

    /// The daemon to name in log sentences.
    fn daemon_name(&self) -> String {
        self.silent.unwrap_or("NetworkManager").to_string()
    }

    /// Moves to the saved network `ssid`. Output: request taken.
    fn switch_network(&mut self, ssid: &str) -> bool {
        self.activate(ssid)
    }

    /// Names of the saved networks.
    fn saved_names(&mut self) -> Vec<String> {
        self.profiles().iter().filter_map(|p| self.profile_ssid(&p.uuid)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::iwd::tests::{DEV, iwd_bus};
    use super::super::testing::{FakeNmcli, FakePort};
    use super::super::wpa_socket::SocketClient;
    use super::*;

    const WIFI_LIST: &str = include_str!("../../../tests/fixtures/linux/wifi/nmcli_wifi_list.txt");
    const PROFILES: &str = include_str!("../../../tests/fixtures/linux/wifi/nmcli_profiles.txt");
    const STATUS: &str = include_str!("../../../tests/fixtures/linux/wifi/wpa_status.txt");

    const SHOW: &str = "-t -f GENERAL.STATE,GENERAL.REASON,GENERAL.AUTOCONNECT dev show lo";
    const LIST: &str = "-t -f BSSID,SSID,FREQ,SIGNAL,ACTIVE dev wifi list ifname lo --rescan no";
    const RUNNING: &str = "-t -f RUNNING general";
    const NEW_UUID: &str = "00000000-0000-4000-8000-000000000003";

    /// The `nmcli` command that activates profile `uuid`.
    fn up(uuid: &str) -> String {
        format!("--wait 0 con up uuid {uuid} ifname lo")
    }

    /// An `nmcli` with three saved profiles, two of them for `lab-main`.
    fn nmcli() -> Rc<FakeNmcli> {
        let n = FakeNmcli::new();
        n.put(RUNNING, "running\n");
        n.put("-t -f NAME,UUID,TYPE,TIMESTAMP con show", PROFILES);
        for (last, ssid, bound) in [(1, "lab-main", ""), (2, "My:N\\et", ""), (3, "lab-main", "lo")] {
            let args = format!(
                "-t -f 802-11-wireless.ssid,connection.interface-name con show uuid \
                 00000000-0000-4000-8000-00000000000{last}"
            );
            n.put(&args, &format!("802-11-wireless.ssid:{ssid}\nconnection.interface-name:{bound}\n"));
        }
        n
    }

    /// The stack over a scripted supplicant.
    fn over_wpa() -> (NmWifi, Rc<FakeNmcli>, FakePort) {
        let (n, port) = (nmcli(), FakePort::new());
        let p = port.clone();
        let find: FindLayer = Box::new(move || RadioLayer::Wpa(Box::new(SocketClient::new(p.clone()))));
        (NmWifi::new(n.clone(), Iface::new("lo"), find), n, port)
    }

    /// The stack with nothing but `nmcli`.
    fn nmcli_only() -> (NmWifi, Rc<FakeNmcli>) {
        let n = nmcli();
        let find: FindLayer = Box::new(|| RadioLayer::NmcliOnly("no control socket".into()));
        (NmWifi::new(n.clone(), Iface::new("lo"), find), n)
    }

    mod parsers {
        use super::*;

        #[test]
        fn it_unescapes_a_wifi_line() {
            let r = parse_wifi_list(r"02\:00\:00\:00\:00\:01:My\:Net:5180 MHz:62");
            let (radio, active) = &r[0];
            assert_eq!(radio.bssid.as_str(), "02:00:00:00:00:01");
            assert_eq!(radio.ssid, "My:Net");
            assert_eq!((radio.freq, radio.level, *active), (5180, -63, false));
        }

        #[test]
        fn it_inverts_the_percentage() {
            assert_eq!(percent_to_dbm(100), -40);
            assert_eq!(percent_to_dbm(50), -70);
            assert_eq!(percent_to_dbm(0), -100);
            // Forward again with NetworkManager's formula: every percentage must come back.
            for dbm in -100..=-40 {
                let pct = 100 - (100 * (-40 - dbm)) / 60;
                assert_eq!(percent_to_dbm(u8::try_from(pct).unwrap()), dbm);
            }
        }

        #[test]
        fn it_keeps_backslashes_and_empty_fields() {
            assert_eq!(split_terse(r"a\\b::c"), ["a\\b", "", "c"]);
        }

        #[test]
        fn it_orders_wifi_profiles_by_last_use() {
            let p = parse_profiles(PROFILES);
            assert_eq!(p.len(), 3);
            assert_eq!(p[0].uuid, NEW_UUID);
        }
    }

    mod link {
        use super::*;

        /// The state when the supplicant rests and `nmcli dev show` prints this.
        fn idle(state: &str, reason: &str, auto: &str) -> LinkState {
            let (mut w, n, port) = over_wpa();
            port.put("STATUS", "wpa_state=DISCONNECTED\n");
            let text =
                format!("GENERAL.STATE:{state}\nGENERAL.REASON:{reason}\nGENERAL.AUTOCONNECT:{auto}\n");
            n.put(SHOW, &text);
            n.put("-t -f WIFI-HW,WIFI radio", "enabled:disabled\n");
            w.link().state
        }

        #[test]
        fn it_takes_the_connected_link_from_the_supplicant() {
            let (mut w, n, port) = over_wpa();
            port.put("STATUS", STATUS);
            assert_eq!(w.link().ssid.as_deref(), Some("lab-main"));
            assert!(n.asked().is_empty());
        }

        #[test]
        fn it_sees_a_deliberate_disconnect() {
            assert_eq!(idle("30 (disconnected)", "0 (none)", "no"), LinkState::UserDisconnected);
            assert_eq!(idle("30 (disconnected)", "39 (user)", "yes"), LinkState::UserDisconnected);
        }

        #[test]
        fn it_does_not_take_a_lost_network_for_one() {
            assert_eq!(idle("30 (disconnected)", "53 (not found)", "yes"), LinkState::Disconnected);
            assert_eq!(idle("50 (connecting)", "0 (none)", "yes"), LinkState::Disconnected);
        }

        #[test]
        fn it_leaves_a_device_taken_from_networkmanager_alone() {
            assert_eq!(idle("10 (unmanaged)", "0 (none)", "yes"), LinkState::UserDisconnected);
        }

        #[test]
        fn it_believes_networkmanager_while_the_supplicant_is_silent() {
            let (mut w, n, _) = over_wpa();
            n.put(SHOW, "GENERAL.STATE:100 (connected)\n");
            n.put(LIST, WIFI_LIST);
            let l = w.link();
            assert!(l.connected());
            assert_eq!(l.ssid.as_deref(), Some("lab-main"));
        }

        #[test]
        fn it_sees_wifi_switched_off() {
            assert_eq!(idle("20 (unavailable)", "0 (none)", "yes"), LinkState::RadioOff);
        }

        #[test]
        fn it_reads_the_link_with_nmcli_only() {
            let (mut w, n) = nmcli_only();
            n.put(SHOW, "GENERAL.STATE:100 (connected)\n");
            n.put(LIST, WIFI_LIST);
            let l = w.link();
            assert!(l.connected());
            assert_eq!(l.ssid.as_deref(), Some("lab-main"));
            assert_eq!(l.freq, 5180);
            assert_eq!(w.signal(), Some(-52));
            assert_eq!(w.radios().len(), 3);
        }
    }

    mod capabilities {
        use super::*;

        #[test]
        fn it_has_everything_with_a_supplicant() {
            let (mut w, _, _) = over_wpa();
            let c = w.caps();
            assert!(c.can_choose() && c.keep_off && c.self_joins && c.user_disconnect);
            assert_eq!(c.off_sentence(), None);
            assert_eq!(w.name(), "NetworkManager (wpa_supplicant, control socket)");
        }

        #[test]
        fn it_cannot_steer_with_nmcli_only_and_says_why() {
            let (mut w, _) = nmcli_only();
            let c = w.caps();
            assert!(c.list_radios && c.bssid && !c.steer && !c.keep_off);
            assert!(c.off_sentence().unwrap().contains("no control socket"));
            assert!(!w.roam(&Bssid::parse("02:00:00:00:00:01").unwrap()));
        }

        #[test]
        fn it_picks_up_a_supplicant_that_appears_later() {
            let there = Rc::new(std::cell::Cell::new(false));
            let seen = there.clone();
            let find: FindLayer = Box::new(move || {
                if seen.get() {
                    return RadioLayer::Wpa(Box::new(SocketClient::new(FakePort::new())));
                }
                RadioLayer::NmcliOnly("not yet".into())
            });
            let mut w = NmWifi::new(nmcli(), Iface::new("lo"), find);
            assert!(!w.caps().steer);
            there.set(true);
            assert!(w.caps().steer);
        }

        #[test]
        fn it_reads_radios_from_iwd_underneath() {
            let bus = iwd_bus("lo");
            let find: FindLayer = Box::new(move || {
                RadioLayer::Iwd(Box::new(IwdWifi::new(bus.clone(), Iface::new("lo"), DEV.into())))
            });
            let mut w = NmWifi::new(nmcli(), Iface::new("lo"), find);
            let c = w.caps();
            assert!(!c.can_choose() && c.user_disconnect);
            assert_eq!(w.link().ssid.as_deref(), Some("lab-main"));
            assert_eq!(w.signal(), Some(-58));
        }
    }

    mod acting {
        use super::*;

        #[test]
        fn it_finds_the_network_block_by_name_every_time() {
            let (mut w, _, port) = over_wpa();
            port.then("LIST_NETWORKS", "h\n0\tlab-main\tany\t[CURRENT]\n");
            port.then("LIST_NETWORKS", "h\n4\tlab-main\tany\t[CURRENT]\n");
            assert_eq!(w.networks_named("lab-main"), ["0"]);
            assert_eq!(w.networks_named("lab-main"), ["4"]);
        }

        #[test]
        fn it_switches_with_the_most_recent_profile_of_that_name() {
            let (mut w, n, _) = over_wpa();
            n.put(&up(NEW_UUID), "");
            assert!(w.switch_network("lab-main"));
            assert!(!w.switch_network("nowhere"));
            n.put(&up("00000000-0000-4000-8000-000000000002"), "");
            assert!(w.switch_network("My:N\\et"));
        }

        #[test]
        fn it_reconnects_to_the_network_in_use() {
            let (mut w, n, port) = over_wpa();
            port.put("STATUS", STATUS);
            w.link();
            n.put(&up(NEW_UUID), "");
            w.reconnect();
            assert_eq!(n.asked().last(), Some(&up(NEW_UUID)));
        }

        #[test]
        fn it_lets_networkmanager_pick_when_no_name_is_known() {
            let (mut w, n, _) = over_wpa();
            w.reconnect();
            assert_eq!(n.asked(), ["--wait 0 con up ifname lo"]);
        }

        #[test]
        fn it_takes_the_scan_limit_as_busy() {
            let (mut w, n) = nmcli_only();
            let rescan = "dev wifi rescan ifname lo";
            n.fail(rescan, "Error: Scanning not allowed immediately following previous scan.");
            assert_eq!(w.scan(), ScanOutcome::Busy);
            n.fail(rescan, "Error: Scanning not allowed while unavailable.");
            assert!(matches!(w.scan(), ScanOutcome::Refused(_)));
        }

        #[test]
        fn it_names_the_daemon_that_is_silent() {
            let (mut w, n, port) = over_wpa();
            assert!(w.daemon_alive());
            port.put("PING", "");
            assert!(!w.daemon_alive());
            assert_eq!(w.daemon_name(), "wpa_supplicant");
            n.put(RUNNING, "not running\n");
            assert!(!w.daemon_alive());
            assert_eq!(w.daemon_name(), "NetworkManager");
        }

        #[test]
        fn it_lists_saved_names() {
            let (mut w, _, _) = over_wpa();
            assert_eq!(w.saved_names(), ["lab-main", "lab-main", "My:N\\et"]);
        }
    }
}
