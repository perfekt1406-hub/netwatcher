//! wpa_supplicant: what its two transports have in common, and the stack for a standalone one.
//!
//! `Supplicant` is the one client the rest of the code talks to. It is implemented over the
//! control socket (`wpa_socket`) and over D-Bus (`wpa_dbus`), with the same types coming out of
//! both. `WpaWifi` is the engine-facing stack when wpa_supplicant runs on its own; behind
//! NetworkManager the same client is used by `nm`.

use super::iface::Iface;
use crate::platform::Wifi;
use crate::types::{Bssid, Caps, Link, LinkState, Radio, ScanOutcome};

/// Seconds after which a name switch counts as failed and the other networks are allowed again
/// (longer than the 10 s the engine waits for the new name).
const SWITCH_LIMIT: f64 = 12.0;
/// Seconds wpa_supplicant must rest in `DISCONNECTED` before a deliberate disconnect is tested.
const QUIET: f64 = 10.0;
/// Seconds given to the test scan of a deliberate disconnect.
const PROBE: f64 = 8.0;
/// Seconds after which a test scan still under way is given up. Scans of three bands with radar
/// channels take far longer than `PROBE` on some cards.
const PROBE_LIMIT: f64 = 30.0;

/// wpa_supplicant's view of the link.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    /// `wpa_state` in upper case (`COMPLETED`, `SCANNING`, ...).
    pub state: String,
    /// Network name, decoded.
    pub ssid: Option<String>,
    /// Radio in use.
    pub bssid: Option<Bssid>,
    /// Frequency in MHz (0 when unknown).
    pub freq: u32,
    /// Id of the network block in use.
    pub id: Option<String>,
}

impl Status {
    /// True when associated and authenticated.
    pub fn completed(&self) -> bool {
        self.state == "COMPLETED"
    }

    /// The engine's link in the given state, with everything known filled in.
    pub fn link(&self, state: LinkState) -> Link {
        Link {
            state,
            ssid: self.ssid.clone(),
            bssid: self.bssid.clone(),
            freq: self.freq,
            net_id: self.id.clone(),
        }
    }
}

/// One network block of wpa_supplicant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedNet {
    /// Network id.
    pub id: String,
    /// Network name, decoded.
    pub ssid: String,
    /// True when the block is switched off.
    pub disabled: bool,
}

/// One wpa_supplicant interface, whatever the transport.
pub trait Supplicant {
    /// How it is reached: `control socket` or `D-Bus`.
    fn transport(&self) -> &'static str;
    /// True when it answers for this interface.
    fn ping(&mut self) -> bool;
    /// The current state, or `None` when it does not answer.
    fn status(&mut self) -> Option<Status>;
    /// Signal of the link in dBm.
    fn signal(&mut self) -> Option<i32>;
    /// Starts a scan.
    fn scan(&mut self) -> ScanOutcome;
    /// Radios it knows from the last scans.
    fn radios(&mut self) -> Vec<Radio>;
    /// A marker for `heard_since`.
    fn mark(&mut self) -> u64;
    /// Radios heard again or for the first time since `mark`.
    fn heard_since(&mut self, mark: u64) -> usize;
    /// True when it can be told to move to one radio.
    fn can_roam(&mut self) -> bool;
    /// Moves to radio `bssid` of the current network. Output: accepted.
    fn roam(&mut self, bssid: &Bssid) -> bool;
    /// All network blocks. Read again each time: NetworkManager replaces its block on every
    /// activation, so an id must never be remembered.
    fn networks(&mut self) -> Vec<SavedNet>;
    /// The keep-off list of block `id` (empty when none is set).
    fn keep_off(&mut self, id: &str) -> Vec<Bssid>;
    /// Replaces the keep-off list of block `id`. Output: accepted.
    fn set_keep_off(&mut self, id: &str, list: &[Bssid]) -> bool;
    /// Connects again to the best allowed network. Output: accepted.
    fn reassociate(&mut self) -> bool;
    /// Connects to block `id` and switches the others off. Output: accepted.
    fn select(&mut self, id: &str) -> bool;
    /// Allows block `id` again. Output: accepted.
    fn enable(&mut self, id: &str) -> bool;
}

