//! The first look at a new connection (`after_connect`) and the speed check of a newly joined
//! network (`speedcheck`).
//!
//! The strongest radio is not always the fastest: on one guest network the radio the signal
//! ranking chose did 38 KB/s down and under 7 KB/s up, while another did about 230 and 17. The SPEEDN strongest radios not left alone are each tested
//! (move, router + internet test, speed test); the best √(down × up) wins, so uploads count as
//! much as downloads, and becomes the network's pick. When the Wi-Fi wanders off the pick, the
//! watcher goes back (at most 3 times in 30 min) and does not hunt for signal while on it.
//!
//! Additions: the check waits until the internet has really answered on the network (a captive
//! portal must not use it up), names of one name group count as one network, and the pick
//! survives a restart.

use super::Engine;
use crate::types::Bssid;

impl Engine {
    /// About 10 s after the radio changed: the speed check on a network not checked last time,
    /// going back to the pick when the Wi-Fi wandered off it, or a look for a better radio.
    pub(super) fn after_connect(&mut self) {
        let link = self.wifi.link();
        let b = link.bssid.clone();
        let (now, m) = (self.clock.wall(), self.clock.mono());
        if self.cfg.speedn < 2 || !self.caps.can_choose() || !self.speed.available() {
            self.first_look();
            return;
        }
        // The link just dropped: there is no network to check until it is back.
        let Some(ssid) = link.ssid.clone().filter(|_| link.connected()) else { return };
        if self.st.sp_net.as_deref() != Some(ssid.as_str()) {
            if self.same_group(&ssid, self.st.sp_net.clone().as_deref()) {
                self.first_look(); // another name of the same LAN: already checked
                return;
            }
            if !self.speed_gate_open(&ssid) {
                // The gate may never open here (the speed-test host is blocked): a weak radio is
                // still left when a look is due, and the check stays due.
                if self.clock.mono() - self.last_choose >= self.look_every() {
                    self.periodic_look(b.as_ref());
                    self.surveyed = false;
                }
                return;
            }
            self.speedcheck();
            return;
        }
        let win = self.st.sp_win.as_deref().and_then(Bssid::parse);
        if let (Some(w), Some(b)) = (&win, &b)
            && w == b
        {
            self.settle(Some(&ssid)); // on the pick: nothing to look for
            return;
        }
        if let (Some(w), Some(b)) = (win, b) {
            if m - self.sp_back_t >= 1800.0 {
                self.sp_back = 0;
            }
            if self.sp_back >= 3 {
                self.log(&format!(
                    "the Wi-Fi keeps leaving the speed check's pick {w}: not going back again"
                ));
                self.set_pick(None);
            } else if now < self.db.until(w.as_str(), now) {
                self.log(&format!("the speed check's pick {w} is left alone: staying on {b}"));
                self.set_pick(None);
            } else if self.wifi.radios().iter().any(|r| r.bssid == w)
                && !self.link_user_keep_off().contains(&w)
            {
                self.sp_back += 1;
                self.sp_back_t = m;
                self.log(&format!("the Wi-Fi moved to {b}: back to the speed check's pick {w}"));
                if self.go(&w) {
                    let rc = self.qtest();
                    if self.interrupted(&ssid) {
                        self.settle(Some(&ssid));
                        return;
                    }
                    if rc == 1 {
                        let q = self.q.clone();
                        self.log(&format!("{w}: {q}"));
                        self.fail(&w, "bad-link");
                        self.set_pick(None);
                        self.choose("the speed check's pick is bad", true);
                        return;
                    }
                    self.settle(Some(&ssid));
                    self.sync_keep_off();
                    return;
                }
                if self.interrupted(&ssid) {
                    self.settle(Some(&ssid));
                    return;
                }
                self.fail(&w, "no-connection");
                self.set_pick(None);
                self.sync_keep_off();
            }
        }
        self.first_look();
    }

    /// The look for a better radio on a new connection. Without a keep-off list the OS may have
    /// put the laptop on a radio that is being left alone: then any other working radio will do,
    /// at most 3 times in 30 min (the same count as going back to the pick).
    fn first_look(&mut self) {
        let (now, m) = (self.clock.wall(), self.clock.mono());
        let on = self.wifi.link().bssid;
        if m - self.sp_back_t >= 1800.0 {
            self.sp_back = 0;
        }
        if let Some(b) = on
            && self.caps.can_choose()
            && !self.caps.keep_off
            && self.sp_back < 3
            && self.db.left_alone(b.as_str(), now)
        {
            self.sp_back += 1;
            self.sp_back_t = m;
            let ssid = self.wifi.link().ssid.unwrap_or_default();
            if !self.choose("the radio in use is bad", true) && !self.interrupted(&ssid) {
                self.back_to(&b);
                self.settle(Some(&ssid));
            }
            return;
        }
        self.choose("new connection", false);
    }

