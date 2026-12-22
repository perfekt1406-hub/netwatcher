//! Name groups: several network names served by one LAN (a router with a 2.4 GHz and a 5 GHz
//! name, or two routers bridged together). The watcher itself only moves between radios of one
//! name; this step moves between the names of the group. It is off unless `WIFI_HOME_NAMES`
//! lists two or more names.
//!
//! Every CHECK s (30), while connected to a name of the group:
//! - the internet has not answered for DOWN s (60; the watcher has had its turn by then), the
//!   radio was blamed, and another name of the group is heard: switch names;
//! - every EVERY s (600): another name's best radio is at least HYST dB (12) stronger than the
//!   radio in use (5 GHz counts BONUS5 dB more): switch names.
//!
//! After a switch the internet must answer within 30 s; otherwise it goes back and leaves that
//! name alone for OFF s (40 min). It never switches when the diagnosis was "upstream down" or
//! "full line": every name of the group shares the same line. Lines are logged with `home: `.

use std::collections::BTreeMap;
use std::time::Duration;

use super::{Diag, Engine};
use crate::command;

/// Timers and memory of the name-group step.
pub struct Groups {
    next: f64,
    down_since: Option<f64>,
    last_look: f64,
    off: BTreeMap<String, f64>,
    held_logged: bool,
}

impl Groups {
    /// Fresh timers, counted from `now` (monotonic seconds).
    pub fn new(now: f64) -> Groups {
        Groups { next: now, down_since: None, last_look: now, off: BTreeMap::new(), held_logged: false }
    }
}

/// The strongest radio heard for one name: (name, score, level, bssid).
type Best = (String, i32, i32, String);

impl Engine {
    /// At start: log the group, and warn about names that are not saved networks.
    pub(super) fn groups_start(&mut self) {
        if self.cfg.home_names.is_empty() || !self.caps.bssid {
            return;
        }
        let home = self.log.home();
        home.log(self.clock.wall(), &format!("started (names: {})", self.cfg.home_names.join("|")));
        let saved = self.wifi.saved_names();
        if saved.is_empty() {
            return;
        }
        for name in self.cfg.home_names.clone() {
            if !saved.contains(&name) {
                home.log(
                    self.clock.wall(),
                    &format!("'{name}' is not a saved network: the group cannot switch to it"),
                );
            }
        }
    }

    /// After sleep or a clock jump: an outage from before it is over.
    pub(super) fn groups_resume(&mut self) {
        self.groups.down_since = None;
    }

    /// The name-group check, run inline from the tick when due.
    pub(super) fn groups_tick(&mut self) {
        if self.cfg.home_names.is_empty() || !self.caps.bssid || self.clock.mono() < self.groups.next {
            return;
        }
        let now = self.clock.mono();
        self.groups.next = now + self.cfg.home_check;
        let link = self.wifi.link();
        let Some(ssid) = link.ssid.clone().filter(|s| self.cfg.home_names.contains(s)) else {
            self.groups.down_since = None;
            return;
        };
        if !link.connected() {
            return;
        }
        if self.up() || self.up() {
            self.groups.down_since = None;
            self.groups.held_logged = false;
        } else if self.groups.down_since.is_none() {
            self.groups.down_since = Some(now);
        }
        let others: Vec<String> = self
            .cfg
            .home_names
            .iter()
            .filter(|n| **n != ssid && self.groups.off.get(*n).is_none_or(|until| now >= *until))
            .cloned()
            .collect();
        if others.is_empty() {
            return;
        }
        if let Some(since) = self.groups.down_since
            && now - since >= self.cfg.home_down
        {
            self.groups_down(&ssid, &others, now - since);
            return;
        }
        if !self.caps.list_radios || now - self.groups.last_look < self.cfg.home_every {
            return;
        }
        self.groups.last_look = now;
        self.wifi.scan();
        self.clock.sleep(6.0); // fresh levels: a strong link rarely scans otherwise
        if self.interrupted(&ssid) {
            return;
        }
        let Some((name, score, level, bssid)) = self.best_other(&others) else { return };
        let Some(lv) = self.wifi.signal() else { return };
        let link = self.wifi.link();
        let cs = lv + if link.freq > 4900 { self.cfg.bonus5 } else { 0 };
        if score >= cs + self.cfg.home_hyst {
            let why = format!("its radio {bssid} is {} dB better ({level} dBm against {lv})", score - cs);
            self.move_name(&name, &ssid, &why);
        }
    }