/// Ids of the blocks named `ssid`.
///
/// Inputs: the client, the decoded name. Output: ids in the supplicant's order.
pub fn ids_named(client: &mut dyn Supplicant, ssid: &str) -> Vec<String> {
    client.networks().into_iter().filter(|n| n.ssid == ssid).map(|n| n.id).collect()
}

/// Undoes wpa_supplicant's printf-style escaping of network names (`\xNN`, `\"`, `\\`, `\n`,
/// `\r`, `\t`, `\e`), so names from every reply compare equal to each other and to the settings.
///
/// Input: the escaped text. Output: the name, with bytes that are not UTF-8 replaced.
pub fn decode_ssid(text: &str) -> String {
    let raw = text.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] != b'\\' || i + 1 >= raw.len() {
            out.push(raw[i]);
            i += 1;
            continue;
        }
        let (byte, used) = match raw[i + 1] {
            b'n' => (b'\n', 2),
            b'r' => (b'\r', 2),
            b't' => (b'\t', 2),
            b'e' => (0x1b, 2),
            b'x' => match hex_byte(raw.get(i + 2..i + 4)) {
                Some(b) => (b, 4),
                None => (b'\\', 1),
            },
            other => (other, 2),
        };
        out.push(byte);
        i += used;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Two hex digits as a byte.
fn hex_byte(digits: Option<&[u8]>) -> Option<u8> {
    let d = digits.filter(|d| d.iter().all(u8::is_ascii_hexdigit))?;
    std::str::from_utf8(d).ok().and_then(|s| u8::from_str_radix(s, 16).ok())
}

/// Reads a network name written as a config value: `"plain"`, `P"escaped"` or bare hex (names
/// with bytes outside printable ASCII).
///
/// Input: the value. Output: the name; the text itself when it fits none of the forms.
pub fn config_ssid(value: &str) -> String {
    let inner = |s: &str| s.strip_suffix('"').map(str::to_string);
    if let Some(name) = value.strip_prefix('"').and_then(inner) {
        return name;
    }
    if let Some(name) = value.strip_prefix("P\"").and_then(inner) {
        return decode_ssid(&name);
    }
    let raw: Option<Vec<u8>> = value.as_bytes().chunks(2).map(|c| hex_byte(Some(c))).collect();
    match raw {
        Some(b) if value.len().is_multiple_of(2) => String::from_utf8_lossy(&b).into_owned(),
        _ => value.to_string(),
    }
}

/// Reads a keep-off list as wpa_supplicant prints it: addresses separated by spaces. Anything
/// that is no address (`FAIL` for an unset list, masked entries) is left out.
pub fn parse_bssid_list(text: &str) -> Vec<Bssid> {
    text.split_whitespace().filter_map(Bssid::parse).collect()
}

/// The keep-off list as wpa_supplicant wants it.
pub fn join_bssids(list: &[Bssid]) -> String {
    list.iter().map(Bssid::as_str).collect::<Vec<_>>().join(" ")
}

/// Where the test for a deliberate disconnect stands.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Rest {
    /// wpa_supplicant is connected or working on it.
    Busy,
    /// Resting in `DISCONNECTED` since this time.
    Quiet(f64),
    /// A test scan is out: (time it started, marker from before it).
    Probing(f64, u64),
    /// The user disconnected.
    OnPurpose,
}

/// Tells a deliberate disconnect from a broken card.
///
/// `DISCONNECTED` alone proves nothing: wpa_supplicant passes through it between attempts, and
/// returns to it when the card refuses its scans, which is just the fault a card reset repairs.
/// So the state must last, and then one scan of our own must hear radios: the card works, and
/// wpa_supplicant still does not try. A manual scan does not make a disconnected supplicant
/// connect. `INACTIVE` (every network switched off) is clear at once.
#[derive(Debug)]
struct Purpose {
    rest: Rest,
}

