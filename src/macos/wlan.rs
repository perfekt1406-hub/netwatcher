//! CoreWLAN on macOS: `Airport` (link, power and scans of one interface, shared with the card)
//! and the `Wifi` trait on top of it.
//!
//! Every CoreWLAN call runs inside an autorelease pool: the daemon has no run loop that would
//! drain one, so the objects Apple's code autoreleases would otherwise pile up for good.
//!
//! macOS gives a daemon no way to move to a chosen radio, so steering is always off. Names and
//! addresses are hidden from it too; if they ever appear, `caps` turns identity on.

use std::cell::Cell;
use std::ffi::CString;
use std::rc::Rc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use objc2::rc::{Retained, autoreleasepool};
use objc2_core_wlan::{CWChannel, CWChannelBand, CWInterface, CWNetwork, CWWiFiClient};
use objc2_foundation::{NSError, NSString};

use crate::macos_util::{Band, Rejoin, channel_mhz, rejoin_step, scan_error_is_harmless, visible};
use crate::platform::Wifi;
use crate::types::{Bssid, Caps, Link, LinkState, Radio, ScanOutcome};

/// How long the radio stays off when a reconnect needs a power cycle.
const RECONNECT_OFF: Duration = Duration::from_secs(2);
/// How long to wait for macOS to report the radio as on after switching it on.
const POWER_ON_LIMIT: Duration = Duration::from_secs(5);

/// One Wi-Fi interface as CoreWLAN sees it, with the power state the watcher owes it.
pub struct Airport {
    name: String,
    /// The watcher turned the radio off and has not yet seen it on again.
    power_owed: Cell<bool>,
    /// When a reconnect disassociated, while macOS has not rejoined yet.
    rejoin_since: Cell<Option<Instant>>,
}

impl Airport {
    /// Finds the interface. Input: a forced interface name, if any. Output: the access, or a
    /// sentence saying what is missing.
    pub fn open(forced: Option<&str>) -> Result<Airport, String> {
        let names = wifi_names();
        let name = match forced {
            Some(f) if names.iter().any(|n| n == f) => f.to_string(),
            Some(f) => return Err(format!("{f} is not a Wi-Fi interface of this Mac")),
            None => default_name()
                .or_else(|| names.first().cloned())
                .ok_or_else(|| "no Wi-Fi interface found".to_string())?,
        };
        Ok(Airport { name, power_owed: Cell::new(false), rejoin_since: Cell::new(None) })
    }

    /// The interface name (`en0`).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Output: true when the interface exists, whether the radio is on or off.
    pub fn present(&self) -> bool {
        let Ok(name) = CString::new(self.name.as_str()) else { return false };
        // SAFETY: if_nametoindex reads a NUL-terminated string; it returns 0 for unknown names.
        unsafe { libc::if_nametoindex(name.as_ptr()) != 0 }
    }

    /// Output: true when the user switched the Wi-Fi off, false while the watcher holds it off
    /// or when the interface is gone.
    pub fn switched_off(&self) -> bool {
        !self.power_owed.get() && self.present() && self.power() == Some(false)
    }

    /// Turns the radio off, waits, and turns it on. Leaves a radio alone that is already
    /// switched off.
    ///
    /// Input: how long it stays off. Output: the steps, one per line.
    pub fn power_cycle(&self, off_for: Duration) -> String {
        self.rejoin_since.set(None);
        if self.switched_off() {
            return "the Wi-Fi is switched off: left alone".to_string();
        }
        // Owed from before the call: a failed call may still have turned the radio off.
        self.power_owed.set(true);
        let off = match self.set_power(false) {
            Ok(()) => {
                sleep(off_for);
                format!("Wi-Fi power off for {} s", off_for.as_secs())
            }
            Err(e) => format!("Wi-Fi power off failed: {e}"),
        };
        match self.restore_power() {
            Ok(()) => format!("{off}\nWi-Fi power on"),
            Err(e) => format!("{off}\nWi-Fi power on failed: {e}"),
        }
    }