    /// The internet-gone rule: switch to the best heard other name, unless the line itself is the
    /// problem. The watcher may not have diagnosed this outage yet, so it is measured here.
    fn groups_down(&mut self, ssid: &str, others: &[String], secs: f64) {
        let home = self.log.home();
        let full_line = self.hold > 0 && self.last_diag == Diag::FullLine;
        let rc = if full_line { 2 } else { self.qtest() };
        if rc == 0 {
            self.groups.down_since = None;
            return;
        }
        if rc == 2 {
            if !self.groups.held_logged {
                home.log(
                    self.clock.wall(),
                    "not switching names: the trouble is the line, which every name shares",
                );
                self.groups.held_logged = true;
            }
            self.groups.down_since = None;
            return;
        }
        self.groups.down_since = None;
        if self.interrupted(ssid) {
            return;
        }
        if self.caps.list_radios {
            let Some((name, _, level, _)) = self.best_other(others) else { return };
            let why = format!("no internet for {} s, '{name}' is heard ({level} dBm)", secs as i64);
            self.move_name(&name, ssid, &why);
            return;
        }
        let name = others[0].clone();
        self.move_name(&name, ssid, &format!("no internet for {} s", secs as i64));
    }

    /// The strongest radio among `names` in the last scan.
    fn best_other(&mut self, names: &[String]) -> Option<Best> {
        let bonus5 = self.cfg.bonus5;
        self.wifi
            .radios()
            .into_iter()
            .filter(|r| names.contains(&r.ssid))
            .map(|r| {
                (
                    r.ssid.clone(),
                    r.level + if r.freq > 4900 { bonus5 } else { 0 },
                    r.level,
                    r.bssid.to_string(),
                )
            })
            .max_by_key(|b| b.1)
    }

    /// Switches from name `from` to `to`; goes back and leaves `to` alone when no internet comes.
    fn move_name(&mut self, to: &str, from: &str, why: &str) -> bool {
        let home = self.log.home();
        home.log(self.clock.wall(), &format!("switching from '{from}' to '{to}': {why}"));
        let off_until = self.clock.mono() + self.cfg.home_off;
        if !self.name_switch(to, from) {
            if self.called_off() {
                return false;
            }
            home.log(self.clock.wall(), &format!("the Wi-Fi could not be moved to '{to}': staying"));
            self.groups.off.insert(to.to_string(), off_until);
            return false;
        }
        let mut waited = 0;
        while waited < 30 {
            if self.left_group_switch(to, from) {
                return false;
            }
            if self.up() {
                let b = self.wifi.link().bssid.map(|b| b.to_string()).unwrap_or_default();
                home.log(self.clock.wall(), &format!("on '{to}' ({b}): internet yes after {waited} s"));
                return true;
            }
            self.clock.sleep(2.0);
            waited += 2;
        }
        if self.left_group_switch(to, from) {
            return false;
        }
        let mins = (self.cfg.home_off / 60.0) as i64;
        home.log(
            self.clock.wall(),
            &format!("no internet on '{to}' within 30 s: back to '{from}', '{to}' left alone for {mins} min"),
        );
        self.groups.off.insert(to.to_string(), self.clock.mono() + self.cfg.home_off);
        if !self.name_switch(from, to) {
            home.log(self.clock.wall(), &format!("the Wi-Fi could not be moved back to '{from}'"));
        }
        false
    }

    /// True when a switch from `from` to `to` is no longer ours to finish: it was called off, or
    /// the user chose a network that is neither of the two.
    fn left_group_switch(&mut self, to: &str, from: &str) -> bool {
        self.called_off() || (self.moved_away(to) && self.moved_away(from))
    }

    /// Asks for the switch (the custom command `WIFI_HOME_SWITCH NEW OLD`, or the stack) and
    /// waits up to 10 s for the stack to report the new name.
    fn name_switch(&mut self, to: &str, from: &str) -> bool {
        let asked = match self.cfg.home_switch.clone() {
            // command::run: the user's switch program, given the new and old name; 45 s at most.
            Some(cmd) => command::run(&cmd, &[to, from], Duration::from_secs(45)).ok,
            None => self.wifi.switch_network(to),
        };
        if !asked {
            return false;
        }
        for _ in 0..10 {
            let l = self.wifi.link();
            if l.connected() && l.ssid.as_deref() == Some(to) {
                return true;
            }
            self.clock.sleep(1.0);
            if self.clock.stopping() {
                return false;
            }
        }
        false
    }

    /// True when `a` and `b` are different names of the same configured group.
    pub(super) fn same_group(&self, a: &str, b: Option<&str>) -> bool {
        let Some(b) = b else { return false };
        a != b && self.cfg.home_names.iter().any(|n| n == a) && self.cfg.home_names.iter().any(|n| n == b)
    }
}
