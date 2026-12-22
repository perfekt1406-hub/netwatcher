//! `Wifi` on Windows through Native Wifi (the WLAN AutoConfig service).
//!
//! `Client` wraps the raw calls: it owns the handle, reopens it when the service restarted, and
//! turns every answer into owned values, so each WLAN buffer is freed once by its guard.
//! `WindowsWifi` implements the trait on top of it.
//!
//! What Windows allows shapes the rest:
//! - One radio can be asked for only at connect time (`WlanConnect` with a one-entry BSSID list),
//!   and there is no list of radios to stay off.
//! - Without location consent (Windows 11 24H2 on), radio lists, scans and the current connection
//!   are refused with "access denied". The link state then comes from the interface's operational
//!   status, and only `caps()` asks again, because each refused call can alert the user.

use std::ffi::c_void;
use std::sync::OnceLock;
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::NetworkManagement::Ndis::{
    IfOperStatusNotPresent, IfOperStatusUp, NDIS_OBJECT_HEADER, NDIS_OBJECT_TYPE_DEFAULT,
};
use windows::Win32::NetworkManagement::WiFi::{
    DOT11_BSSID_LIST, DOT11_BSSID_LIST_REVISION_1, DOT11_SSID, WLAN_API_VERSION_2_0, WLAN_BSS_ENTRY,
    WLAN_BSS_LIST, WLAN_CONNECTION_ATTRIBUTES, WLAN_CONNECTION_PARAMETERS, WLAN_INTERFACE_INFO,
    WLAN_INTERFACE_INFO_LIST, WLAN_INTF_OPCODE, WLAN_PROFILE_INFO, WLAN_PROFILE_INFO_LIST, WLAN_RADIO_STATE,
    WlanCloseHandle, WlanConnect, WlanDisconnect, WlanEnumInterfaces, WlanFreeMemory, WlanGetNetworkBssList,
    WlanGetProfileList, WlanOpenHandle, WlanQueryInterface, WlanScan, dot11_BSS_type_any,
    dot11_BSS_type_infrastructure, dot11_radio_state_off, wlan_connection_mode_profile,
    wlan_interface_state_connected, wlan_intf_opcode_current_connection, wlan_intf_opcode_radio_state,
    wlan_intf_opcode_rssi,
};
use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::core::{GUID, PCWSTR, w};

use super::{Iface, LeftOff, adapter_disabled, copy_entries, net};
use crate::command;
use crate::platform::Wifi;
use crate::types::{Bssid, Caps, Link, LinkState, Radio, ScanOutcome};
use crate::windows_util::{
    ACCESS_DENIED, JOIN_WAIT, Join, filetime, handle_is_stale, heard_count, join_step, khz_to_mhz,
    next_pause, quality_to_dbm, scan_outcome, ssid_text, wide_text, wide_z,
};

/// Win32 `ERROR_INVALID_DATA`: used when a call succeeds but its answer is too short.
const INVALID_DATA: u32 = 13;
/// Win32 `ERROR_MOD_NOT_FOUND`: this Windows has no Wi-Fi support installed.
const NO_WLAN_DLL: u32 = 126;
/// Seconds a move to a chosen radio may take: Windows disconnects and connects again.
const STEER_TIMEOUT: u32 = 30;
/// How often a refused connect is tried after a disconnect.
const CONNECT_TRIES: u32 = 3;
/// The log's reason for link-health mode.
const NO_LOCATION: &str = "Windows refuses Wi-Fi details without location access: allow it in Settings > \
                           Privacy & security > Location";
/// The log's reason for the missing keep-off list.
const NO_KEEP_OFF: &str = "Windows has no list of radios to stay off";

/// The system's text for a Win32 error code.
pub(super) fn error_text(code: u32) -> String {
    std::io::Error::from_raw_os_error(code as i32).to_string()
}

/// Turns a Win32 return code into a `Result`.
fn check(code: u32) -> Result<(), u32> {
    if code == 0 { Ok(()) } else { Err(code) }
}

