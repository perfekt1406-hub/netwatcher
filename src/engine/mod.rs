//! The watcher's decision engine: a port of the original shell watcher's main loop and its
//! rules, written against the platform traits so it runs unchanged on every OS and in the
//! simulation tests.
//!
//! One `tick` is one pass of the old loop: about every 2 s it pings the internet; four misses
//! in a row (dead) or a leaky bucket reaching 24 (flaky) start a check of who is at fault
//! (`diagnose`), which may blame the radio and move to a better one (`choose`), reconnect, or
//! reset the card (`card`). About 10 s after each new connection the speed check or a look for
//! a better radio runs (`speed`); while the signal is weak, a look runs every 10 min. Name
//! groups (`groups`) run inline every 30 s. The submodules hold the steps; this file holds the
//! state and the loop.
//!
//! Log sentences are those of the original watcher, word for word, so its log readers and the
//! ported tests keep working.

mod card;
mod choose;
mod diagnose;
mod groups;
mod speed;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::clock::Clock;
use crate::config::Settings;
use crate::db::FailedRadios;
use crate::logger::Logger;
use crate::platform::{Card, Net, SpeedTest, Wifi};
use crate::state::State;
use crate::types::{Bssid, Caps, Link, LinkState, ScanOutcome};

pub use groups::Groups;

/// Seconds between re-reading the stack's capabilities (Windows location consent can change).
const CAPS_EVERY: f64 = 600.0;
/// Seconds a "last look heard N radios" figure stays valid for the card check.
const HEARD_VALID: f64 = 600.0;

/// How the watcher checks "the internet" on the network in use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probe {
    /// ICMP echo through the Wi-Fi interface (the default).
    Icmp,
    /// TCP connect through the Wi-Fi interface (the network blocks ping).
    Tcp,
    /// ICMP echo through the default route (a VPN that blocks everything else).
    Route,
}

/// The last diagnosis of trouble, for the name-group rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Diag {
    /// No trouble seen yet.
    None,
    /// The router answers, the internet does not.
    Upstream,
    /// Losses came from a full upload, not the radio.
    FullLine,
    /// The radio was blamed.
    RadioBad,
}

/// Radios heard by the last look, with when and in which wake period.
#[derive(Clone, Copy, Debug)]
struct Heard {
    count: usize,
    at: f64,
    wake: u32,
}

/// Everything the engine needs from the outside world.
pub struct Parts {
    /// Radio control.
    pub wifi: Box<dyn Wifi>,
    /// Probes and counters.
    pub net: Box<dyn Net>,
    /// Card health and reset.
    pub card: Box<dyn Card>,
    /// Speed test.
    pub speed: Box<dyn SpeedTest>,
    /// Time.
    pub clock: Box<dyn Clock>,
    /// The log.
    pub log: Logger,
    /// The failed-radio DB.
    pub db: FailedRadios,
    /// Persistent state.
    pub state: State,
}

/// The watcher.
pub struct Engine {
    cfg: Settings,
    wifi: Box<dyn Wifi>,
    net: Box<dyn Net>,
    card: Box<dyn Card>,
    speed: Box<dyn SpeedTest>,
    clock: Box<dyn Clock>,
    log: Logger,
    db: FailedRadios,
    st: State,
    caps: Caps,
    caps_line: Option<String>,
    caps_checked: f64,
    // ---- the original loop's state ----
    n: u64,
    miss: u32,
    bucket: u32,
    clean: u32,
    hold: u32,
    lastb: Option<Bssid>,
    last_ssid: Option<String>,
    since: u64,
    surveyed: bool,
    ncand: usize,
    heard: Option<Heard>,
    wake: u32,
    txh: VecDeque<(f64, u64)>,
    sp_back: u32,
    sp_back_t: f64,
    notup: u32,
    notup_rc: u32,
    last_choose: f64,
    // ---- additions ----
    probe: Probe,
    probe_net: Option<String>,
    answered: Option<String>,
    speed_retry: f64,
    speed_wait_logged: Option<String>,
    q: String,
    qr: u32,
    dq: String,
    idle_note: Option<String>,
    seen_iface: bool,
    last_diag: Diag,
    /// Radios the watcher itself put on each saved network's keep-off list, by network id.
    keep_off_added: BTreeMap<String, BTreeSet<Bssid>>,
    /// After a card reset: the network whose return calls for `Card::after_reset`.
    after_reset_due: Option<Option<String>>,
    groups: Groups,
}