    /// Turns the radio on and waits until macOS reports it on.
    ///
    /// Output: success, or the reason. After a failure the power stays owed, and the next look
    /// at the link tries again.
    pub fn restore_power(&self) -> Result<(), String> {
        self.power_owed.set(true);
        self.set_power(true)?;
        let start = Instant::now();
        while self.power() != Some(true) {
            if start.elapsed() >= POWER_ON_LIMIT {
                return Err(format!("still off after {} s", POWER_ON_LIMIT.as_secs()));
            }
            sleep(Duration::from_millis(200));
        }
        self.power_owed.set(false);
        Ok(())
    }

    /// Output: the radio's power, or `None` when CoreWLAN does not know the interface.
    fn power(&self) -> Option<bool> {
        // SAFETY: powerOn only reads a property of a live interface object.
        self.with(|i| unsafe { i.powerOn() })
    }

    /// Switches the radio. Input: on or off. Output: success, or the reason.
    fn set_power(&self, on: bool) -> Result<(), String> {
        // SAFETY: setPower:error: takes a plain bool; objc2 turns its NSError into the Err.
        self.with(|i| unsafe { i.setPower_error(on) }.map_err(|e| error_text(&e)))
            .unwrap_or_else(|| Err(format!("{} is gone", self.name)))
    }

    /// Drops the connection and starts the wait for macOS to rejoin.
    fn disassociate(&self) {
        // SAFETY: disassociate takes no arguments and reports nothing.
        if self.with(|i| unsafe { i.disassociate() }).is_some() {
            self.rejoin_since.set(Some(Instant::now()));
        }
    }

    /// Reads the link, after finishing what the watcher left pending: power owed after a
    /// failed switch-on, or a rejoin that took too long. Output: the link.
    fn link(&self) -> Link {
        if !self.present() {
            return Link::bare(LinkState::NoInterface);
        }
        if self.power_owed.get() && self.restore_power().is_err() {
            return Link::bare(LinkState::Disconnected);
        }
        let link = self.read_link();
        let Some(since) = self.rejoin_since.get() else { return link };
        match rejoin_step(link.connected(), link.state != LinkState::RadioOff, since.elapsed()) {
            Rejoin::Wait => link,
            Rejoin::Done => {
                self.rejoin_since.set(None);
                link
            }
            Rejoin::PowerCycle => {
                self.power_cycle(RECONNECT_OFF);
                self.read_link()
            }
        }
    }

    /// Reads the link as CoreWLAN reports it. Connected means a channel and a signal, because
    /// the name may be hidden. Output: the link.
    fn read_link(&self) -> Link {
        let link = self.with(|i| {
            // SAFETY: these calls only read properties of a live interface object.
            let (on, rssi, channel, ssid, bssid) =
                unsafe { (i.powerOn(), i.rssiValue(), i.wlanChannel(), i.ssid(), i.bssid()) };
            if !on {
                return Link::bare(LinkState::RadioOff);
            }
            let Some(channel) = channel.filter(|_| rssi != 0) else {
                return Link::bare(LinkState::Disconnected);
            };
            Link {
                state: LinkState::Connected,
                ssid: visible_text(ssid),
                bssid: visible_text(bssid).and_then(|b| Bssid::parse(&b)),
                freq: frequency(&channel),
                net_id: None,
            }
        });
        match link {
            // Off, but by the watcher's own power cycle: not the user's switch.
            Some(l) if l.state == LinkState::RadioOff && self.power_owed.get() => {
                Link::bare(LinkState::Disconnected)
            }
            Some(l) => l,
            None => Link::bare(LinkState::NoInterface),
        }
    }

    /// Output: the signal in dBm, or `None` when not connected (CoreWLAN then gives 0).
    fn signal(&self) -> Option<i32> {
        // SAFETY: rssiValue only reads a property of a live interface object.
        let rssi = self.with(|i| unsafe { i.rssiValue() })?;
        i32::try_from(rssi).ok().filter(|r| *r != 0)
    }

    /// Scans all channels; blocks for the few seconds this takes.
    ///
    /// Output: how many radios were heard and those that are not hidden, or how it failed.
    fn scan(&self) -> Result<(usize, Vec<Radio>), ScanOutcome> {
        self.with(|i| {
            // SAFETY: a nil name asks for every network; objc2 turns the NSError into the Err.
            let found = unsafe { i.scanForNetworksWithName_error(None) }.map_err(|e| scan_failure(&e))?;
            let radios = found.to_vec().iter().filter_map(|n| radio(n)).collect();
            Ok((found.len(), radios))
        })
        .unwrap_or_else(|| Err(ScanOutcome::Refused(format!("{} is gone", self.name))))
    }

