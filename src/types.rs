//! Shared value types: radios (access points), the current link, scan outcomes and the
//! capability report every Wi-Fi stack gives the engine.
//!
//! These types carry no behavior of their own; the engine (`crate::engine`) makes every
//! decision from them, and each platform backend (`crate::platform`) fills them in.

use std::fmt;

/// A radio's hardware address (BSSID), always stored lower-case as `aa:bb:cc:dd:ee:ff`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Bssid(String);

impl Bssid {
    /// Parses a BSSID from text such as `02:AB:00:00:00:01` or `02\:AB\:...` (nmcli escapes).
    ///
    /// Input: any string. Output: `Some(Bssid)` when it holds six hex octets, else `None`.
    pub fn parse(text: &str) -> Option<Bssid> {
        let clean: String = text.trim().replace('\\', "").to_ascii_lowercase();
        let parts: Vec<&str> = clean.split(':').collect();
        if parts.len() != 6 {
            return None;
        }
        if !parts.iter().all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit())) {
            return None;
        }
        Some(Bssid(clean))
    }

    /// Builds a BSSID from six raw octets (as D-Bus and the Windows API return them).
    ///
    /// Input: a byte slice. Output: `Some(Bssid)` when it is exactly six bytes long.
    pub fn from_bytes(bytes: &[u8]) -> Option<Bssid> {
        if bytes.len() != 6 {
            return None;
        }
        let text: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
        Some(Bssid(text.join(":")))
    }

    /// The BSSID as text (`aa:bb:cc:dd:ee:ff`).
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The six octets of the BSSID (for APIs that want raw bytes).
    pub fn octets(&self) -> [u8; 6] {
        let mut out = [0u8; 6];
        for (slot, part) in out.iter_mut().zip(self.0.split(':')) {
            *slot = u8::from_str_radix(part, 16).unwrap_or(0);
        }
        out
    }
}

impl fmt::Display for Bssid {
    /// Writes the lower-case colon form, the same text the original watcher logged.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One radio heard in a scan.
#[derive(Clone, Debug, PartialEq)]
pub struct Radio {
    /// Hardware address of the access point.
    pub bssid: Bssid,
    /// Network name it serves (may be empty for hidden networks).
    pub ssid: String,
    /// Center frequency in MHz (0 when the stack does not report it).
    pub freq: u32,
    /// Signal level in dBm.
    pub level: i32,
}

/// Connection state of the Wi-Fi interface, as far as the stack can tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkState {
    /// Associated and authenticated (wpa_supplicant `COMPLETED`).
    Connected,
    /// Not connected, and the stack is (or may be) trying to connect.
    Disconnected,
    /// Not connected because the user asked for it (only on stacks that can tell).
    UserDisconnected,
    /// The radio is switched off (rfkill, or the OS Wi-Fi switch).
    RadioOff,
    /// The Wi-Fi interface does not exist (right now).
    NoInterface,
}

/// The current link, as read from the stack.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    /// Connection state.
    pub state: LinkState,
    /// Network name in use, when connected and visible.
    pub ssid: Option<String>,
    /// Radio in use, when connected and visible.
    pub bssid: Option<Bssid>,
    /// Frequency of the radio in use, in MHz (0 when unknown).
    pub freq: u32,
    /// The stack's id for the saved network in use (wpa_supplicant network id, profile id).
    pub net_id: Option<String>,
}

impl Link {
    /// A link with only a state and nothing else known.
    pub fn bare(state: LinkState) -> Link {
        Link { state, ssid: None, bssid: None, freq: 0, net_id: None }
    }

    /// True when connected.
    pub fn connected(&self) -> bool {
        self.state == LinkState::Connected
    }
}

/// Outcome of asking the stack to scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScanOutcome {
    /// The scan was started (or ran).
    Started,
    /// The stack is busy or rate-limits scans; not a card fault.
    Busy,
    /// The card or stack refused the scan; the text says how.
    Refused(String),
}