impl Engine {
    /// Builds an engine from settings and the outside world.
    pub fn new(cfg: Settings, parts: Parts) -> Engine {
        let now = parts.clock.mono();
        let groups = Groups::new(now);
        let mut wifi = parts.wifi;
        let caps = wifi.caps();
        Engine {
            cfg,
            wifi,
            net: parts.net,
            card: parts.card,
            speed: parts.speed,
            clock: parts.clock,
            log: parts.log,
            db: parts.db,
            st: parts.state,
            caps,
            caps_line: None,
            caps_checked: now,
            n: 0,
            miss: 0,
            bucket: 0,
            clean: 0,
            hold: 0,
            lastb: None,
            last_ssid: None,
            since: 0,
            surveyed: false,
            ncand: 2,
            heard: None,
            wake: 0,
            txh: VecDeque::new(),
            sp_back: 0,
            sp_back_t: 0.0,
            notup: 0,
            notup_rc: 0,
            last_choose: now,
            probe: Probe::Icmp,
            probe_net: None,
            answered: None,
            speed_retry: 0.0,
            speed_wait_logged: None,
            q: String::new(),
            qr: 0,
            dq: String::new(),
            idle_note: None,
            seen_iface: false,
            last_diag: Diag::None,
            keep_off_added: BTreeMap::new(),
            after_reset_due: None,
            groups,
        }
    }

    /// Runs the watcher until a stop is asked for: start, ticks, then cleanup.
    pub fn run(&mut self) {
        self.start();
        while !self.clock.stopping() {
            self.tick();
        }
        self.stop();
    }

    /// What happens once at start: the "started" line, what is watched with what, which
    /// features are off, finishing a reset cut off halfway, and the name-group check.
    pub fn start(&mut self) {
        self.log("started");
        self.log(&format!("watching {} with {}", self.card.iface(), self.wifi.name()));
        self.log_caps();
        if !self.speed.available() && self.cfg.speedn >= 2 {
            self.log("the speed check is off: curl was not found");
        }
        if let Some(marker) = self.st.reset_marker.clone() {
            let out = self.card.finish_reset(&marker);
            self.log(&format!("finishing an interrupted reset: {out}"));
            self.clear_reset_marker();
        }
        self.groups_start();
    }

