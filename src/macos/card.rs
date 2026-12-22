//! The `Card` trait on macOS: presence, the Wi-Fi switch and the power-cycle reset.
//!
//! macOS has no kernel log the watcher could read for card errors, and no driver to rebind, so
//! both reset levels turn the radio off and on and differ only in how long it stays off.

use std::rc::Rc;
use std::time::Duration;

use super::wlan::Airport;
use crate::platform::Card;

/// Seconds the radio stays off in a level 1 reset.
const OFF_LEVEL1: Duration = Duration::from_secs(2);
/// Seconds the radio stays off in a level 2 reset.
const OFF_LEVEL2: Duration = Duration::from_secs(10);

/// The Wi-Fi card of a Mac.
pub struct MacCard {
    airport: Rc<Airport>,
}

impl MacCard {
    /// Creates the card. Input: the CoreWLAN access shared with the radio control.
    pub fn new(airport: Rc<Airport>) -> MacCard {
        MacCard { airport }
    }
}

impl Card for MacCard {
    /// Output: true when the interface exists.
    fn present(&mut self) -> bool {
        self.airport.present()
    }

    /// Output: the interface name.
    fn iface(&self) -> String {
        self.airport.name().to_string()
    }

    /// Output: true when the user switched the Wi-Fi off (not while the watcher's own power
    /// cycle holds it off).
    fn radio_off(&mut self) -> bool {
        self.airport.switched_off()
    }

    /// Output: always `None`, there is no kernel log to read.
    fn kernel_errors(&mut self, _window: f64) -> Option<(u32, String)> {
        None
    }

    /// Turns the radio off and on. Input: the level (how long it stays off). Output: the steps,
    /// one per line.
    fn reset(&mut self, level: u8) -> String {
        self.airport.power_cycle(if level >= 2 { OFF_LEVEL2 } else { OFF_LEVEL1 })
    }

    /// Output: the marker stored during a reset. Every level is undone by turning the power on.
    fn reset_marker(&self, _level: u8) -> String {
        format!("power {}", self.airport.name())
    }

    /// Turns the radio on after a reset cut off halfway. Input: the marker (one kind only, so it
    /// is not read). Output: what was done.
    fn finish_reset(&mut self, _marker: &str) -> String {
        match self.airport.restore_power() {
            Ok(()) => "Wi-Fi power on".to_string(),
            Err(e) => format!("Wi-Fi power on failed: {e}"),
        }
    }

    /// Output: always `None`, macOS restores addresses and routes when it rejoins.
    fn after_reset(&mut self) -> Option<String> {
        None
    }
}
