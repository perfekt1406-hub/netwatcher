//! Windows implementation of the platform traits: finds the Wi-Fi interface and builds the
//! three devices the engine works on.
//!
//! - `wlan`: radio control through Native Wifi (`Wifi`);
//! - `net`: probes, gateway and counters through IP Helper (`Net`);
//! - `devnode`: whether an adapter is disabled;
//! - `card`: presence, the radio switch and the adapter reset (`Card`);
//! - `service`: the runtime under the Windows service manager.

mod card;
mod devnode;
mod net;
pub mod service;
mod wlan;

use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use windows::Win32::NetworkManagement::IpHelper::MIB_IF_ROW2;
use windows::Win32::NetworkManagement::Ndis::{IfOperStatusNotPresent, NET_IF_ADMIN_STATUS_DOWN};
use windows::Win32::NetworkManagement::WiFi::wlan_interface_state_connected;
use windows::core::GUID;

use crate::config::Settings;
use crate::platform::Devices;
use crate::state::State;
use crate::windows_util::{decode_marker, wide_text};

/// The Wi-Fi interface being watched.
#[derive(Clone, Debug)]
struct Iface {
    /// Interface GUID: what the WLAN calls take, stable across resets.
    guid: GUID,
    /// Interface LUID: what the IP Helper calls take.
    luid: u64,
    /// The name shown in Windows (`Wi-Fi`), which `netsh` takes.
    alias: String,
}

/// Set while an adapter the watcher disabled could not be enabled again: when that was last tried.
/// Shared by the card, which keeps trying, and the radio control, which must not report such an
/// adapter as switched off by the user: the engine would then leave it off for good.
type LeftOff = Rc<Cell<Option<Instant>>>;

/// True when the adapter is disabled, whoever did it.
fn adapter_disabled(iface: &Iface) -> bool {
    // net::interface_row: the interface's current IP Helper row.
    net::interface_row(iface.luid).is_some_and(|row| row.AdminStatus == NET_IF_ADMIN_STATUS_DOWN)
        || devnode::disabled(&iface.guid)
}

/// Opens the Wi-Fi interface and stack of this machine.
///
/// Input: the settings (`WIFI_IF` may name the interface by alias or description). Output: the
/// devices, or what is missing right now.
pub fn open(cfg: &Settings) -> Result<Devices, String> {
    let mut client = wlan::Client::new();
    let iface = find_iface(cfg, &mut client)?;
    let left_off = LeftOff::default();
    Ok(Devices {
        iface: iface.alias.clone(),
        net: Box::new(net::WindowsNet::new(iface.clone())),
        card: Box::new(card::WindowsCard::new(iface.clone(), Rc::clone(&left_off))),
        wifi: Box::new(wlan::WindowsWifi::new(iface, client, left_off)),
    })
}

/// Finds the interface: one the WLAN service lists (a connected one first), else a disabled
/// adapter known to IP Helper, else the adapter an interrupted reset left switched off.
///
/// Inputs: settings and a WLAN client. Output: the interface, or a sentence for the user.
fn find_iface(cfg: &Settings, client: &mut wlan::Client) -> Result<Iface, String> {
    let rows = net::interface_rows();
    let listed = client.interfaces();
    let wanted = |alias: &str, description: &str| match &cfg.iface {
        Some(name) => name.eq_ignore_ascii_case(alias) || name.eq_ignore_ascii_case(description),
        None => true,
    };
    let mut found: Option<Iface> = None;
    for info in listed.as_deref().unwrap_or_default() {
        let Some(row) = rows.iter().find(|r| r.InterfaceGuid == info.InterfaceGuid) else { continue };
        let iface = net::iface_of(row);
        if !wanted(&iface.alias, &wide_text(&info.strInterfaceDescription)) {
            continue;
        }
        if info.isState == wlan_interface_state_connected {
            return Ok(iface);
        }
        found = found.or(Some(iface));
    }
    if let Some(iface) = found {
        return Ok(iface);
    }
    // Adapters that were pulled out can stay in the table as "not present". Settling on one would
    // keep the watcher from ever noticing another adapter.
    let usable = |r: &MIB_IF_ROW2| {
        net::is_wifi_hardware(r)
            && (r.OperStatus != IfOperStatusNotPresent || devnode::disabled(&r.InterfaceGuid))
    };
    let unlisted =
        rows.iter().find(|r| usable(r) && wanted(&wide_text(&r.Alias), &wide_text(&r.Description)));
    if let Some(row) = unlisted {
        return Ok(net::iface_of(row));
    }
    if let Some(iface) = iface_from_marker(cfg) {
        return Ok(iface);
    }
    Err(match (listed, &cfg.iface) {
        (Err(code), _) => {
            format!("the WLAN AutoConfig service does not answer ({})", wlan::error_text(code))
        }
        (Ok(_), Some(name)) => format!("no Wi-Fi interface named '{name}'"),
        (Ok(_), None) => "no Wi-Fi interface".to_string(),
    })
}

/// The adapter named by the stored reset marker. Without this, an adapter a cut-off reset left
/// disabled could hide the interface, and the engine would never start to enable it again.
///
/// Input: settings (state file). Output: the interface when a readable marker exists.
fn iface_from_marker(cfg: &Settings) -> Option<Iface> {
    // State::open: reads the persistent state; the times only matter for clamping, unused here.
    let marker = State::open(&cfg.state, 0, 0).reset_marker?;
    let (guid, alias) = decode_marker(&marker)?;
    let guid = GUID::from_u128(guid);
    Some(Iface { guid, luid: net::luid_of(&guid)?, alias })
}

/// Copies the entries of a Windows list whose struct declares `[T; 1]` but holds `count`.
///
/// Inputs: pointer to the first entry and the stated count. Output: the entries.
///
/// # Safety
/// `first` must come from the pointer to the whole allocation (not from a reference to the
/// one-entry array) and be followed by `count` initialized entries.
unsafe fn copy_entries<T: Copy>(first: *const T, count: u32) -> Vec<T> {
    // SAFETY: the caller guarantees `count` readable entries from `first`.
    (0..count as usize).map(|i| unsafe { first.add(i).read_unaligned() }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    mod entries {
        use super::*;

        #[test]
        fn it_copies_every_entry() {
            let list = [1u32, 2, 3];
            // SAFETY: the pointer covers the whole three-entry array.
            assert_eq!(unsafe { copy_entries(list.as_ptr(), 3) }, vec![1, 2, 3]);
        }
    }
}