    /// One pass of the loop (about 2 s of wall time when all is well).
    pub fn tick(&mut self) {
        self.n += 1;
        if self.clock.take_jump() {
            self.on_resume();
        }
        self.refresh_caps();
        let link = self.wifi.link();
        // A card that dies before its first connection was still seen.
        self.seen_iface |= link.state != LinkState::NoInterface;
        if !link.connected() {
            self.not_connected(&link);
            self.clock.sleep(2.0);
            return;
        }
        self.idle_note = None;
        self.clear_reset_marker();
        self.notup = 0;
        self.notup_rc = 0;
        self.repair_after_reset(&link);
        if link.ssid != self.probe_net {
            self.probe = Probe::Icmp;
            self.probe_net = link.ssid.clone();
            self.hold = 0; // a pause earned on another network says nothing about this one
        }
        let b = link.bssid.clone();
        if b != self.lastb || link.ssid != self.last_ssid {
            self.lastb = b.clone();
            self.last_ssid = link.ssid.clone();
            self.since = self.n;
            self.surveyed = false;
            self.bucket = 0;
            self.miss = 0;
            self.clean = 0;
        }
        if self.n % 5 == 1 {
            self.sync_keep_off();
        }
        if self.up() {
            self.miss = 0;
            self.bucket = self.bucket.saturating_sub(1);
            self.clean += 1;
            if self.clean == self.cfg.clean
                && let Some(b) = &b
            {
                self.forget(b);
            }
        } else {
            self.miss += 1;
            self.bucket += 4;
            self.clean = 0;
        }
        self.tx_sample();
        if self.hold > 0 {
            self.hold -= 1;
            if self.hold == 0 {
                // Pings missed while nobody was to blame must not be held against the radio.
                self.miss = 0;
                self.bucket = 0;
            }
        } else if self.miss >= 4 {
            self.trouble(true);
            self.miss = 0;
        } else if self.bucket >= 24 {
            self.trouble(false);
            self.bucket = 0;
        } else if !self.surveyed {
            // A new connection: nothing else until its first look or speed check
            // (otherwise a due weak-signal look runs first and the speed check never runs).
            if self.n - self.since >= 5 {
                self.after_connect();
            }
        } else if self.clock.mono() - self.last_choose >= self.look_every() {
            self.periodic_look(b.as_ref());
        }
        self.groups_tick();
        self.clock.sleep(2.0);
    }

    /// Cleanup when stopping: radios the watcher put on keep-off lists are taken off (another program saving
    /// the stack's config must not write them to disk forever).
    pub fn stop(&mut self) {
        for id in self.keep_off_added.keys().cloned().collect::<Vec<_>>() {
            let own = self.user_keep_off(&id);
            if self.wifi.keep_off(&id).len() != own.len() {
                self.wifi.set_keep_off(&id, &own);
            }
        }
        self.keep_off_added.clear();
        self.log("stopped");
    }

    /// Runs one router + internet test and returns (rc, sentence): 0 link works, 1 the radio is
    /// bad, 2 router fine but no internet. Used by `netwatcher diagnose`.
    pub fn diagnose_once(&mut self) -> (u8, String) {
        let rc = self.qtest();
        (rc, self.q.clone())
    }

    /// The failed-radio DB (for tests and `status`).
    pub fn db(&self) -> &FailedRadios {
        &self.db
    }

    /// The persistent state (for tests).
    pub fn state(&self) -> &State {
        &self.st
    }

    // ---- helpers shared by the steps ----

    /// Writes a log line stamped with the clock's wall time.
    fn log(&self, msg: &str) {
        self.log.log(self.clock.wall(), msg);
    }

    /// Logs a waiting state once until the state changes (no line every 2 s).
    fn idle(&mut self, msg: &str) {
        if self.idle_note.as_deref() != Some(msg) {
            self.log(msg);
            self.idle_note = Some(msg.to_string());
        }
    }

    /// Seconds between looks: LOOK, or LOOK1 when the network has one radio.
    fn look_every(&self) -> f64 {
        if self.ncand <= 1 { self.cfg.look1 } else { self.cfg.look }
    }

    /// The periodic look while the signal is weak; on the speed check's pick there is no
    /// hunting for signal.
    fn periodic_look(&mut self, b: Option<&Bssid>) {
        if !self.caps.can_choose() {
            self.last_choose = self.clock.mono();
            if self.wifi.signal().is_some_and(|lvl| lvl < self.cfg.good) {
                self.count_radios();
            }
            return;
        }
        let on_pick = b.is_some() && b.map(|x| x.as_str()) == self.st.sp_win.as_deref();
        if on_pick {
            self.last_choose = self.clock.mono();
            return;
        }
        if let Some(lvl) = self.wifi.signal()
            && lvl < self.cfg.good
        {
            self.choose(&format!("weak signal ({lvl} dBm)"), false);
        }
    }