impl Purpose {
    /// Takes in state `state` seen at `now`. Output: true when the user disconnected on purpose.
    fn judge(&mut self, state: &str, now: f64, client: &mut dyn Supplicant) -> bool {
        match (state, self.rest) {
            ("INACTIVE", _) => {
                self.rest = Rest::Busy;
                return true;
            }
            // The test scan itself shows as SCANNING.
            ("SCANNING", Rest::Probing(since, _)) if now - since < PROBE_LIMIT => {}
            ("DISCONNECTED", Rest::Busy) => self.rest = Rest::Quiet(now),
            ("DISCONNECTED", Rest::Quiet(since)) if now - since >= QUIET => {
                let mark = client.mark();
                self.rest = match client.scan() {
                    ScanOutcome::Started => Rest::Probing(now, mark),
                    _ => Rest::Quiet(now),
                };
            }
            ("DISCONNECTED", Rest::Probing(since, mark)) if now - since >= PROBE => {
                self.rest = if client.heard_since(mark) > 0 { Rest::OnPurpose } else { Rest::Quiet(now) };
            }
            ("DISCONNECTED", _) => {}
            _ => self.rest = Rest::Busy,
        }
        self.rest == Rest::OnPurpose
    }
}

/// A name switch under way: the blocks to allow again, and when to give up.
#[derive(Debug)]
struct Switch {
    to: String,
    enable: Vec<String>,
    until: f64,
}

/// Standalone wpa_supplicant.
pub struct WpaWifi {
    client: Box<dyn Supplicant>,
    iface: Iface,
    /// Monotonic seconds (replaced in tests).
    now: Box<dyn Fn() -> f64>,
    purpose: Purpose,
    switch: Option<Switch>,
}

impl WpaWifi {
    /// The stack over an opened client.
    ///
    /// Inputs: client, interface, a monotonic clock in seconds.
    pub fn new(client: Box<dyn Supplicant>, iface: Iface, now: Box<dyn Fn() -> f64>) -> WpaWifi {
        WpaWifi { client, iface, now, purpose: Purpose { rest: Rest::Busy }, switch: None }
    }

    /// Ends a name switch once it connected (or took too long) by allowing the other networks
    /// again, which `SELECT_NETWORK` switched off. Networks the user had switched off stay off.
    fn finish_switch(&mut self, status: &Status) {
        let Some(sw) = &self.switch else { return };
        let there = status.completed() && status.ssid.as_deref() == Some(sw.to.as_str());
        if there || (self.now)() >= sw.until {
            self.allow_others();
        }
    }

    /// Allows the networks that a name switch turned off.
    fn allow_others(&mut self) {
        for id in self.switch.take().map(|s| s.enable).unwrap_or_default() {
            self.client.enable(&id);
        }
    }
}

impl Drop for WpaWifi {
    /// A switch cut off halfway must not leave networks switched off.
    fn drop(&mut self) {
        self.allow_others();
    }
}

impl Wifi for WpaWifi {
    /// The stack and how it is reached, for the log.
    fn name(&self) -> String {
        format!("wpa_supplicant ({})", self.client.transport())
    }

    /// What works here, with the reasons for what does not.
    fn caps(&mut self) -> Caps {
        supplicant_caps(self.client.as_mut())
    }

    /// The current link.
    fn link(&mut self) -> Link {
        let Some(status) = self.client.status() else {
            return Link::bare(self.iface.missing_state());
        };
        self.finish_switch(&status);
        let now = (self.now)();
        let on_purpose = self.purpose.judge(&status.state, now, self.client.as_mut());
        if status.completed() {
            return status.link(LinkState::Connected);
        }
        if on_purpose && self.switch.is_none() {
            return status.link(LinkState::UserDisconnected);
        }
        status.link(LinkState::Disconnected)
    }