/// Loads the Wi-Fi DLL from the system folder. Output: false when Windows lacks it.
///
/// The DLL is delay-loaded (`.cargo/config.toml`). Calling into it while it is missing would end
/// the process, and the delay loader alone would look in the program's own folder first.
fn wlan_dll_loaded() -> bool {
    static LOADED: OnceLock<bool> = OnceLock::new();
    *LOADED.get_or_init(|| {
        // SAFETY: the name is a NUL-terminated literal; the DLL stays loaded for good.
        unsafe { LoadLibraryExW(w!("wlanapi.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.is_ok()
    })
}

/// An open WLAN handle, closed once when dropped.
struct WlanHandle(HANDLE);

impl Drop for WlanHandle {
    /// Closes the handle; an error only means that the service is already gone.
    fn drop(&mut self) {
        // SAFETY: the handle came from WlanOpenHandle and is closed only here.
        let _ = unsafe { WlanCloseHandle(self.0, None) };
    }
}

/// A buffer allocated by the WLAN service, freed once when dropped.
struct WlanBuffer<T>(*mut T);

impl<T> Drop for WlanBuffer<T> {
    /// Gives the buffer back.
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from a WLAN call and is freed only here.
            unsafe { WlanFreeMemory(self.0.cast()) };
        }
    }
}

/// Safe access to the WLAN calls used here. Errors are Win32 codes.
pub(super) struct Client {
    handle: Option<WlanHandle>,
}

impl Client {
    /// A client that opens its handle at the first call.
    pub(super) fn new() -> Client {
        Client { handle: None }
    }

    /// The open handle, opening it when needed.
    fn handle(&mut self) -> Result<HANDLE, u32> {
        if let Some(handle) = &self.handle {
            return Ok(handle.0);
        }
        if !wlan_dll_loaded() {
            return Err(NO_WLAN_DLL);
        }
        let (mut version, mut raw) = (0u32, HANDLE::default());
        // SAFETY: both out pointers refer to live local values.
        check(unsafe { WlanOpenHandle(WLAN_API_VERSION_2_0, None, &mut version, &mut raw) })?;
        self.handle = Some(WlanHandle(raw));
        Ok(raw)
    }

    /// Runs one call, once more on a new handle when the old one no longer reaches the service.
    ///
    /// Input: the call, given a handle. Output: its result.
    fn call<T>(&mut self, request: impl Fn(HANDLE) -> Result<T, u32>) -> Result<T, u32> {
        match request(self.handle()?) {
            Err(code) if handle_is_stale(code) => {
                self.handle = None;
                request(self.handle()?)
            }
            result => result,
        }
    }

    /// The Wi-Fi interfaces the service manages.
    pub(super) fn interfaces(&mut self) -> Result<Vec<WLAN_INTERFACE_INFO>, u32> {
        self.call(|handle| {
            let mut list = WlanBuffer::<WLAN_INTERFACE_INFO_LIST>(std::ptr::null_mut());
            // SAFETY: the call stores a newly allocated list in the pointer it is given.
            check(unsafe { WlanEnumInterfaces(handle, None, &mut list.0) })?;
            if list.0.is_null() {
                return Err(INVALID_DATA);
            }
            // SAFETY: on success dwNumberOfItems entries follow the header.
            Ok(unsafe {
                copy_entries((&raw const (*list.0).InterfaceInfo).cast(), (*list.0).dwNumberOfItems)
            })
        })
    }

    /// Reads one interface property of type `T`.
    ///
    /// Inputs: interface, property code, and the bytes that must be present. Output: the value,
    /// zero-filled past the bytes Windows returned.
    ///
    /// # Safety
    /// `T` must be the plain C struct documented for `opcode`, valid when zero-filled.
    unsafe fn query<T: Copy>(
        &mut self,
        guid: &GUID,
        opcode: WLAN_INTF_OPCODE,
        needed: usize,
    ) -> Result<T, u32> {
        self.call(|handle| {
            let mut size = 0u32;
            let mut data = WlanBuffer::<c_void>(std::ptr::null_mut());
            // SAFETY: the call stores a newly allocated value and its size in our locals.
            check(unsafe { WlanQueryInterface(handle, guid, opcode, None, &mut size, &mut data.0, None) })?;
            if data.0.is_null() || (size as usize) < needed {
                return Err(INVALID_DATA);
            }
            let mut value = std::mem::MaybeUninit::<T>::zeroed();
            let len = (size as usize).min(size_of::<T>());
            // SAFETY: `len` fits both buffers; the caller vouches that T is valid zero-filled.
            unsafe {
                std::ptr::copy_nonoverlapping(data.0.cast::<u8>(), value.as_mut_ptr().cast::<u8>(), len);
                Ok(value.assume_init())
            }
        })
    }

    /// The current connection. Windows answers "invalid state" when there is none.
    fn connection(&mut self, guid: &GUID) -> Result<WLAN_CONNECTION_ATTRIBUTES, u32> {
        let needed = size_of::<WLAN_CONNECTION_ATTRIBUTES>();
        // SAFETY: WLAN_CONNECTION_ATTRIBUTES is the plain struct of this property.
        unsafe { self.query(guid, wlan_intf_opcode_current_connection, needed) }
    }

    /// Signal of the current connection in dBm, when the driver gives a sensible one.
    fn rssi(&mut self, guid: &GUID) -> Option<i32> {
        // SAFETY: this property is a LONG.
        let value: Result<i32, u32> = unsafe { self.query(guid, wlan_intf_opcode_rssi, size_of::<i32>()) };
        value.ok().filter(|dbm| (-120..0).contains(dbm))
    }

    /// True when every radio of the interface is switched off, by software or a hardware switch.
    pub(super) fn radio_off(&mut self, guid: &GUID) -> bool {
        // SAFETY: WLAN_RADIO_STATE is the plain struct of this property.
        let state: Result<WLAN_RADIO_STATE, u32> =
            unsafe { self.query(guid, wlan_intf_opcode_radio_state, size_of::<u32>()) };
        let Ok(state) = state else { return false };
        let count = (state.dwNumberOfPhys as usize).min(state.PhyRadioState.len());
        count > 0
            && state.PhyRadioState[..count].iter().all(|phy| {
                phy.dot11SoftwareRadioState == dot11_radio_state_off
                    || phy.dot11HardwareRadioState == dot11_radio_state_off
            })
    }

    /// Every radio Windows remembers from recent scans.
    fn bss_list(&mut self, guid: &GUID) -> Result<Vec<WLAN_BSS_ENTRY>, u32> {
        self.call(|handle| {
            let mut list = WlanBuffer::<WLAN_BSS_LIST>(std::ptr::null_mut());
            // No name given: every network, so the type and security arguments do not matter.
            // SAFETY: the call stores a newly allocated list in the pointer it is given.
            check(unsafe {
                WlanGetNetworkBssList(handle, guid, None, dot11_BSS_type_any, false, None, &mut list.0)
            })?;
            if list.0.is_null() {
                return Err(INVALID_DATA);
            }
            // SAFETY: on success dwNumberOfItems entries follow the header.
            Ok(unsafe {
                copy_entries((&raw const (*list.0).wlanBssEntries).cast(), (*list.0).dwNumberOfItems)
            })
        })
    }

    /// Names of the saved networks (profiles) of an interface, in Windows' order of preference.
    fn profiles(&mut self, guid: &GUID) -> Result<Vec<String>, u32> {
        self.call(|handle| {
            let mut list = WlanBuffer::<WLAN_PROFILE_INFO_LIST>(std::ptr::null_mut());
            // SAFETY: the call stores a newly allocated list in the pointer it is given.
            check(unsafe { WlanGetProfileList(handle, guid, None, &mut list.0) })?;
            if list.0.is_null() {
                return Err(INVALID_DATA);
            }
            // SAFETY: on success dwNumberOfItems entries follow the header.
            let entries: Vec<WLAN_PROFILE_INFO> =
                unsafe { copy_entries((&raw const (*list.0).ProfileInfo).cast(), (*list.0).dwNumberOfItems) };
            Ok(entries.iter().map(|p| wide_text(&p.strProfileName)).collect())
        })
    }

    /// Starts a scan of all channels; the service runs it in the background.
    fn scan(&mut self, guid: &GUID) -> Result<(), u32> {
        // SAFETY: the GUID is live; no name or extra data is passed.
        self.call(|handle| check(unsafe { WlanScan(handle, guid, None, None, None) }))
    }

    /// Drops the current connection.
    fn disconnect(&mut self, guid: &GUID) -> Result<(), u32> {
        // SAFETY: the GUID is live.
        self.call(|handle| check(unsafe { WlanDisconnect(handle, guid, None) }))
    }

    /// Asks for a connection with a saved profile.
    ///
    /// Inputs: interface, profile name, and optionally the one radio to use with the network
    /// name it serves. Output: request accepted (the connection itself completes later).
    fn connect(
        &mut self,
        guid: &GUID,
        profile: &str,
        target: Option<(&Bssid, DOT11_SSID)>,
    ) -> Result<(), u32> {
        let profile = wide_z(profile);
        let mut ssid = target.map(|(_, ssid)| ssid);
        let mut radios = target.map(|(bssid, _)| one_radio(bssid));
        let params = WLAN_CONNECTION_PARAMETERS {
            wlanConnectionMode: wlan_connection_mode_profile,
            strProfile: PCWSTR(profile.as_ptr()),
            pDot11Ssid: ssid.as_mut().map_or(std::ptr::null_mut(), |s| s),
            pDesiredBssidList: radios.as_mut().map_or(std::ptr::null_mut(), |r| r),
            dot11BssType: dot11_BSS_type_infrastructure,
            dwFlags: 0,
        };
        // SAFETY: everything `params` points to lives until the end of this function, and the
        // service copies it before the call returns.
        self.call(|handle| check(unsafe { WlanConnect(handle, guid, &params, None) }))
    }
}

/// A desired-radio list with one entry.
fn one_radio(bssid: &Bssid) -> DOT11_BSSID_LIST {
    DOT11_BSSID_LIST {
        Header: NDIS_OBJECT_HEADER {
            Type: NDIS_OBJECT_TYPE_DEFAULT as u8,
            Revision: DOT11_BSSID_LIST_REVISION_1 as u8,
            Size: size_of::<DOT11_BSSID_LIST>() as u16,
        },
        uNumOfEntries: 1,
        uTotalNumOfEntries: 1,
        BSSIDs: bssid.octets(),
    }
}

/// A radio as the engine knows it. Input: a BSS entry. Output: `None` for a malformed address.
fn radio_of(entry: &WLAN_BSS_ENTRY) -> Option<Radio> {
    Some(Radio {
        bssid: Bssid::from_bytes(&entry.dot11Bssid)?,
        ssid: ssid_text(&entry.dot11Ssid.ucSSID, entry.dot11Ssid.uSSIDLength),
        freq: khz_to_mhz(entry.ulChCenterFrequency),
        level: entry.lRssi,
    })
}

/// The connection last seen: what a move or a reconnect goes back to.
struct Joined {
    /// Profile name.
    profile: String,
    /// Network name as raw bytes, which need not be text.
    ssid: DOT11_SSID,
}

/// A connection the watcher asked for and has not seen come up yet. Windows only starts it, and
/// after a `WlanDisconnect` it may not join any network by itself, so a request that fails has to
/// be repeated.
struct Asked {
    /// Profile name.
    profile: String,
    /// When it was last asked for.
    at: Instant,
    /// How long to wait before asking again.
    pause: Duration,
}

/// Radio control through the WLAN AutoConfig service.
pub(super) struct WindowsWifi {
    iface: Iface,
    client: Client,
    /// True while Windows refuses Wi-Fi details; set by any refused call, cleared by `caps`.
    denied: bool,
    joined: Option<Joined>,
    /// Frequency of the radio last in use, so `link` need not read the radio list every time.
    freq: Option<(Bssid, u32)>,
    asked: Option<Asked>,
    left_off: LeftOff,
}

impl WindowsWifi {
    /// Builds the stack for `iface` on an existing client. `left_off` is shared with the card.
    pub(super) fn new(iface: Iface, client: Client, left_off: LeftOff) -> WindowsWifi {
        WindowsWifi { iface, client, denied: false, joined: None, freq: None, asked: None, left_off }
    }

    /// Remembers that a connection with `profile` was asked for just now.
    fn note_asked(&mut self, profile: &str) {
        self.asked = Some(Asked { profile: profile.to_string(), at: Instant::now(), pause: JOIN_WAIT });
    }

    /// Repeats a requested connection that did not come up. Input: the link state just read.
    fn follow_up(&mut self, state: LinkState) {
        let Some(asked) = &mut self.asked else { return };
        // join_step: decides from the state and the time since the last request.
        match join_step(state, asked.at.elapsed(), asked.pause) {
            Join::Wait => {}
            Join::Done => self.asked = None,
            Join::Again => {
                (asked.at, asked.pause) = (Instant::now(), next_pause(asked.pause));
                if let Err(code) = self.client.connect(&self.iface.guid, &asked.profile, None) {
                    eprintln!("netwatcher: reconnecting to '{}': {}", asked.profile, error_text(code));
                }
            }
        }
    }

    /// The link as Windows reports it; from the interface status alone when it gives no details.
    fn read_link(&mut self) -> Link {
        match self.connection() {
            Ok(attrs) if attrs.isState == wlan_interface_state_connected => self.link_of(&attrs),
            Ok(_) => Link::bare(LinkState::Disconnected),
            Err(_) => {
                let link = self.link_from_status();
                // With consent, "up" without a connection is a moment of change, not a link.
                if link.connected() && !self.denied && self.daemon_alive() {
                    return Link::bare(LinkState::Disconnected);
                }
                link
            }
        }
    }

    /// Notes a refusal for lack of location consent. Names seen before it are dropped, because
    /// they can no longer be kept up to date.
    fn note<T>(&mut self, result: Result<T, u32>) -> Result<T, u32> {
        if matches!(result, Err(ACCESS_DENIED)) {
            self.denied = true;
            self.joined = None;
            self.freq = None;
        }
        result
    }

    /// The radio list, or an error without asking while consent is missing.
    fn bss_list(&mut self) -> Result<Vec<WLAN_BSS_ENTRY>, u32> {
        if self.denied {
            return Err(ACCESS_DENIED);
        }
        let list = self.client.bss_list(&self.iface.guid);
        self.note(list)
    }

    /// The current connection, or an error without asking while consent is missing.
    fn connection(&mut self) -> Result<WLAN_CONNECTION_ATTRIBUTES, u32> {
        if self.denied {
            return Err(ACCESS_DENIED);
        }
        let connection = self.client.connection(&self.iface.guid);
        self.note(connection)
    }

    /// The full link of a connected interface; remembers it for later moves.
    fn link_of(&mut self, attrs: &WLAN_CONNECTION_ATTRIBUTES) -> Link {
        let assoc = &attrs.wlanAssociationAttributes;
        let profile = wide_text(&attrs.strProfileName);
        let bssid = Bssid::from_bytes(&assoc.dot11Bssid);
        let net_id = (!profile.is_empty()).then(|| profile.clone());
        self.joined = net_id.is_some().then_some(Joined { profile, ssid: assoc.dot11Ssid });
        Link {
            state: LinkState::Connected,
            ssid: Some(ssid_text(&assoc.dot11Ssid.ucSSID, assoc.dot11Ssid.uSSIDLength)),
            freq: bssid.as_ref().map_or(0, |b| self.freq_of(b)),
            bssid,
            net_id,
        }
    }

    /// Frequency of radio `bssid` in MHz, 0 when the radio list does not have it.
    fn freq_of(&mut self, bssid: &Bssid) -> u32 {
        if let Some((known, freq)) = &self.freq
            && known == bssid
        {
            return *freq;
        }
        let found = self.radios().into_iter().find(|r| r.bssid == *bssid).map(|r| r.freq);
        let Some(freq) = found else { return 0 };
        self.freq = Some((bssid.clone(), freq));
        freq
    }

    /// The link state from the interface alone, without any name.
    fn link_from_status(&mut self) -> Link {
        // net::interface_row: the interface's current IP Helper row.
        let status = net::interface_row(self.iface.luid).map(|row| row.OperStatus);
        if status == Some(IfOperStatusUp) {
            return Link::bare(LinkState::Connected);
        }
        // Before "gone": a disabled adapter can look like a missing one.
        if adapter_disabled(&self.iface) {
            return Link::bare(LinkState::RadioOff);
        }
        if status.is_none_or(|s| s == IfOperStatusNotPresent) {
            return Link::bare(LinkState::NoInterface);
        }
        if self.client.radio_off(&self.iface.guid) {
            return Link::bare(LinkState::RadioOff);
        }
        Link::bare(LinkState::Disconnected)
    }

    /// The profile a reconnect should use: the connection last seen or, without consent, the
    /// saved network with the name Windows shows for this connection.
    fn profile_to_rejoin(&mut self) -> Option<String> {
        if let Some(joined) = &self.joined {
            return Some(joined.profile.clone());
        }
        if !self.denied {
            return None;
        }
        let shown = self.connection_name()?;
        self.saved_names().into_iter().find(|name| *name == shown)
    }

    /// The name Windows shows for the network on this interface. It is not location-restricted
    /// as far as documented, and only used when it equals a saved network's name.
    fn connection_name(&self) -> Option<String> {
        let index = net::interface_row(self.iface.luid)?.InterfaceIndex;
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        let shell = format!("{root}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe");
        let script = format!("(Get-NetConnectionProfile -InterfaceIndex {index}).Name");
        // command::run_words: runs without a shell of ours; the script holds only a number.
        let words = [&*shell, "-NoProfile", "-NonInteractive", "-Command", &script];
        let out = command::run_words(&words, Duration::from_secs(15));
        let name = out.stdout.trim();
        (out.ok && !name.is_empty()).then(|| name.to_string())
    }
}

impl Wifi for WindowsWifi {
    /// The stack and how it is reached.
    fn name(&self) -> String {
        "Windows Native Wifi (WLAN AutoConfig)".to_string()
    }

    /// Asks Windows again whether Wi-Fi details may be read, and reports accordingly.
    fn caps(&mut self) -> Caps {
        self.denied = false;
        // A refusal of either call sets `denied`; other errors say nothing about consent.
        let refused = self.bss_list().is_err_and(|code| code == ACCESS_DENIED)
            || self.connection().is_err_and(|code| code == ACCESS_DENIED);
        if refused {
            // Scans are refused as well, so they must not count as a sign of a faulty card.
            return Caps { scan: false, ..Caps::link_health(NO_LOCATION) };
        }
        Caps {
            steer_timeout: STEER_TIMEOUT,
            keep_off: false,
            user_disconnect: false,
            self_joins: true,
            reasons: vec![NO_KEEP_OFF.to_string()],
            ..Caps::full()
        }
    }

    /// The current link, after repeating a requested connection that did not come up.
    fn link(&mut self) -> Link {
        let link = self.read_link();
        if link.connected() {
            self.left_off.set(None); // someone else switched the adapter on
        } else if self.left_off.get().is_some() {
            // Off by our own reset, not by the user: the engine must go on to the card.
            return Link::bare(LinkState::Disconnected);
        }
        self.follow_up(link.state);
        link
    }

    /// Signal in use: the driver's dBm value, else the quality percentage converted.
    fn signal(&mut self) -> Option<i32> {
        if let Some(dbm) = self.client.rssi(&self.iface.guid) {
            return Some(dbm);
        }
        let attrs = self.connection().ok()?;
        Some(quality_to_dbm(attrs.wlanAssociationAttributes.wlanSignalQuality))
    }

    /// Starts a scan. Without consent it reports busy, which never counts against the card.
    fn scan(&mut self) -> ScanOutcome {
        // Without the radio list a scan cannot be judged, so it is not reported as started.
        if self.bss_list().is_err_and(|code| code == ACCESS_DENIED) {
            return ScanOutcome::Busy;
        }
        let result = self.client.scan(&self.iface.guid);
        scan_outcome(self.note(result).err().unwrap_or(0), error_text)
    }

    /// Radios Windows remembers from recent scans.
    fn radios(&mut self) -> Vec<Radio> {
        self.bss_list().unwrap_or_default().iter().filter_map(radio_of).collect()
    }

    /// The current time, in the unit of the radio list's timestamps.
    fn scan_mark(&mut self) -> u64 {
        filetime(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default())
    }

    /// Radios whose last beacon arrived after `mark`.
    fn heard_since(&mut self, mark: u64) -> usize {
        let stamps: Vec<u64> =
            self.bss_list().unwrap_or_default().iter().map(|e| e.ullHostTimestamp).collect();
        heard_count(&stamps, mark)
    }

    /// Connects again with the profile in use, limited to radio `bssid`.
    fn roam(&mut self, bssid: &Bssid) -> bool {
        let Some(Joined { profile, ssid }) = &self.joined else { return false };
        let (profile, ssid) = (profile.clone(), *ssid);
        let accepted = self.client.connect(&self.iface.guid, &profile, Some((bssid, ssid))).is_ok();
        if accepted {
            self.note_asked(&profile);
        }
        accepted
    }

    /// Saved networks with this name; Windows names a profile after its network.
    fn networks_named(&mut self, ssid: &str) -> Vec<String> {
        self.saved_names().into_iter().filter(|name| name == ssid).collect()
    }

    /// Windows has no keep-off list.
    fn keep_off(&mut self, _id: &str) -> Vec<Bssid> {
        Vec::new()
    }

    /// Windows has no keep-off list.
    fn set_keep_off(&mut self, _id: &str, _list: &[Bssid]) -> bool {
        false
    }

    /// Disconnects and connects with the same profile. Without a known profile it does nothing:
    /// after a bare disconnect Windows might not join again by itself. The same goes for a profile
    /// that is not listed, such as one saved for a single user, which a service cannot use.
    fn reconnect(&mut self) {
        // Dropped, but not by a move of ours: the user may have disconnected on purpose during the
        // checks, and after a mere loss of signal Windows joins again by itself.
        if self.asked.is_none() && !self.read_link().connected() {
            return;
        }
        let Some(profile) = self.profile_to_rejoin() else { return };
        if !self.saved_names().contains(&profile) {
            return;
        }
        // Noted first, so `link` goes on trying when every attempt below fails.
        self.note_asked(&profile);
        if let Err(code) = self.client.disconnect(&self.iface.guid) {
            eprintln!("netwatcher: disconnecting: {}", error_text(code));
        }
        for _ in 0..CONNECT_TRIES {
            sleep(Duration::from_secs(1));
            match self.client.connect(&self.iface.guid, &profile, None) {
                Ok(()) => return,
                Err(code) => eprintln!("netwatcher: reconnecting to '{profile}': {}", error_text(code)),
            }
        }
    }

    /// True when the WLAN service answers.
    fn daemon_alive(&mut self) -> bool {
        self.client.interfaces().is_ok()
    }

    /// The service's name in log sentences.
    fn daemon_name(&self) -> String {
        "WLAN AutoConfig".to_string()
    }

    /// Connects with the saved network named `ssid`.
    fn switch_network(&mut self, ssid: &str) -> bool {
        if !self.saved_names().iter().any(|name| name == ssid) {
            return false;
        }
        let accepted = self.client.connect(&self.iface.guid, ssid, None).is_ok();
        if accepted {
            self.note_asked(ssid);
        }
        accepted
    }

    /// Names of the saved networks.
    fn saved_names(&mut self) -> Vec<String> {
        self.client.profiles(&self.iface.guid).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod one_radio_list {
        use super::*;

        #[test]
        fn it_describes_itself_the_way_windows_checks() {
            let list = one_radio(&Bssid::parse("02:00:00:00:00:01").unwrap());
            assert_eq!((list.uNumOfEntries, list.uTotalNumOfEntries), (1, 1));
            assert_eq!(list.Header.Size as usize, size_of::<DOT11_BSSID_LIST>());
            assert_eq!(list.BSSIDs, [2, 0, 0, 0, 0, 1]);
        }
    }

    mod without_an_interface {
        use super::*;

        #[test]
        fn it_reports_none_instead_of_failing() {
            let iface = Iface { guid: GUID::from_u128(1), luid: u64::MAX, alias: "none".into() };
            let mut wifi = WindowsWifi::new(iface, Client::new(), LeftOff::default());
            assert_eq!(wifi.link().state, LinkState::NoInterface);
            // No radio list here: wine, used for local runs, aborts on WlanGetNetworkBssList.
            assert!(!wifi.roam(&Bssid::parse("02:00:00:00:00:01").unwrap()));
        }
    }
}
