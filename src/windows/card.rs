//! `Card` on Windows: whether the adapter exists, whether its radio is switched off, and turning
//! the adapter off and on with `netsh`. Windows has no kernel log to read card errors from.

use std::path::PathBuf;
use std::thread::sleep;
use std::time::{Duration, Instant};

use windows::Win32::NetworkManagement::Ndis::IfOperStatusNotPresent;
use windows::core::GUID;

use super::{Iface, LeftOff, adapter_disabled, devnode, net, wlan};
use crate::command;
use crate::platform::Card;
use crate::windows_util::{decode_marker, encode_marker, wide_text};

/// Time limit of one `netsh` call; switching an adapter waits for its driver.
const NETSH_LIMIT: Duration = Duration::from_secs(30);
/// How often switching the adapter back on is tried before giving up for now.
const ENABLE_TRIES: u32 = 3;
/// Time between later attempts when the adapter stayed off after a reset.
const ENABLE_AGAIN: Duration = Duration::from_secs(30);

/// Switches an adapter on or off.
///
/// Inputs: its alias, and whether it should be on. Output: success by exit code only, because
/// the text of `netsh` is translated.
fn set_adapter(alias: &str, on: bool) -> bool {
    // The full path: a service must not pick up another netsh from its search path.
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let netsh = PathBuf::from(root).join("System32").join("netsh.exe");
    let name = format!("name={alias}");
    let admin = if on { "admin=enabled" } else { "admin=disabled" };
    // command::run_words: runs the program without a shell; `ok` means exit code 0 in time.
    let words = [&*netsh.to_string_lossy(), "interface", "set", "interface", &name, admin];
    command::run_words(&words, NETSH_LIMIT).ok
}

/// Switches an adapter on once. Output: true when it is on; a disable that ran out of time may
/// still have taken effect after it, so the exit code alone is not enough.
fn switch_on(guid: &GUID, alias: &str) -> bool {
    // devnode::disabled: asks the Plug and Play manager about the adapter.
    set_adapter(alias, true) && !devnode::disabled(guid)
}

/// Switches an adapter on, trying again when the driver is still busy. Output: success.
fn enable_adapter(guid: &GUID, alias: &str) -> bool {
    for attempt in 1..=ENABLE_TRIES {
        if switch_on(guid, alias) {
            return true;
        }
        if attempt < ENABLE_TRIES {
            sleep(Duration::from_secs(2));
        }
    }
    false
}

/// The present alias of an interface (users can rename it), else the one given.
fn current_alias(guid: &GUID, known: &str) -> String {
    // net::interface_rows: every interface Windows knows, disabled ones included.
    let row = net::interface_rows().into_iter().find(|r| r.InterfaceGuid == *guid);
    row.map(|r| wide_text(&r.Alias)).filter(|a| !a.is_empty()).unwrap_or_else(|| known.to_string())
}

/// The Wi-Fi adapter.
pub(super) struct WindowsCard {
    iface: Iface,
    client: wlan::Client,
    left_off: LeftOff,
}

impl WindowsCard {
    /// Builds the card for `iface`, with its own WLAN client. `left_off` is shared with the
    /// radio control.
    pub(super) fn new(iface: Iface, left_off: LeftOff) -> WindowsCard {
        WindowsCard { iface, client: wlan::Client::new(), left_off }
    }

    /// Tries again to switch on an adapter that a reset left off, at most every 30 s.
    fn repair_left_off(&mut self) {
        if self.left_off.get().is_none_or(|tried| tried.elapsed() < ENABLE_AGAIN) {
            return;
        }
        let on = switch_on(&self.iface.guid, &self.iface.alias);
        self.note_switched_on(on);
    }

    /// Remembers whether the adapter still has to be switched on. Input: whether it is on.
    fn note_switched_on(&self, on: bool) {
        self.left_off.set(if on { None } else { Some(Instant::now()) });
    }
}

impl Drop for WindowsCard {
    /// Tries once more when the watcher stops while the adapter is still off. The stored reset
    /// marker is gone by then, so the next start would take it for the user's choice.
    fn drop(&mut self) {
        if self.left_off.get().is_some() && !switch_on(&self.iface.guid, &self.iface.alias) {
            eprintln!("netwatcher: could not enable the adapter {}", self.iface.alias);
        }
    }
}

impl Card for WindowsCard {
    /// True when the adapter exists. One the user disabled still does: `radio_off` reports it.
    fn present(&mut self) -> bool {
        if self.client.interfaces().is_ok_and(|l| l.iter().any(|i| i.InterfaceGuid == self.iface.guid)) {
            return true;
        }
        net::interface_row(self.iface.luid).is_some_and(|row| row.OperStatus != IfOperStatusNotPresent)
            || adapter_disabled(&self.iface)
    }

    /// The interface alias.
    fn iface(&self) -> String {
        self.iface.alias.clone()
    }

    /// True when the user switched the Wi-Fi off: the adapter is disabled, or its radio is off.
    fn radio_off(&mut self) -> bool {
        if self.left_off.get().is_some() {
            self.repair_left_off();
            return false; // off because of our own reset, not the user
        }
        adapter_disabled(&self.iface) || self.client.radio_off(&self.iface.guid)
    }

    /// Windows has no kernel log to read.
    fn kernel_errors(&mut self, _window: f64) -> Option<(u32, String)> {
        None
    }

    /// Disables the adapter, waits (2 s at level 1, 10 s at level 2) and enables it.
    /// Leaves an adapter alone that the user switched off since the engine last looked.
    fn reset(&mut self, level: u8) -> String {
        if self.radio_off() {
            return "the Wi-Fi is switched off: left alone".to_string();
        }
        self.iface.alias = current_alias(&self.iface.guid, &self.iface.alias);
        let alias = &self.iface.alias;
        let pause = if level >= 2 { 10 } else { 2 };
        let off = set_adapter(alias, false);
        if off {
            sleep(Duration::from_secs(pause));
        }
        // Also after a failed "off": a call that ran out of time may still have worked.
        let on = enable_adapter(&self.iface.guid, alias);
        self.note_switched_on(on);
        let first = if off {
            format!("adapter {alias} disabled for {pause} s")
        } else {
            format!("adapter {alias} could not be disabled")
        };
        let second = if on { "adapter enabled" } else { "adapter could not be enabled, trying again" };
        format!("{first}\n{second}")
    }

    /// The adapter's GUID and alias: enough to enable it when no list shows it any more.
    fn reset_marker(&self, _level: u8) -> String {
        encode_marker(self.iface.guid.to_u128(), &self.iface.alias)
    }

    /// Enables the adapter named in `marker` (this interface when the marker is unreadable).
    fn finish_reset(&mut self, marker: &str) -> String {
        let (guid, known) = decode_marker(marker)
            .map(|(guid, alias)| (GUID::from_u128(guid), alias))
            .unwrap_or_else(|| (self.iface.guid, self.iface.alias.clone()));
        let alias = current_alias(&guid, &known);
        if enable_adapter(&guid, &alias) {
            return format!("adapter {alias} enabled");
        }
        if guid == self.iface.guid {
            self.note_switched_on(false);
        }
        format!("adapter {alias} could not be enabled")
    }

    /// Nothing to put back: Windows restores addresses and routes itself.
    fn after_reset(&mut self) -> Option<String> {
        None
    }
}