    /// The not-connected branch: wait quietly when the user (or no interface) is the reason;
    /// otherwise reconnect after NOTUP s, and check the card when reconnecting did not help.
    fn not_connected(&mut self, link: &Link) {
        if link.state == LinkState::NoInterface && !self.seen_iface {
            self.idle("no Wi-Fi interface yet: waiting for one");
            return;
        }
        if link.state == LinkState::RadioOff || self.card.radio_off() {
            self.notup = 0;
            self.idle("the Wi-Fi is switched off: waiting, no reconnect or reset");
            return;
        }
        if link.state == LinkState::UserDisconnected {
            self.notup = 0;
            self.idle("the Wi-Fi was disconnected on purpose: waiting");
            return;
        }
        self.miss = 0;
        self.notup += 2;
        if self.notup < self.cfg.notup {
            return;
        }
        let notup = self.cfg.notup;
        if self.notup_rc >= 1
            && self.drv_check(&format!(
                "not connected for {} s, reconnecting did not help",
                (self.notup_rc + 1) * notup
            ))
        {
            self.notup_rc = 0;
        } else if self.called_off() {
            // Switched off, disconnected on purpose or stopped during the card check: no reconnect.
        } else if self.caps.self_joins && !self.caps.user_disconnect && link.state != LinkState::NoInterface {
            let who = self.wifi.daemon_name();
            self.log(&format!("not connected for {notup} s: {who} reconnects by itself, not interfering"));
            self.notup_rc += 1;
        } else {
            self.log(&format!("not connected for {notup} s: reconnecting"));
            self.wifi.reconnect();
            self.notup_rc += 1;
        }
        self.notup = 0;
    }

    /// After sleep/resume or a clock jump: the link counts as new and old scan figures are void.
    fn on_resume(&mut self) {
        self.wake += 1;
        self.lastb = None;
        self.last_ssid = None;
        self.since = self.n;
        self.surveyed = false;
        self.miss = 0;
        self.bucket = 0;
        self.hold = 0;
        self.notup = 0;
        self.notup_rc = 0;
        self.txh.clear();
        self.groups_resume();
        self.log("the clock jumped or the machine slept: the connection counts as new");
    }

    /// Re-reads capabilities every 10 min and logs when the set of features off changes.
    fn refresh_caps(&mut self) {
        let now = self.clock.mono();
        if now - self.caps_checked < CAPS_EVERY {
            return;
        }
        self.caps_checked = now;
        self.caps = self.wifi.caps();
        self.log_caps();
    }

    /// Logs the "features off" sentence when it differs from the last one logged.
    fn log_caps(&mut self) {
        let line = self.caps.off_sentence().unwrap_or_else(|| "all features on".to_string());
        if self.caps_line.as_deref() != Some(&line) {
            self.log(&line);
            self.caps_line = Some(line);
        }
    }

    /// True when connected to a network name other than `name`: someone else changed it
    /// (the user, or a name-group switch). A hidden name counts as "".
    fn moved_away(&mut self, name: &str) -> bool {
        let l = self.wifi.link();
        l.connected() && l.ssid.as_deref().unwrap_or("") != name
    }

    /// True when a step under way must end without touching the Wi-Fi: the watcher is stopping,
    /// or the user switched the Wi-Fi off or disconnected on purpose meanwhile.
    fn called_off(&mut self) -> bool {
        if self.clock.stopping() {
            return true;
        }
        let l = self.wifi.link();
        matches!(l.state, LinkState::UserDisconnected | LinkState::RadioOff)
            || (!l.connected() && self.card.radio_off())
    }

    /// True when what a step on network `name` just measured says nothing about its radio: the
    /// step was called off, or the laptop is on another network now.
    fn interrupted(&mut self, name: &str) -> bool {
        self.called_off() || self.moved_away(name)
    }

    /// After a look: the radio in use counts as looked at, unless the network name changed to
    /// something other than `name` meanwhile (then that connection is new).
    fn settle(&mut self, name: Option<&str>) {
        let moved = match name {
            Some(n) => self.moved_away(n),
            None => false,
        };
        if moved {
            self.lastb = None;
            self.last_ssid = None;
            self.surveyed = false;
        } else {
            let l = self.wifi.link();
            self.lastb = l.bssid;
            self.last_ssid = l.ssid;
            self.surveyed = true;
        }
        self.since = self.n;
        self.bucket = 0;
        self.miss = 0;
        self.clean = 0;
    }

