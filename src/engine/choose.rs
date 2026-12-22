//! Moving between radios of the network in use: ranking what is heard (`cands`), moving to one
//! radio and waiting for it (`go`), looking for a better radio (`choose`), and keeping failed
//! radios off the stack's list (`sync_keep_off`).
//!
//! There is no fixed list of good and bad radios. They are ranked by signal,
//! 5 GHz counts BONUS5 dB more, anything below FLOOR is ignored, and a radio must be HYST dB
//! better to be worth a move. Up to 3 are tried; each must pass the router + internet test or it
//! is marked and the next is tried; if none works, the laptop goes back where it was.

use super::Engine;
use crate::types::{Bssid, Radio};

/// A radio worth considering: its score (level plus the 5 GHz bonus) and what was heard.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Cand {
    pub score: i32,
    pub radio: Radio,
}

/// Ranks `radios` of network `ssid`: level ≥ `floor`, score = level (+ `bonus5` above
/// 4900 MHz), best first; ties keep scan order.
///
/// Inputs: scan results, network name, floor (dBm), 5 GHz bonus (dB). Output: candidates.
pub(super) fn rank(radios: &[Radio], ssid: &str, floor: i32, bonus5: i32) -> Vec<Cand> {
    let mut list: Vec<Cand> = radios
        .iter()
        .filter(|r| !r.ssid.is_empty() && r.ssid == ssid && r.level >= floor)
        .map(|r| Cand { score: r.level + if r.freq > 4900 { bonus5 } else { 0 }, radio: r.clone() })
        .collect();
    list.sort_by_key(|c| std::cmp::Reverse(c.score));
    list
}

impl Engine {
    /// Radios of network `ssid` in the last scan, ranked, without those the user keeps off.
    pub(super) fn cands(&mut self, ssid: &str) -> Vec<Cand> {
        let own = self.link_user_keep_off();
        let mut radios = self.wifi.radios();
        radios.retain(|r| !own.contains(&r.bssid));
        rank(&radios, ssid, self.cfg.floor, self.cfg.bonus5)
    }

    /// The part of saved network `id`'s keep-off list that the watcher did not add: the user's own.
    ///
    /// The first time a network is seen, listed radios with a failure on record count as added
    /// by the watcher (a killed watcher could not take them off).
    pub(super) fn user_keep_off(&mut self, id: &str) -> Vec<Bssid> {
        let mut list = self.wifi.keep_off(id);
        let db = &self.db;
        let added = self
            .keep_off_added
            .entry(id.to_string())
            .or_insert_with(|| list.iter().filter(|b| db.fails(b.as_str()) > 0).cloned().collect());
        list.retain(|b| !added.contains(b));
        list
    }

    /// The user's own keep-off list of the network in use (empty without that capability).
    pub(super) fn link_user_keep_off(&mut self) -> Vec<Bssid> {
        if !self.caps.keep_off {
            return Vec::new();
        }
        match self.wifi.link().net_id {
            Some(id) => self.user_keep_off(&id),
            None => Vec::new(),
        }
    }

    /// Moves to radio `target` of the network in use and waits for it.
    ///
    /// Output: true when the laptop is on `target`; false when the radio did not take it.
    pub(super) fn go(&mut self, target: &Bssid) -> bool {
        let link = self.wifi.link();
        if link.bssid.as_ref() == Some(target) {
            return true;
        }
        if self.caps.keep_off
            && let Some(id) = &link.net_id
        {
            let own = self.user_keep_off(id);
            let list: Vec<Bssid> =
                self.wifi.keep_off(id).into_iter().filter(|b| b != target || own.contains(b)).collect();
            self.wifi.set_keep_off(id, &list);
        }
        self.wifi.roam(target);
        for _ in 0..self.caps.steer_timeout.max(1) {
            self.clock.sleep(1.0);
            if self.clock.stopping() {
                return false;
            }
            let l = self.wifi.link();
            if l.connected() && l.bssid.as_ref() == Some(target) {
                return true;
            }
        }
        false
    }

