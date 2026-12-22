//! Who is at fault: the per-tick probe (`up`), the router + internet test (`qtest`) and the
//! reaction to trouble (`trouble`).
//!
//! Rules carried over from the original watcher, with the incidents that shaped them:
//! - The internet answering means the link works, whatever the router does with pings (one
//!   guest network's router ignored all 15 pings while the internet answered, and a working radio was
//!   blamed and left for a much slower one).
//! - Router answers, internet does not: the network beyond the router is down; nobody is blamed.
//! - Lost pings while the laptop itself sends a lot, with the router still answering some, are a
//!   full upload on a capped network, not a bad radio.
//!
//! Additions for machines other than the original one: a network that blocks ping is checked with
//! TCP, and a VPN that lets traffic out only through itself is checked through the default route,
//! each switched on per network and logged once.

use super::{Diag, Engine, Probe};

impl Engine {
    /// One probe of "the internet" in the way that works on this network.
    ///
    /// Output: true when it answered. An ICMP or default-route answer also marks the network as
    /// one where the internet has answered (which opens its speed check).
    pub(super) fn up(&mut self) -> bool {
        let target = self.cfg.ping;
        let ok = match self.probe {
            Probe::Icmp => self.net.ping(target, 2.0),
            Probe::Tcp => self.net.tcp_check(target, self.cfg.tcp_port, 2.0),
            Probe::Route => self.net.ping_default_route(target, 2.0),
        };
        if ok && self.probe != Probe::Tcp {
            self.answered = self.probe_net.clone();
        }
        ok
    }

    /// The router + internet test: 15 quick pings to the router, then the internet.
    ///
    /// Output: 0 the link works, 1 the radio is bad, 2 router fine but no internet. Sets `q`
    /// (what was measured, for the log) and `qr` (router answers).
    pub(super) fn qtest(&mut self) -> u8 {
        self.qr = 0;
        let mut gw = self.net.gateway();
        let mut waited = 0;
        while gw.is_none() && waited < 8 && !self.clock.stopping() {
            self.clock.sleep(1.0);
            waited += 1;
            gw = self.net.gateway();
        }
        let Some(gw) = gw else {
            self.q = "no address".to_string();
            return 1;
        };
        let r = self.net.ping_burst(gw, 15, 0.2, 1.0);
        let mut internet = self.up() || self.up() || self.up();
        if !internet {
            internet = self.confirm_other_ways();
        }
        self.qr = r;
        self.q = format!("router answered {r} of 15, internet {}", if internet { "yes" } else { "no" });
        if internet {
            if r < 14 {
                self.q.push_str(" (the router ignores pings; the link works)");
            }
            return 0;
        }
        if r >= 14 { 2 } else { 1 }
    }

    /// When ping got no answer: tries TCP through Wi-Fi, then ping through the default route
    /// (only when no other physical interface could be carrying it). The first that works
    /// becomes this network's probe, logged once.
    fn confirm_other_ways(&mut self) -> bool {
        let target = self.cfg.ping;
        let name = self.probe_net.clone().unwrap_or_default();
        // The network answers plain ping again (the VPN is gone, or ping is no longer blocked).
        if self.probe != Probe::Icmp && self.net.ping(target, 2.0) {
            self.probe = Probe::Icmp;
            self.answered = self.probe_net.clone();
            return true;
        }
        if self.probe == Probe::Icmp && self.net.tcp_check(target, self.cfg.tcp_port, 2.0) {
            self.probe = Probe::Tcp;
            self.log(&format!(
                "the internet answers TCP but not ping on '{name}': checking with TCP from now on"
            ));
            return true;
        }
        if self.probe != Probe::Route
            && self.net.ping_default_route(target, 2.0)
            && !self.net.other_physical_up()
        {
            self.probe = Probe::Route;
            self.log(&format!(
                "the internet answers only outside the Wi-Fi's own route on '{name}' (a VPN?): checking that way from now on"
            ));
            return true;
        }
        false
    }

    /// Reacts to trouble on the radio in use. `dead` = 4 misses in a row, else flaky.
    ///
    /// Order: diagnose; nobody's fault when the internet beyond a working router is down;
    /// nothing when the pings answer again; a full line when the laptop sends a lot; otherwise
    /// the radio is blamed and a better one tried; failing that, reconnect, then check the card.
    pub(super) fn trouble(&mut self, dead: bool) {
        let link = self.wifi.link();
        if link.connected() && (link.bssid != self.lastb || link.ssid != self.last_ssid) {
            return; // the misses were another radio's: the next tick takes this one as new
        }
        let cur = link.bssid.clone();
        let ssid = link.ssid.clone();
        let name = ssid.clone().unwrap_or_default();
        let busy = self.tx_rate();
        let rc = self.qtest();
        let kind = if dead { "dead" } else { "flaky" };
        let who = cur.as_ref().map(|b| b.to_string()).unwrap_or_else(|| "(radio hidden)".into());
        self.log(&format!(
            "trouble ({kind}) on '{}' {who}: {}; the laptop sent {} KB/s",
            ssid.as_deref().unwrap_or(""),
            self.q,
            busy / 1024
        ));
        let now_on = self.wifi.link();
        if self.interrupted(&name) || (now_on.connected() && now_on.bssid != cur) {
            return; // half of the test was on something else, or on nothing: nobody is blamed
        }
        if rc == 2 {
            self.log("the router answers, the internet does not: not this radio's fault");
            self.last_diag = Diag::Upstream;
            self.hold = 30;
            return;
        }
        if rc == 0 && dead {
            return;
        }
        // Sending a lot while the router still answers some pings: the line is full (an upload
        // on a capped network). A dead radio passes no data and leaves the router silent.
        if busy >= self.cfg.busy && (rc == 0 || self.qr >= 1) {
            self.log(&format!("the laptop was sending {} KB/s: a full line, not the radio", busy / 1024));
            self.last_diag = Diag::FullLine;
            self.hold = 150;
            return;
        }
        self.last_diag = Diag::RadioBad;
        if let Some(b) = &cur {
            self.fail(b, if rc == 1 { "bad-link" } else { "drops" });
        }
        if self.choose("the radio in use is bad", true) {
            return;
        }
        if self.interrupted(&name) {
            return;
        }
        if rc == 0 {
            if let Some(cur) = &cur {
                self.back_to(cur);
                self.settle(Some(&name));
            }
            self.hold = 150; // flaky but alive and nothing else: keep it
            return;
        }
        self.log("nothing else works: reconnecting");
        self.wifi.reconnect();
        self.clock.sleep(12.0);
        if self.called_off() {
            return;
        }
        if self.up() || self.up() {
            let b = self.wifi.link().bssid.map(|b| b.to_string()).unwrap_or_default();
            self.log(&format!("reconnected on {b}: internet back"));
        } else {
            self.log("still no internet after reconnecting");
            if !self.drv_check("the Wi-Fi reconnect did not help") {
                self.hold = 30;
            }
        }
        self.settle(ssid.as_deref());
    }
}