    /// Records a failure of radio `b` (when radios are identifiable) and logs it.
    fn fail(&mut self, b: &Bssid, why: &str) {
        if !self.caps.bssid {
            return;
        }
        let (fails, secs) = self.db.fail(b.as_str(), why, self.clock.wall());
        self.log(&format!("radio {b} failed ({why}), time {fails}: left alone for {} min", secs / 60));
    }

    /// Erases radio `b`'s failures after 10 clean minutes on it.
    fn forget(&mut self, b: &Bssid) {
        if self.db.forget(b.as_str()) {
            self.log(&format!("radio {b}: 10 clean minutes, its failures are forgotten"));
        }
    }

    /// Records a tx-byte sample (the last 6 are kept, about 10 s).
    fn tx_sample(&mut self) {
        // Without a reading there is no sample: a 0 would make the next one look like a huge upload.
        let Some(bytes) = self.net.tx_bytes() else { return };
        self.txh.push_back((self.clock.mono(), bytes));
        while self.txh.len() > 6 {
            self.txh.pop_front();
        }
    }

    /// Bytes per second sent over the kept samples (0 with fewer than 2, or a counter reset).
    fn tx_rate(&self) -> u64 {
        tx_rate(&self.txh)
    }

    /// Radios heard by a recent look in this wake period (0 when none is valid).
    fn heard_recent(&self) -> usize {
        match self.heard {
            Some(h) if h.wake == self.wake && self.clock.mono() - h.at <= HEARD_VALID => h.count,
            _ => 0,
        }
    }

    /// On stacks that cannot choose radios: scans only to record how many are heard, so the card
    /// check can still notice a card that suddenly hears nothing.
    fn count_radios(&mut self) {
        if !self.caps.scan {
            return;
        }
        let mark = self.wifi.scan_mark();
        if self.wifi.scan() != ScanOutcome::Started {
            return;
        }
        self.clock.sleep(self.cfg.scanwait);
        let count = self.wifi.heard_since(mark);
        if count > 0 {
            self.heard = Some(Heard { count, at: self.clock.mono(), wake: self.wake });
        }
    }

    /// Records how many radios (of any name) the last look heard.
    fn note_heard(&mut self) {
        let k = self.wifi.radios().len();
        if k > 0 {
            self.heard = Some(Heard { count: k, at: self.clock.mono(), wake: self.wake });
        }
    }
}

/// Bytes per second between the first and last sample; 0 with fewer than two samples or when
/// the counter went backwards.
fn tx_rate(samples: &VecDeque<(f64, u64)>) -> u64 {
    let (Some(first), Some(last)) = (samples.front(), samples.back()) else { return 0 };
    if samples.len() < 2 {
        return 0;
    }
    let t = last.0 - first.0;
    if t > 0.0 && last.1 >= first.1 { ((last.1 - first.1) as f64 / t) as u64 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod tx_rate_window {
        use super::*;

        #[test]
        fn it_is_zero_with_fewer_than_two_samples() {
            let mut s = VecDeque::new();
            assert_eq!(tx_rate(&s), 0);
            s.push_back((0.0, 100));
            assert_eq!(tx_rate(&s), 0);
        }

        #[test]
        fn it_divides_bytes_by_seconds() {
            let s: VecDeque<(f64, u64)> = [(0.0, 0), (5.0, 30_000), (10.0, 61_440)].into_iter().collect();
            assert_eq!(tx_rate(&s), 6144);
        }

        #[test]
        fn it_is_zero_when_the_counter_went_backwards() {
            let s: VecDeque<(f64, u64)> = [(0.0, 9_000), (10.0, 10)].into_iter().collect();
            assert_eq!(tx_rate(&s), 0);
        }
    }
}