    /// Signal of the link in dBm, when known.
    fn signal(&mut self) -> Option<i32> {
        self.client.signal()
    }

    /// Starts a scan; a scan already under way is `Busy`, not a refusal.
    fn scan(&mut self) -> ScanOutcome {
        self.client.scan()
    }

    /// Radios known from the last scans (empty when the stack does not list them).
    fn radios(&mut self) -> Vec<Radio> {
        self.client.radios()
    }

    /// A marker taken before a scan, for `heard_since`.
    fn scan_mark(&mut self) -> u64 {
        self.client.mark()
    }

    /// How many radios were heard since `mark`.
    fn heard_since(&mut self, mark: u64) -> usize {
        self.client.heard_since(mark)
    }

    /// Asks for a move to radio `bssid`. Output: request taken.
    fn roam(&mut self, bssid: &Bssid) -> bool {
        self.client.roam(bssid)
    }

    /// Ids of the network blocks named `ssid` (empty without a keep-off list).
    fn networks_named(&mut self, ssid: &str) -> Vec<String> {
        ids_named(self.client.as_mut(), ssid)
    }

    /// The keep-off list of network `id` (empty when unset or unsupported).
    fn keep_off(&mut self, id: &str) -> Vec<Bssid> {
        self.client.keep_off(id)
    }

    /// Replaces the keep-off list of network `id`. Output: accepted.
    fn set_keep_off(&mut self, id: &str, list: &[Bssid]) -> bool {
        self.client.set_keep_off(id, list)
    }

    /// Connects again to the network in use.
    fn reconnect(&mut self) {
        // A refusal shows as "still not connected", which the engine handles itself.
        self.client.reassociate();
    }

    /// True when the daemons behind this stack answer.
    fn daemon_alive(&mut self) -> bool {
        self.client.ping()
    }

    /// The daemon to name in log sentences.
    fn daemon_name(&self) -> String {
        "wpa_supplicant".to_string()
    }

    /// Moves to the saved network `ssid`. Output: request taken.
    fn switch_network(&mut self, ssid: &str) -> bool {
        // An unfinished earlier switch left networks off: allow them before reading the list.
        self.allow_others();
        let nets = self.client.networks();
        let named = |n: &&SavedNet| n.ssid == ssid;
        let Some(target) = nets.iter().filter(named).find(|n| !n.disabled).or(nets.iter().find(named)) else {
            return false;
        };
        self.switch = Some(Switch {
            to: ssid.to_string(),
            enable: nets.iter().filter(|n| !n.disabled && n.id != target.id).map(|n| n.id.clone()).collect(),
            until: (self.now)() + SWITCH_LIMIT,
        });
        if self.client.select(&target.id) {
            return true;
        }
        self.allow_others();
        false
    }

    /// Names of the saved networks.
    fn saved_names(&mut self) -> Vec<String> {
        self.client.networks().into_iter().map(|n| n.ssid).collect()
    }
}

