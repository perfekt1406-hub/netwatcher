//! Finds which Wi-Fi stack runs an interface and opens it.
//!
//! The order matters, because the stacks sit on top of each other: NetworkManager and ConnMan
//! both drive a wpa_supplicant (or iwd) that would also answer by itself, and going past them
//! would work against them. So the topmost one in charge of the interface wins, and a standalone
//! wpa_supplicant comes last. Nothing here starts a daemon that is not running.
//!
//! Submodules: `bus` (D-Bus seam), `iface`, `wpa` with its transports `wpa_socket` and
//! `wpa_dbus`, `nm`, `iwd`, `connman`.

mod bus;
mod connman;
mod iface;
mod iwd;
mod nm;
#[cfg(test)]
mod testing;
mod wpa;
mod wpa_dbus;
mod wpa_socket;

use std::rc::Rc;
use std::time::Instant;

use self::bus::{Bus, SystemBus};
use self::connman::ConnmanWifi;
use self::iface::Iface;
use self::iwd::IwdWifi;
use self::nm::{NmWifi, Nmcli, RadioLayer, SystemNmcli};
use self::wpa::{Supplicant, WpaWifi};
use self::wpa_dbus::DbusClient;
use self::wpa_socket::{SocketClient, SocketPort};
use crate::config::Settings;
use crate::platform::Wifi;

/// Opens the control socket of an interface, or says why it cannot.
type OpenSocket = Box<dyn Fn(&str) -> Result<Box<dyn Supplicant>, String>>;

/// Everything detection asks, replaceable in tests.
struct Sources {
    bus: Rc<dyn Bus>,
    nmcli: Rc<dyn Nmcli>,
    socket: OpenSocket,
}

impl Sources {
    /// The real machine.
    fn system() -> Sources {
        Sources {
            bus: Rc::new(SystemBus::new()),
            nmcli: Rc::new(SystemNmcli),
            socket: Box::new(|iface| {
                let client: Box<dyn Supplicant> = Box::new(SocketClient::new(SocketPort::open(iface)?));
                Ok(client)
            }),
        }
    }

    /// Reaches wpa_supplicant for `iface`: its control socket first, then D-Bus.
    ///
    /// Output: the client, or both reasons why neither works.
    fn supplicant(&self, iface: &str) -> Result<Box<dyn Supplicant>, String> {
        let no_socket = match (self.socket)(iface) {
            Ok(client) => return Ok(client),
            Err(why) => why,
        };
        match DbusClient::open(self.bus.clone(), iface) {
            Ok(client) => Ok(Box::new(client)),
            Err(no_bus) => Err(format!("{no_socket}; {no_bus}")),
        }
    }

    /// True when NetworkManager runs and manages `iface`.
    ///
    /// Output: an error when it runs but cannot be asked. Taking that for "no" would put the
    /// watcher on the supplicant behind NetworkManager's back for as long as it runs.
    fn nm_manages(&self, iface: &str) -> Result<bool, String> {
        if !self.bus.has_owner(nm::SERVICE) {
            return Ok(false);
        }
        nm::manages(self.nmcli.as_ref(), iface)
    }

    /// The daemon that does the radio work for NetworkManager.
    fn radio_layer(&self, iface: &str) -> RadioLayer {
        if let Some(device) = iwd::find_device(self.bus.as_ref(), iface) {
            let wifi = IwdWifi::new(self.bus.clone(), Iface::new(iface), device);
            return RadioLayer::Iwd(Box::new(wifi));
        }
        match self.supplicant(iface) {
            Ok(client) => RadioLayer::Wpa(client),
            Err(why) => RadioLayer::NmcliOnly(why),
        }
    }
}

/// Opens the stack in charge of `iface` (or the one forced by `cfg.backend`).
///
/// Output: the stack, or a sentence saying that none was found (the caller retries).
pub fn open(iface: &str, cfg: &Settings) -> Result<Box<dyn Wifi>, String> {
    open_with(iface, &cfg.backend, Rc::new(Sources::system()))
}

/// `open` with replaceable sources.
///
/// Inputs: interface name, `auto` or a forced stack (`wpa`, `nm`, `iwd`), what to ask.
fn open_with(iface: &str, backend: &str, src: Rc<Sources>) -> Result<Box<dyn Wifi>, String> {
    match backend {
        "nm" if src.nm_manages(iface)? => return Ok(open_nm(iface, src)),
        "nm" => return Err(format!("NetworkManager does not manage {iface}")),
        "iwd" => return open_iwd(iface, &src).ok_or(format!("iwd has no device {iface}")),
        "wpa" => return open_wpa(iface, &src),
        _ => {}
    }
    if src.nm_manages(iface)? {
        return Ok(open_nm(iface, src));
    }
    if let Some(wifi) = open_iwd(iface, &src) {
        return Ok(wifi);
    }
    if src.bus.has_owner(connman::SERVICE) {
        return Ok(Box::new(ConnmanWifi::new(src.bus.clone(), Iface::new(iface))));
    }
    open_wpa(iface, &src).map_err(|why| {
        format!("no Wi-Fi stack runs {iface} (looked for NetworkManager, iwd, ConnMan and {why})")
    })
}

/// NetworkManager over whatever does its radio work.
fn open_nm(iface: &str, src: Rc<Sources>) -> Box<dyn Wifi> {
    let nmcli = src.nmcli.clone();
    let name = iface.to_string();
    Box::new(NmWifi::new(nmcli, Iface::new(iface), Box::new(move || src.radio_layer(&name))))
}