    /// Runs `f` on the CoreWLAN interface inside an autorelease pool. The interface is looked up
    /// each time, so one that went away and came back is found again.
    ///
    /// Input: what to do with it. Output: the result, or `None` when it does not exist.
    fn with<T>(&self, f: impl FnOnce(&CWInterface) -> T) -> Option<T> {
        autoreleasepool(|_| {
            let name = NSString::from_str(&self.name);
            // SAFETY: the shared client is a process-wide singleton, and the name is a live
            // NSString; the method returns a retained interface or nil.
            let interface = unsafe { CWWiFiClient::sharedWiFiClient().interfaceWithName(Some(&name)) }?;
            Some(f(&interface))
        })
    }
}

impl Drop for Airport {
    /// Never leaves the Wi-Fi off when the watcher stops while it still owes the power, or while
    /// macOS has not rejoined after a disassociate: nobody would power-cycle the radio later.
    fn drop(&mut self) {
        if self.rejoin_since.get().is_some() && self.read_link().state == LinkState::Disconnected {
            self.power_cycle(RECONNECT_OFF);
        }
        if !self.power_owed.get() {
            return;
        }
        if let Err(e) = self.restore_power() {
            eprintln!("could not turn the Wi-Fi back on: {e}");
        }
    }
}

/// Output: the names of all Wi-Fi interfaces of this Mac.
fn wifi_names() -> Vec<String> {
    autoreleasepool(|_| {
        // SAFETY: interfaceNames only reads from the shared client and returns an array or nil.
        let names = unsafe { CWWiFiClient::sharedWiFiClient().interfaceNames() };
        names.map(|a| a.to_vec().iter().map(|n| n.to_string()).collect()).unwrap_or_default()
    })
}

/// Output: the name of the Mac's default Wi-Fi interface, when it has one.
fn default_name() -> Option<String> {
    autoreleasepool(|_| {
        // SAFETY: both calls only read; each returns a retained object or nil.
        unsafe { CWWiFiClient::sharedWiFiClient().interface()?.interfaceName() }.map(|n| n.to_string())
    })
}

/// Input: a name or address from CoreWLAN. Output: its text, or `None` when macOS hides it.
fn visible_text(text: Option<Retained<NSString>>) -> Option<String> {
    visible(text.map(|t| t.to_string()))
}

/// Input: a CoreWLAN channel. Output: its center frequency in MHz (0 when unknown).
fn frequency(channel: &CWChannel) -> u32 {
    // SAFETY: both calls only read properties of a live channel object.
    let (number, band) = unsafe { (channel.channelNumber(), channel.channelBand()) };
    let band = match band {
        CWChannelBand::Band2GHz => Band::Ghz2,
        CWChannelBand::Band5GHz => Band::Ghz5,
        CWChannelBand::Band6GHz => Band::Ghz6,
        _ => return 0,
    };
    channel_mhz(band, number as i64)
}

/// Input: one scan result. Output: the radio, or `None` when macOS hides its address.
fn radio(network: &CWNetwork) -> Option<Radio> {
    // SAFETY: these calls only read properties of a live network object.
    let (bssid, ssid, channel, rssi) =
        unsafe { (network.bssid(), network.ssid(), network.wlanChannel(), network.rssiValue()) };
    Some(Radio {
        bssid: Bssid::parse(&visible_text(bssid)?)?,
        ssid: visible_text(ssid).unwrap_or_default(),
        freq: channel.map(|c| frequency(&c)).unwrap_or(0),
        level: i32::try_from(rssi).ok()?,
    })
}

/// Input: the error of a failed scan. Output: busy, or refused with the reason.
fn scan_failure(error: &NSError) -> ScanOutcome {
    if scan_error_is_harmless(&error.domain().to_string(), error.code() as i64) {
        return ScanOutcome::Busy;
    }
    ScanOutcome::Refused(error_text(error))
}