/// What a reachable wpa_supplicant can do: everything, except steering with versions whose D-Bus
/// API has no `Roam`.
pub fn supplicant_caps(client: &mut dyn Supplicant) -> Caps {
    let mut caps = Caps::full();
    if !client.can_roam() {
        caps.steer = false;
        caps.steer_timeout = 0;
        caps.reasons.push("this wpa_supplicant has no Roam call on D-Bus and no control socket".to_string());
    }
    caps
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::super::testing::FakePort;
    use super::super::wpa_socket::SocketClient;
    use super::*;

    const LIST: &str = include_str!("../../../tests/fixtures/linux/wifi/wpa_list_networks.txt");
    const STATUS: &str = include_str!("../../../tests/fixtures/linux/wifi/wpa_status.txt");

    /// A stack over a scripted socket with a clock the test moves.
    fn stack() -> (WpaWifi, FakePort, Rc<Cell<f64>>) {
        let port = FakePort::new();
        let time = Rc::new(Cell::new(0.0));
        let clock = time.clone();
        let wifi = WpaWifi::new(
            Box::new(SocketClient::new(port.clone())),
            Iface::new("lo"),
            Box::new(move || clock.get()),
        );
        (wifi, port, time)
    }

    /// The state reported when the supplicant is in `state` at time `t`.
    fn state_at(w: &mut WpaWifi, p: &FakePort, time: &Cell<f64>, t: f64, state: &str) -> LinkState {
        time.set(t);
        p.put("STATUS", &format!("wpa_state={state}\n"));
        w.link().state
    }

    mod names {
        use super::*;

        #[test]
        fn it_decodes_printf_escapes() {
            assert_eq!(decode_ssid(r"caf\xc3\xa9"), "café");
            assert_eq!(decode_ssid(r#"a\"b\\c\td\e"#), "a\"b\\c\td\u{1b}");
            assert_eq!(decode_ssid(r"\\x41"), r"\x41");
        }

        #[test]
        fn it_survives_broken_escapes() {
            assert_eq!(decode_ssid(r"a\xZZ"), r"a\xZZ");
            assert_eq!(decode_ssid(r"a\"), r"a\");
            assert_eq!(decode_ssid(r"a\xc"), r"a\xc");
        }

        #[test]
        fn it_reads_config_values() {
            assert_eq!(config_ssid("\"lab-main\""), "lab-main");
            assert_eq!(config_ssid("\"a\"b\""), "a\"b");
            assert_eq!(config_ssid("636166c3a9"), "café");
            assert_eq!(config_ssid(r#"P"caf\xc3\xa9""#), "café");
        }

        #[test]
        fn it_reads_an_unset_keep_off_list_as_empty() {
            assert!(parse_bssid_list("FAIL\n").is_empty());
            assert_eq!(parse_bssid_list("02:00:00:00:00:01 02:00:00:00:00:02").len(), 2);
        }
    }

    mod link {
        use super::*;

        #[test]
        fn it_reports_the_connected_link() {
            let (mut w, p, _) = stack();
            p.put("STATUS", STATUS);
            let l = w.link();
            assert!(l.connected());
            assert_eq!(l.ssid.as_deref(), Some("lab-main"));
            assert_eq!(l.net_id.as_deref(), Some("0"));
        }

        #[test]
        fn it_tells_a_missing_interface_from_a_silent_supplicant() {
            let (mut w, _, _) = stack();
            assert_eq!(w.link().state, LinkState::Disconnected);
            w.iface = Iface::new("nosuch0");
            assert_eq!(w.link().state, LinkState::NoInterface);
        }
    }

    mod deliberate_disconnect {
        use super::*;

        const SEEN: &str = "BSS RANGE=ALL MASK=0x400000";

        #[test]
        fn it_needs_rest_and_a_scan_that_hears_radios() {
            let (mut w, p, t) = stack();
            p.put(SEEN, "update_idx=4\n");
            p.put("SCAN", "OK\n");
            assert_eq!(state_at(&mut w, &p, &t, 0.0, "DISCONNECTED"), LinkState::Disconnected);
            assert_eq!(state_at(&mut w, &p, &t, 10.0, "DISCONNECTED"), LinkState::Disconnected);
            assert_eq!(state_at(&mut w, &p, &t, 12.0, "SCANNING"), LinkState::Disconnected);
            p.put(SEEN, "update_idx=5\n");
            assert_eq!(state_at(&mut w, &p, &t, 18.0, "DISCONNECTED"), LinkState::UserDisconnected);
            assert_eq!(state_at(&mut w, &p, &t, 60.0, "DISCONNECTED"), LinkState::UserDisconnected);
        }

        #[test]
        fn it_never_excuses_a_card_that_hears_nothing() {
            let (mut w, p, t) = stack();
            p.put(SEEN, "update_idx=4\n");
            p.put("SCAN", "OK\n");
            for i in 0..100 {
                let s = state_at(&mut w, &p, &t, f64::from(i) * 2.0, "DISCONNECTED");
                assert_eq!(s, LinkState::Disconnected);
            }
        }

        #[test]
        fn it_ignores_the_pauses_between_attempts() {
            let (mut w, p, t) = stack();
            for i in 0..60 {
                let s = if i % 3 == 0 { "DISCONNECTED" } else { "SCANNING" };
                assert_eq!(state_at(&mut w, &p, &t, f64::from(i) * 2.0, s), LinkState::Disconnected);
            }
            assert!(!p.asked().iter().any(|c| c == "SCAN"));
        }

        #[test]
        fn it_waits_for_a_slow_test_scan() {
            let (mut w, p, t) = stack();
            p.put(SEEN, "update_idx=4\n");
            p.put("SCAN", "OK\n");
            state_at(&mut w, &p, &t, 0.0, "DISCONNECTED");
            state_at(&mut w, &p, &t, 10.0, "DISCONNECTED");
            // Three bands with radar channels take a card longer than PROBE.
            for i in 6..11 {
                state_at(&mut w, &p, &t, f64::from(i) * 2.0, "SCANNING");
            }
            p.put(SEEN, "update_idx=5\n");
            assert_eq!(state_at(&mut w, &p, &t, 22.0, "DISCONNECTED"), LinkState::UserDisconnected);
        }

        #[test]
        fn it_takes_inactive_at_once() {
            let (mut w, p, t) = stack();
            assert_eq!(state_at(&mut w, &p, &t, 0.0, "INACTIVE"), LinkState::UserDisconnected);
        }
    }

    mod name_switch {
        use super::*;

        #[test]
        fn it_selects_then_allows_the_others_once_connected() {
            let (mut w, p, _) = stack();
            p.put("LIST_NETWORKS", LIST);
            p.put("SELECT_NETWORK 1", "OK\n");
            p.put("ENABLE_NETWORK 0", "OK\n");
            assert!(w.switch_network("lab-guest"));
            p.put("STATUS", "wpa_state=SCANNING\n");
            w.link();
            assert!(!p.asked().iter().any(|c| c.starts_with("ENABLE")));
            p.put("STATUS", "wpa_state=COMPLETED\nssid=lab-guest\nid=1\n");
            w.link();
            // Network 2 is switched off by the user in the fixture and stays off.
            let enabled: Vec<_> = p.asked().into_iter().filter(|c| c.starts_with("ENABLE")).collect();
            assert_eq!(enabled, ["ENABLE_NETWORK 0"]);
        }

        #[test]
        fn it_allows_the_others_when_the_switch_fails() {
            let (mut w, p, t) = stack();
            p.put("LIST_NETWORKS", LIST);
            p.put("SELECT_NETWORK 1", "OK\n");
            assert!(w.switch_network("lab-guest"));
            t.set(SWITCH_LIMIT);
            p.put("STATUS", "wpa_state=SCANNING\n");
            w.link();
            assert!(p.asked().contains(&"ENABLE_NETWORK 0".to_string()));
        }

        #[test]
        fn it_allows_the_others_when_dropped_halfway() {
            let (mut w, p, _) = stack();
            p.put("LIST_NETWORKS", LIST);
            p.put("SELECT_NETWORK 1", "OK\n");
            assert!(w.switch_network("lab-guest"));
            drop(w);
            assert!(p.asked().contains(&"ENABLE_NETWORK 0".to_string()));
        }

        #[test]
        fn it_refuses_an_unknown_name() {
            let (mut w, p, _) = stack();
            p.put("LIST_NETWORKS", LIST);
            assert!(!w.switch_network("nowhere"));
            assert!(!p.asked().iter().any(|c| c.starts_with("SELECT")));
        }
    }
}