/// iwd, when it has a device named `iface`.
fn open_iwd(iface: &str, src: &Sources) -> Option<Box<dyn Wifi>> {
    let device = iwd::find_device(src.bus.as_ref(), iface)?;
    Some(Box::new(IwdWifi::new(src.bus.clone(), Iface::new(iface), device)))
}

/// A standalone wpa_supplicant.
fn open_wpa(iface: &str, src: &Sources) -> Result<Box<dyn Wifi>, String> {
    let client = src.supplicant(iface).map_err(|why| format!("wpa_supplicant: {why}"))?;
    let start = Instant::now();
    let clock = Box::new(move || start.elapsed().as_secs_f64());
    Ok(Box::new(WpaWifi::new(client, Iface::new(iface), clock)))
}

#[cfg(test)]
mod tests {
    use super::iwd::tests::iwd_bus;
    use super::testing::{FakeBus, FakeNmcli, FakePort, text};
    use super::*;

    const DEVICES: &str = include_str!("../../tests/fixtures/linux/wifi/nmcli_devices.txt");
    const DEV_ARGS: &str = "-t -f DEVICE,TYPE,STATE dev";

    /// Sources over `bus`; `socket` says whether the control socket exists; `nm` whether
    /// NetworkManager runs (it manages `wlan0` and leaves `wlan1` alone).
    fn sources(bus: &Rc<FakeBus>, socket: bool, nm: bool) -> Rc<Sources> {
        let nmcli = FakeNmcli::new();
        if nm {
            bus.own(nm::SERVICE);
            nmcli.put(DEV_ARGS, DEVICES);
        }
        Rc::new(Sources {
            bus: bus.clone(),
            nmcli,
            socket: Box::new(move |_| {
                if !socket {
                    return Err("no control socket".to_string());
                }
                let client: Box<dyn Supplicant> = Box::new(SocketClient::new(FakePort::new()));
                Ok(client)
            }),
        })
    }

    mod automatic {
        use super::*;

        #[test]
        fn it_uses_networkmanager_with_its_supplicant() {
            let mut w = open_with("wlan0", "auto", sources(&FakeBus::new(), true, true)).unwrap();
            assert_eq!(w.name(), "NetworkManager (wpa_supplicant, control socket)");
            let c = w.caps();
            assert!(c.can_choose() && c.keep_off);
        }

        #[test]
        fn it_reaches_the_supplicant_over_dbus_without_a_socket() {
            let bus = FakeBus::new();
            bus.own(wpa_dbus::SERVICE);
            bus.on("/fi/w1/wpa_supplicant1 GetInterface wlan0", text("/fi/w1/if"));
            let w = open_with("wlan0", "auto", sources(&bus, false, true)).unwrap();
            assert_eq!(w.name(), "NetworkManager (wpa_supplicant, D-Bus)");
        }

        #[test]
        fn it_falls_back_to_nmcli() {
            let mut w = open_with("wlan0", "auto", sources(&FakeBus::new(), false, true)).unwrap();
            assert_eq!(w.name(), "NetworkManager (nmcli only)");
            let c = w.caps();
            assert!(!c.steer && !c.keep_off && c.list_radios);
        }

        #[test]
        fn it_uses_iwd_alone_or_under_networkmanager() {
            let alone = open_with("wlan0", "auto", sources(&iwd_bus("wlan0"), false, false)).unwrap();
            assert_eq!(alone.name(), "iwd (D-Bus)");
            let under = open_with("wlan0", "auto", sources(&iwd_bus("wlan0"), false, true)).unwrap();
            assert_eq!(under.name(), "NetworkManager (iwd)");
        }

        #[test]
        fn it_leaves_the_supplicant_to_connman() {
            let bus = FakeBus::new();
            bus.own(connman::SERVICE);
            let w = open_with("wlan0", "auto", sources(&bus, true, false)).unwrap();
            assert_eq!(w.name(), "ConnMan (D-Bus)");
        }

        #[test]
        fn it_uses_a_standalone_supplicant_for_an_unmanaged_interface() {
            let w = open_with("wlan1", "auto", sources(&FakeBus::new(), true, true)).unwrap();
            assert_eq!(w.name(), "wpa_supplicant (control socket)");
        }

        #[test]
        fn it_waits_for_nmcli_instead_of_going_past_networkmanager() {
            let bus = FakeBus::new();
            let src = sources(&bus, true, false);
            bus.own(nm::SERVICE);
            let err = open_with("wlan0", "auto", src).err().unwrap();
            assert!(err.contains("nmcli"), "{err}");
        }

        #[test]
        fn it_says_what_it_looked_for() {
            let err = open_with("wlan0", "auto", sources(&FakeBus::new(), false, false)).err().unwrap();
            assert!(err.contains("wlan0") && err.contains("no control socket"));
        }
    }

    mod forced {
        use super::*;

        #[test]
        fn it_obeys_the_setting() {
            let w = open_with("wlan0", "wpa", sources(&FakeBus::new(), true, true)).unwrap();
            assert_eq!(w.name(), "wpa_supplicant (control socket)");
        }

        #[test]
        fn it_does_not_fall_back_to_another_stack() {
            for stack in ["nm", "iwd"] {
                assert!(open_with("wlan0", stack, sources(&FakeBus::new(), true, false)).is_err());
            }
        }
    }
}