/// Input: an Apple error. Output: its description with domain and code, for the log.
fn error_text(error: &NSError) -> String {
    format!("{} ({} {})", error.localizedDescription(), error.domain(), error.code())
}

/// Radio control through CoreWLAN.
pub struct MacWifi {
    airport: Rc<Airport>,
    /// Names and addresses were visible the last time the Mac was connected.
    identity: bool,
    /// Number of scans that ran, the marker for `heard_since`.
    scans: u64,
    /// How many radios the last scan heard, hidden ones included.
    heard: usize,
    /// The radios of the last scan that are not hidden.
    radios: Vec<Radio>,
}

impl MacWifi {
    /// Creates the radio control. Input: the CoreWLAN access shared with the card.
    pub fn new(airport: Rc<Airport>) -> MacWifi {
        MacWifi { airport, identity: false, scans: 0, heard: 0, radios: Vec::new() }
    }
}

impl Wifi for MacWifi {
    /// Output: the name of the stack.
    fn name(&self) -> String {
        "macOS CoreWLAN".to_string()
    }

    /// Output: link health only while macOS hides names and addresses; with them visible, also
    /// identity and radio lists. While not connected the last answer stands.
    fn caps(&mut self) -> Caps {
        let link = self.airport.read_link();
        if link.connected() {
            self.identity = link.ssid.is_some() && link.bssid.is_some();
        }
        if !self.identity {
            return Caps::link_health("macOS hides network names and radio addresses from services");
        }
        Caps {
            list_radios: true,
            bssid: true,
            ..Caps::link_health("macOS cannot be told which radio to use")
        }
    }

    /// Output: the current link. May take about 2 s longer when a reconnect has to power-cycle.
    fn link(&mut self) -> Link {
        self.airport.link()
    }

    /// Output: the signal in dBm, when connected.
    fn signal(&mut self) -> Option<i32> {
        self.airport.signal()
    }

    /// Scans and keeps the result. Output: `Started` once the scan is done.
    fn scan(&mut self) -> ScanOutcome {
        match self.airport.scan() {
            Ok((heard, radios)) => {
                self.scans += 1;
                self.heard = heard;
                self.radios = radios;
                ScanOutcome::Started
            }
            Err(outcome) => outcome,
        }
    }

    /// Output: the radios of the last scan (none while macOS hides their addresses).
    fn radios(&mut self) -> Vec<Radio> {
        self.radios.clone()
    }

    /// Output: the number of scans so far.
    fn scan_mark(&mut self) -> u64 {
        self.scans
    }

    /// Input: a marker from `scan_mark`. Output: radios heard by the last scan after it, hidden
    /// ones included.
    fn heard_since(&mut self, mark: u64) -> usize {
        if self.scans > mark { self.heard } else { 0 }
    }

    /// Output: always false, macOS cannot be told which radio to use.
    fn roam(&mut self, _bssid: &Bssid) -> bool {
        false
    }

    /// Output: always empty, macOS has no saved-network ids.
    fn networks_named(&mut self, _ssid: &str) -> Vec<String> {
        Vec::new()
    }

    /// Output: always empty, macOS has no keep-off list.
    fn keep_off(&mut self, _id: &str) -> Vec<Bssid> {
        Vec::new()
    }

    /// Output: always false, macOS has no keep-off list.
    fn set_keep_off(&mut self, _id: &str, _list: &[Bssid]) -> bool {
        false
    }

    /// Disassociates and lets macOS rejoin. If it is not back within 20 s, a later `link` call
    /// power-cycles the radio. Does nothing while the user has the Wi-Fi switched off.
    fn reconnect(&mut self) {
        if self.airport.switched_off() {
            return;
        }
        self.airport.disassociate();
    }

    /// Output: true when CoreWLAN lists a Wi-Fi interface.
    fn daemon_alive(&mut self) -> bool {
        !wifi_names().is_empty()
    }

    /// Output: who rejoins networks on this OS.
    fn daemon_name(&self) -> String {
        "macOS".to_string()
    }

    /// Output: always false, a saved password is out of a daemon's reach.
    fn switch_network(&mut self, _ssid: &str) -> bool {
        false
    }

    /// Output: always empty (unknown), which skips the saved-network check of name groups.
    fn saved_names(&mut self) -> Vec<String> {
        Vec::new()
    }
}