/// What a Wi-Fi stack can do on this machine. The engine skips any step whose capability is
/// missing and logs once which features are off and why.
#[derive(Clone, Debug, PartialEq)]
pub struct Caps {
    /// A scan can be started and returns a count of radios (even when names are hidden).
    pub scan: bool,
    /// Scan results list each radio with its BSSID, name, frequency and level in dBm.
    pub list_radios: bool,
    /// The watcher can move the laptop to one chosen radio of the network in use.
    pub steer: bool,
    /// Seconds to wait for a move to a chosen radio to complete.
    pub steer_timeout: u32,
    /// The stack keeps a per-network list of radios to stay off (wpa_supplicant `bssid_ignore`).
    pub keep_off: bool,
    /// The radio in use and the network name are visible (no location redaction).
    pub bssid: bool,
    /// The stack reports when the user disconnected on purpose.
    pub user_disconnect: bool,
    /// The stack rejoins networks by itself, so the watcher's own reconnect is optional.
    pub self_joins: bool,
    /// Human-readable reasons for missing capabilities, for the "features off" log line.
    pub reasons: Vec<String>,
}

impl Caps {
    /// Every capability on (standalone wpa_supplicant).
    pub fn full() -> Caps {
        Caps {
            scan: true,
            list_radios: true,
            steer: true,
            steer_timeout: 10,
            keep_off: true,
            bssid: true,
            user_disconnect: true,
            self_joins: false,
            reasons: Vec::new(),
        }
    }

    /// Only watching, diagnosing, reconnecting and resetting (no radio identity at all).
    pub fn link_health(reason: &str) -> Caps {
        Caps {
            scan: true,
            list_radios: false,
            steer: false,
            steer_timeout: 0,
            keep_off: false,
            bssid: false,
            user_disconnect: false,
            self_joins: true,
            reasons: vec![reason.to_string()],
        }
    }

    /// True when the engine can choose between radios (rank, move, verify).
    pub fn can_choose(&self) -> bool {
        self.list_radios && self.steer && self.bssid
    }

    /// The "features off" sentence for the log, or `None` when everything is on.
    pub fn off_sentence(&self) -> Option<String> {
        let mut off: Vec<&str> = Vec::new();
        if !self.can_choose() {
            off.push("choosing a better radio and the speed check");
        }
        if !self.keep_off {
            off.push("the keep-off list");
        }
        if !self.bssid {
            off.push("the failed-radio record and name groups");
        } else if !self.list_radios {
            off.push("the stronger-name rule of name groups");
        }
        if !self.scan {
            off.push("scan-based card checks");
        }
        if off.is_empty() {
            return None;
        }
        let why =
            if self.reasons.is_empty() { String::new() } else { format!(" ({})", self.reasons.join("; ")) };
        Some(format!("features off on this machine: {}{why}", off.join(", ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod bssid {
        use super::*;

        #[test]
        fn it_parses_and_lowercases() {
            assert_eq!(Bssid::parse("02:AB:00:00:00:01").unwrap().as_str(), "02:ab:00:00:00:01");
        }

        #[test]
        fn it_unescapes_nmcli_colons() {
            assert_eq!(Bssid::parse(r"02\:00\:00\:00\:00\:01").unwrap().as_str(), "02:00:00:00:00:01");
        }

        #[test]
        fn it_rejects_garbage() {
            assert!(Bssid::parse("not-a-mac").is_none());
            assert!(Bssid::parse("02:00:00:00:00").is_none());
            assert!(Bssid::parse("zz:00:00:00:00:01").is_none());
        }

        #[test]
        fn it_round_trips_bytes() {
            let b = Bssid::from_bytes(&[0x02, 0, 0, 0, 0x01, 0xff]).unwrap();
            assert_eq!(b.as_str(), "02:00:00:00:01:ff");
            assert_eq!(b.octets(), [0x02, 0, 0, 0, 0x01, 0xff]);
        }
    }

    mod caps {
        use super::*;

        #[test]
        fn it_reports_nothing_off_when_full() {
            assert_eq!(Caps::full().off_sentence(), None);
        }

        #[test]
        fn it_names_what_link_health_turns_off() {
            let s = Caps::link_health("macOS hides radio names from services").off_sentence().unwrap();
            assert!(s.contains("choosing a better radio"));
            assert!(s.contains("failed-radio record"));
            assert!(s.contains("macOS hides"));
        }
    }
}
