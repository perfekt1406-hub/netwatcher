//! Linux implementation of the platform traits.
//!
//! - `iface`: finding and following the Wi-Fi interface, and the kernel calls that change it;
//! - `net`: probes, gateway and traffic counter;
//! - `card`: card health and resets, with `kmsg` reading the kernel log;
//! - `detect`: the Wi-Fi stack in charge of the interface.

pub mod card;
pub mod detect;
pub mod iface;
pub mod kmsg;
pub mod net;

use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use self::card::LinuxCard;
use self::iface::{KernelLinks, Roots, Tracker};
use self::net::LinuxNet;
use crate::clock;
use crate::config::Settings;
use crate::platform::Devices;
use crate::state::State;

/// Opens the Wi-Fi interface and stack of this machine. Changes nothing.
///
/// Input: the settings. Output: the devices, or a sentence saying what is missing right now.
pub fn open(cfg: &Settings) -> Result<Devices, String> {
    build(&Roots::system(), cfg)
}

/// Finds the interface and its stack, and puts the three devices on it together.
fn build(roots: &Roots, cfg: &Settings) -> Result<Devices, String> {
    let name = iface::find(roots, cfg.iface.as_deref())?;
    let tracker = Rc::new(Tracker::new(roots.clone(), &name));
    // detect::open: the stack in charge of the interface, or a sentence when none is running.
    let wifi = detect::open(&name, cfg)?;
    Ok(Devices {
        wifi,
        net: Box::new(LinuxNet::new(tracker.clone())),
        card: Box::new(LinuxCard::new(tracker, cfg)),
        iface: name,
    })
}

/// Finishes a card reset recorded in the state file, once per run of the program. A cut-off reset
/// can leave the machine without any interface to open, and the engine, which finishes such
/// resets, only starts once one is open. Only `run` calls this, holding the instance lock.
///
/// Output: what was done, or `None` when there was nothing to finish. The marker stays for the
/// engine, which finishes the reset again (harmless), logs it and clears it.
pub fn finish_cut_off_reset(cfg: &Settings) -> Option<String> {
    static TRIED: AtomicBool = AtomicBool::new(false);
    // State::open: reads the state file; without one, or without permission, it is empty.
    let marker = State::open(&cfg.state, clock::wall_now(), cfg.drvpause).reset_marker?;
    if TRIED.swap(true, Ordering::Relaxed) {
        return None;
    }
    Some(card::finish(&Roots::system(), &KernelLinks, &marker).replace('\n', "; "))
}