    /// Looks for a better radio of the network in use and moves there when it works.
    ///
    /// Inputs: why (for the log), and `bad` = the radio in use is bad (then any working radio
    /// will do, strongest first). Output: true when it moved.
    pub(super) fn choose(&mut self, why: &str, bad: bool) -> bool {
        let link = self.wifi.link();
        let ssid = link.ssid.clone().unwrap_or_default();
        self.last_choose = self.clock.mono();
        if !self.caps.can_choose() {
            self.count_radios();
            self.settle(Some(&ssid));
            return false;
        }
        let cur = link.bssid.clone();
        let now = self.clock.wall();
        self.wifi.scan();
        self.clock.sleep(self.cfg.scanwait);
        let list = self.cands(&ssid);
        self.ncand = list.len();
        self.note_heard();
        let mut curscore =
            list.iter().find(|c| Some(&c.radio.bssid) == cur.as_ref()).map(|c| c.score).unwrap_or(-200);
        if bad {
            curscore = -200;
        }
        let (mut tries, mut retries) = (0, 0);
        for c in &list {
            let b = &c.radio.bssid;
            if Some(b) == cur.as_ref() {
                if bad {
                    continue;
                }
                break;
            }
            if c.score < curscore + self.cfg.hyst {
                break;
            }
            if self.db.fails(b.as_str()) > 0 {
                if now < self.db.until(b.as_str(), now) {
                    continue; // still left alone
                }
                if retries >= 1 {
                    continue; // one second chance per look
                }
                retries += 1;
            }
            if tries >= 3 || self.interrupted(&ssid) {
                break;
            }
            tries += 1;
            let r = &c.radio;
            self.log(&format!("trying {b} ('{}', {} MHz, {} dBm): {why}", r.ssid, r.freq, r.level));
            if !self.go(b) {
                if self.interrupted(&ssid) {
                    break;
                }
                self.fail(b, "no-connection");
                self.sync_keep_off();
                continue;
            }
            let rc = self.qtest();
            if self.interrupted(&ssid) {
                break;
            }
            if rc == 1 {
                let q = self.q.clone();
                self.log(&format!("{b}: {q}"));
                self.fail(b, "bad-link");
                continue;
            }
            let q = self.q.clone();
            self.log(&format!("now on {b} ('{}', {} MHz, {} dBm): {q}", r.ssid, r.freq, r.level));
            self.settle(Some(&ssid));
            self.sync_keep_off();
            return true;
        }
        if self.clock.stopping() {
            return false;
        }
        self.sync_keep_off();
        if self.moved_away(&ssid) {
            let now_on = self.wifi.link().ssid.unwrap_or_default();
            self.log(&format!("the network changed to '{now_on}' during the look: left as it is"));
        } else if let (false, Some(cur)) = (bad, &cur) {
            self.back_to(cur);
        }
        self.settle(Some(&ssid));
        false
    }

    /// Returns to radio `cur` when a look that found nothing left the laptop elsewhere.
    pub(super) fn back_to(&mut self, cur: &Bssid) {
        let l = self.wifi.link();
        if self.called_off() || (l.connected() && l.bssid.as_ref() == Some(cur)) {
            return;
        }
        self.log(&format!("nothing better works: back to {cur}"));
        if !self.go(cur) && !self.called_off() {
            self.wifi.reconnect();
        }
    }

    /// Puts failed radios on the keep-off list of every saved network with the current name,
    /// except the radio in use. When nothing else of that name is heard, the list is emptied:
    /// a bad radio beats no Wi-Fi. Radios the user listed stay listed.
    pub(super) fn sync_keep_off(&mut self) {
        if !self.caps.keep_off {
            return;
        }
        let link = self.wifi.link();
        let Some(ssid) = link.ssid.clone() else { return };
        let here = link.bssid.as_ref().map(|b| b.as_str().to_string());
        let heard: Vec<String> =
            self.cands(&ssid).into_iter().map(|c| c.radio.bssid.as_str().to_string()).collect();
        let failed = self.db.keep_off_candidates(here.as_deref(), &heard, 20);
        let mut want: Vec<Bssid> = Vec::new();
        if !failed.is_empty() && heard.iter().any(|h| !failed.contains(h)) {
            want = failed.iter().filter_map(|b| Bssid::parse(b)).collect();
            want.sort();
            want.dedup();
        }
        for id in self.wifi.networks_named(&ssid) {
            let own = self.user_keep_off(&id);
            let mut cur = self.wifi.keep_off(&id);
            cur.sort();
            cur.dedup();
            let mut whole = [own.clone(), want.clone()].concat();
            whole.sort();
            whole.dedup();
            let added = want.iter().filter(|b| !own.contains(b)).cloned().collect();
            self.keep_off_added.insert(id.clone(), added);
            if cur == whole {
                continue;
            }
            self.wifi.set_keep_off(&id, &whole);
            let list: Vec<String> = want.iter().map(|b| b.to_string()).collect();
            let shown = if list.is_empty() { "nothing".to_string() } else { list.join(" ") };
            self.log(&format!("network {id} '{ssid}': keeping off: {shown}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn radio(b: &str, ssid: &str, freq: u32, level: i32) -> Radio {
        Radio { bssid: Bssid::parse(b).unwrap(), ssid: ssid.into(), freq, level }
    }

    mod ranking {
        use super::*;

        #[test]
        fn it_adds_the_5ghz_bonus_above_4900_mhz() {
            let got = rank(
                &[radio("02:00:00:00:00:01", "n", 2412, -50), radio("02:00:00:00:00:02", "n", 5180, -55)],
                "n",
                -84,
                10,
            );
            assert_eq!(got[0].radio.bssid.as_str(), "02:00:00:00:00:02");
            assert_eq!(got[0].score, -45);
        }

        #[test]
        fn it_drops_radios_below_the_floor_and_other_names() {
            let got = rank(
                &[
                    radio("02:00:00:00:00:01", "n", 2412, -90),
                    radio("02:00:00:00:00:02", "other", 2412, -40),
                    radio("02:00:00:00:00:03", "", 2412, -40),
                ],
                "n",
                -84,
                10,
            );
            assert!(got.is_empty());
        }

        #[test]
        fn it_keeps_scan_order_on_ties() {
            let got = rank(
                &[radio("02:00:00:00:00:01", "n", 2412, -50), radio("02:00:00:00:00:02", "n", 2437, -50)],
                "n",
                -84,
                10,
            );
            assert_eq!(got[0].radio.bssid.as_str(), "02:00:00:00:00:01");
        }
    }
}
