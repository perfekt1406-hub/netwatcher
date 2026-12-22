//! macOS implementation of the platform traits.
//!
//! - `wlan`: CoreWLAN access (`Airport`, shared by the radio control and the card) and `Wifi`;
//! - `net`: `Net` (probes, gateway, traffic counter);
//! - `card`: `Card` (presence, Wi-Fi switch, power-cycle reset).
//!
//! A root daemon never gets the Location privilege, so macOS normally hides network names and
//! radio addresses from it and the watcher runs in link-health mode. Helpers that need no Apple
//! API are in `crate::macos_util`.

mod card;
mod net;
mod wlan;

use std::rc::Rc;

use crate::config::Settings;
use crate::platform::Devices;

/// Opens the Wi-Fi interface and stack of this machine.
///
/// Input: the settings (`iface` may force the interface). Output: the devices, or a sentence
/// saying that there is no Wi-Fi interface right now.
pub fn open(cfg: &Settings) -> Result<Devices, String> {
    let airport = Rc::new(wlan::Airport::open(cfg.iface.as_deref())?);
    let iface = airport.name().to_string();
    Ok(Devices {
        wifi: Box::new(wlan::MacWifi::new(Rc::clone(&airport))),
        net: Box::new(net::MacNet::new(&iface)),
        card: Box::new(card::MacCard::new(airport)),
        iface,
    })
}