    /// True once the internet has answered on `ssid` by ping, or an HTTPS request to the
    /// speed-test host completes (checked at most every 30 s). Until then the speed check waits.
    fn speed_gate_open(&mut self, ssid: &str) -> bool {
        if self.answered.as_deref() == Some(ssid) {
            return true;
        }
        let m = self.clock.mono();
        if m < self.speed_retry {
            return false;
        }
        self.speed_retry = m + 30.0;
        if self.speed.reachable() {
            self.answered = Some(ssid.to_string());
            return true;
        }
        if self.speed_wait_logged.as_deref() != Some(ssid) {
            self.log(&format!("speed check of '{ssid}' waits until the internet answers"));
            self.speed_wait_logged = Some(ssid.to_string());
        }
        false
    }

    /// Stores the speed check's pick (or clears it) and saves the state.
    fn set_pick(&mut self, pick: Option<&Bssid>) {
        self.st.sp_win = pick.map(|b| b.to_string());
        self.st.save();
    }

    /// When the network name changed during the speed check of `ssid`: logs it and leaves the new
    /// connection to get its own first look. Also ends the check when it was called off. Either
    /// way `ssid` was not checked, so it stays due. Output: true when the check must end.
    fn speedcheck_moved(&mut self, ssid: &str) -> bool {
        if !self.interrupted(ssid) {
            return false;
        }
        self.st.sp_net = None;
        self.st.save();
        if !self.moved_away(ssid) {
            return true;
        }
        let now_on = self.wifi.link().ssid.unwrap_or_default();
        self.log(&format!("speed check of '{ssid}' stopped: the network changed to '{now_on}'"));
        self.settle(Some(ssid));
        true
    }

    /// Tests the SPEEDN strongest radios of the network in use and keeps the fastest.
    pub(super) fn speedcheck(&mut self) {
        let link = self.wifi.link();
        let ssid = link.ssid.clone().unwrap_or_default();
        self.st.sp_net = Some(ssid.clone());
        self.st.sp_win = None;
        self.st.save();
        self.sp_back = 0;
        self.last_choose = self.clock.mono();
        self.wifi.scan();
        self.clock.sleep(self.cfg.scanwait);
        if self.speedcheck_moved(&ssid) {
            return;
        }
        self.note_heard();
        let now = self.clock.wall();
        let list: Vec<_> = self
            .cands(&ssid)
            .into_iter()
            .filter(|c| !self.db.left_alone(c.radio.bssid.as_str(), now))
            .take(self.cfg.speedn)
            .collect();
        self.ncand = list.len();
        if self.ncand < 2 {
            self.log(&format!("speed check of '{ssid}': {} radio to test, nothing to compare", self.ncand));
            self.first_look();
            return;
        }
        self.log(&format!("speed check of '{ssid}': testing the {} strongest radios", self.ncand));
        let (mut best, mut bestv, mut bestl, mut tried): (Option<Bssid>, i64, String, u32) =
            (None, -1, String::new(), 0);
        for c in &list {
            let (b, r) = (&c.radio.bssid, &c.radio);
            if self.interrupted(&ssid) {
                break;
            }
            if self.wifi.link().bssid.as_ref() != Some(b) && !self.go(b) {
                if self.interrupted(&ssid) {
                    break;
                }
                self.log(&format!("speed check: {b} did not take the laptop"));
                self.fail(b, "no-connection");
                continue;
            }
            let rc = self.qtest();
            if self.interrupted(&ssid) {
                break;
            }
            if rc == 1 {
                let q = self.q.clone();
                self.log(&format!("speed check: {b}: {q}"));
                self.fail(b, "bad-link");
                continue;
            }
            let (d, u) = self.speed.run();
            let v = ((d as f64) * (u as f64)).sqrt() as i64;
            self.log(&format!(
                "speed check: {b} ({} MHz, {} dBm): down {} KB/s, up {} KB/s",
                r.freq,
                r.level,
                d / 1024,
                u / 1024
            ));
            tried += 1;
            if v > bestv {
                best = Some(b.clone());
                bestv = v;
                bestl =
                    format!("{} MHz, {} dBm, down {} KB/s, up {} KB/s", r.freq, r.level, d / 1024, u / 1024);
            }
        }
        if self.speedcheck_moved(&ssid) {
            return;
        }
        let Some(best) = best.filter(|_| bestv > 0) else {
            self.log(&format!("speed check of '{ssid}': no radio moved data; back to signal ranking"));
            self.settle(Some(&ssid));
            self.sync_keep_off();
            self.choose("speed check found nothing", false);
            return;
        };
        let mut pick = Some(best.clone());
        if self.wifi.link().bssid.as_ref() != Some(&best) && !self.go(&best) {
            if self.speedcheck_moved(&ssid) {
                return;
            }
            let on = self.wifi.link().bssid;
            let on_text = on.as_ref().map(|b| b.to_string()).unwrap_or_default();
            self.log(&format!("speed check: could not get back to {best}: staying on {on_text}"));
            self.fail(&best, "no-connection");
            pick = on; // none when the laptop is on no radio right now
            bestl = "the fastest could not be reached again".to_string();
        }
        self.set_pick(pick.as_ref());
        let best = pick.unwrap_or(best);
        self.log(&format!("speed check of '{ssid}': using {best} ({bestl}), {tried} tested"));
        self.settle(Some(&ssid));
        self.sync_keep_off();
    }
}
