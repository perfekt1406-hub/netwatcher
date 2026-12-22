//! Is the card itself at fault, and resetting it (`drv_suspect`, `drv_check`).
//!
//! A reset comes only after the Wi-Fi's own reconnect did not help, and only when the card itself
//! shows a fault:
//! - its interface is gone;
//! - it logged errors in the kernel log in the last 5 min (the field case: an rtw89 firmware
//!   crash loop, "firmware failed to ack for leaving ps mode");
//! - it refuses to scan;
//! - a scan hears nothing where a recent look heard 3 or more radios.
//!
//! Never for what a reset cannot fix: a radio refusing the laptop, a silent router, no internet
//! behind a working router, the radio switched off, or the stack's daemon not answering (its
//! service restarts it). Level 1 first; level 2 when level 1 was less than DRVGAP s ago; after
//! level 2 no resets for DRVPAUSE s, so it can never loop. The ladder survives restarts.

use std::time::Duration;

use super::Engine;
use crate::clock::hhmm;
use crate::command;
use crate::config::ResetMode;
use crate::types::{Link, ScanOutcome};

impl Engine {
    /// Looks for signs that the card itself is faulty. Sets `dq` (what was found).
    ///
    /// Output: true when the card is suspect.
    pub(super) fn drv_suspect(&mut self) -> bool {
        if !self.card.present() {
            self.dq = format!("the interface {} is gone", self.card.iface());
            return true;
        }
        if self.card.radio_off() {
            self.dq = "the radio is switched off (rfkill)".to_string();
            return false;
        }
        if !self.wifi.daemon_alive() {
            self.dq = format!("{} does not answer (its service restarts it)", self.wifi.daemon_name());
            return false;
        }
        let kernel = self.card.kernel_errors(300.0);
        let klog =
            if kernel.is_some() { "no card errors in the kernel log" } else { "no kernel log to read" };
        if let Some((n, last)) = kernel
            && n > 0
        {
            self.dq = format!("{n} card errors in the kernel log in 5 min, last: {last}");
            return true;
        }
        if !self.caps.scan {
            self.dq = klog.to_string();
            return false;
        }
        let mark = self.wifi.scan_mark();
        let mut r = self.wifi.scan();
        if r != ScanOutcome::Started {
            self.clock.sleep(3.0);
            r = self.wifi.scan();
        }
        if let ScanOutcome::Refused(why) = r {
            self.dq =
                format!("the card refuses to scan ({})", if why.is_empty() { "no answer" } else { &why });
            return true;
        }
        if r == ScanOutcome::Busy {
            self.dq = format!("{klog}, the stack is busy scanning");
            return false;
        }
        self.clock.sleep(self.cfg.scanwait);
        let new = self.wifi.heard_since(mark);
        let heard = self.heard_recent();
        if new == 0 && heard >= 3 {
            self.dq = format!("a scan hears no radio at all (the last look heard {heard})");
            return true;
        }
        self.dq = format!("{klog}, a scan hears {new} radios");
        false
    }

    /// Resets the card when it looks faulty (see the module notes). `why` is what led here.
    ///
    /// Output: true when the internet came back after a reset.
    pub(super) fn drv_check(&mut self, why: &str) -> bool {
        let suspect = self.drv_suspect();
        if self.clock.stopping() || (suspect && self.called_off()) {
            return false; // cut short, or the user switched the Wi-Fi off: no reset
        }
        if !suspect {
            let dq = self.dq.clone();
            self.log(&format!("driver looks fine ({dq}): not resetting it"));
            return false;
        }
        let dq = self.dq.clone();
        if self.cfg.reset == ResetMode::Off && self.cfg.drvreset.is_none() {
            self.log(&format!("driver suspect ({dq}), but card resets are switched off"));
            return false;
        }
        let now = self.clock.wall();
        self.st.clamp(now, self.cfg.drvpause);
        if now < self.st.drv_quiet {
            let until = hhmm(self.st.drv_quiet);
            self.log(&format!(
                "driver suspect ({dq}), but resets did not help lately: left alone until {until}"
            ));
            return false;
        }
        let lvl: u8 =
            if now - self.st.drv_last < self.cfg.drvgap && self.st.drv_lvl == 1 && self.st.drv_last > 0 {
                2
            } else {
                1
            };
        self.log(&format!("driver suspect after: {why} ({dq}): resetting the driver, level {lvl}"));
        let before = self.probe_net.clone();
        let out = self.reset_card(lvl);
        self.log(&format!("driver reset: {out}"));
        self.st.drv_last = self.clock.wall();
        self.st.drv_lvl = lvl;
        if lvl == 2 {
            self.st.drv_quiet = self.st.drv_last + self.cfg.drvpause;
        }
        self.st.save();
        self.after_reset_due = Some(before.clone());
        let mut waited = 0;
        while waited < 60 && !self.clock.stopping() {
            let link = self.wifi.link();
            self.repair_after_reset(&link);
            if link.connected() && self.up() {
                let b = link.bssid.map(|b| b.to_string()).unwrap_or_default();
                self.log(&format!("after the driver reset: internet back on {b} after {waited} s"));
                self.st.drv_lvl = 0;
                self.st.save();
                self.settle(Some(&before.unwrap_or_default())); // another network gets its own first look
                return true;
            }
            self.clock.sleep(2.0);
            waited += 2;
        }
        if self.clock.stopping() {
            return false;
        }
        self.log("after the driver reset: still no internet after 60 s");
        self.settle(Some(&before.unwrap_or_default()));
        false
    }

    /// Once after each reset, at the first connection to the network from before it (however late
    /// that comes): puts back what the OS may not. `link` is the current link.
    pub(super) fn repair_after_reset(&mut self, link: &Link) {
        if !link.connected() || self.after_reset_due.as_ref() != Some(&link.ssid) {
            return;
        }
        self.after_reset_due = None;
        // Card::after_reset: restores a lost default route; the sentence says so when it did.
        if let Some(note) = self.card.after_reset() {
            self.log(&note);
        }
    }

    /// Forgets the stored reset once the card is really back and switched on. Until then the marker
    /// stays, so a watcher that dies now still finishes the reset at its next start.
    pub(super) fn clear_reset_marker(&mut self) {
        if self.st.reset_marker.is_none() || !self.card.present() || self.card.radio_off() {
            return;
        }
        self.st.reset_marker = None;
        self.st.save();
    }

    /// Runs the reset at `lvl`: the custom command when one is set, else the card's own reset,
    /// with a marker stored while it runs so a stop halfway is repaired at the next start.
    ///
    /// Output: what happened, lines joined with `;` (as the original logged it).
    fn reset_card(&mut self, lvl: u8) -> String {
        let out = if let Some(cmd) = self.cfg.drvreset.clone() {
            // command::run: the user's reset program, given the level; 120 s at most.
            command::run(&cmd, &[&lvl.to_string()], Duration::from_secs(120)).text()
        } else {
            self.st.reset_marker = Some(self.card.reset_marker(lvl));
            self.st.save();
            let out = self.card.reset(lvl);
            self.clear_reset_marker();
            out
        };
        let mut joined: String =
            out.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(";");
        if let (Some(cmd), ResetMode::Driver) = (self.cfg.afterreset.clone(), self.cfg.reset) {
            // command::run: the user's after-reset hook (e.g. restart DHCP); 60 s at most.
            let after = command::run(&cmd, &[], Duration::from_secs(60));
            joined.push_str(&format!(";after-reset command {}", if after.ok { "done" } else { "failed" }));
        }
        joined
    }
}
