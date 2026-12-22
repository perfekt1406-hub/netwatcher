//! A fake world for the engine: radios, a router, the internet, a card and a clock, all in
//! virtual time. It implements every platform trait, so the scenario tests run the real engine
//! through hours of Wi-Fi trouble in milliseconds, the same way on every OS.

use std::cell::RefCell;
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use netwatcher::clock::{Clock, JUMP_SLACK};
use netwatcher::config::Settings;
use netwatcher::db::FailedRadios;
use netwatcher::engine::{Engine, Parts};
use netwatcher::logger::{Logger, Sink};
use netwatcher::platform::{Card, Net, SpeedTest, Wifi};
use netwatcher::state::State;
use netwatcher::types::{Bssid, Caps, Link, LinkState, Radio, ScanOutcome};

/// Lab radios: A and B serve MAIN, C serves OTHER, HOT is a one-radio hotspot.
pub const A: &str = "02:00:00:00:01:00";
pub const B: &str = "02:00:00:00:02:00";
pub const C: &str = "02:00:00:00:03:00";
pub const HOT: &str = "02:00:00:00:04:00";
pub const MAIN: &str = "lab-main";
pub const OTHER: &str = "lab other name";
pub const HOTSPOT: &str = "lab-hotspot";

/// One access point.
pub struct Ap {
    pub bssid: String,
    pub ssid: String,
    pub freq: u32,
    pub level: i32,
    /// Passes traffic (false: joins, but nothing answers).
    pub alive: bool,
    /// Refuses the laptop.
    pub deny: bool,
    /// On the air.
    pub on_air: bool,
}

type Event = Box<dyn FnOnce(&mut World)>;

/// The whole fake world. Tests change its fields directly or through scheduled events.
pub struct World {
    pub mono: f64,
    pub wall: i64,
    wall_frac: f64,
    jumped: bool,
    pub aps: Vec<Ap>,
    on: Option<String>,
    want: String,
    pending: Option<(f64, Option<String>)>,
    pub saved: Vec<String>,
    pub keep_off: HashMap<String, Vec<Bssid>>,
    pub caps: Caps,
    /// The network name shows even on a stack that hides the radio.
    pub name_visible: bool,
    pub upstream: bool,
    pub router_ignores: bool,
    pub icmp_blocked: bool,
    pub https_ok: bool,
    pub half_loss: bool,
    loss_n: u32,
    /// Traffic bound to the Wi-Fi interface is dropped (kill-switch VPN).
    pub bound_blocked: bool,
    pub ethernet_up: bool,
    /// Ethernet has a link but no internet behind it.
    pub ethernet_dead: bool,
    pub tx_rate: f64,
    pub tx: f64,
    /// The byte counter cannot be read.
    pub tx_hidden: bool,
    pub iface_present: bool,
    pub radio_off: bool,
    pub user_disconnected: bool,
    pub scan_refused: bool,
    pub scan_busy: bool,
    /// Scans run but hear nothing.
    pub deaf: bool,
    pub route_lost: bool,
    results: Vec<Radio>,
    pub scans: u64,
    /// When the scan under way delivers its results.
    scan_done: Option<f64>,
    pub kernel: Vec<(f64, String)>,
    pub resets: Vec<u8>,
    pub on_reset: Option<fn(&mut World)>,
    pub finished: Vec<String>,
    pub reconnects: u32,
    /// Connect commands sent while the user had disconnected on purpose.
    pub overruled: u32,
    /// The watcher was asked to stop.
    pub stopping: bool,
    pub switch_fails: bool,
    pub speeds: HashMap<String, (u64, u64)>,
    pub tested: Vec<String>,
    events: Vec<(f64, Event)>,
}

impl World {
    /// The standard lab: A, B (MAIN), C (OTHER) and HOT, all at full power and working.
    pub fn new() -> World {
        let ap = |b: &str, s: &str, f: u32| Ap {
            bssid: b.into(),
            ssid: s.into(),
            freq: f,
            level: -27,
            alive: true,
            deny: false,
            on_air: true,
        };
        World {
            mono: 0.0,
            wall: 1_800_000_000,
            wall_frac: 0.0,
            jumped: false,
            aps: vec![ap(A, MAIN, 2412), ap(B, MAIN, 2437), ap(C, OTHER, 2462), ap(HOT, HOTSPOT, 2422)],
            on: None,
            want: String::new(),
            pending: None,
            saved: vec![MAIN.into(), OTHER.into(), HOTSPOT.into()],
            keep_off: HashMap::new(),
            caps: Caps::full(),
            name_visible: false,
            upstream: true,
            router_ignores: false,
            icmp_blocked: false,
            https_ok: true,
            half_loss: false,
            loss_n: 0,
            bound_blocked: false,
            ethernet_up: false,
            ethernet_dead: false,
            tx_rate: 0.0,
            tx: 0.0,
            tx_hidden: false,
            iface_present: true,
            radio_off: false,
            user_disconnected: false,
            scan_refused: false,
            scan_busy: false,
            deaf: false,
            route_lost: false,
            results: Vec::new(),
            scans: 0,
            scan_done: None,
            kernel: Vec::new(),
            resets: Vec::new(),
            on_reset: None,
            finished: Vec::new(),
            reconnects: 0,
            overruled: 0,
            stopping: false,
            switch_fails: false,
            speeds: HashMap::new(),
            tested: Vec::new(),
            events: Vec::new(),
        }
    }

    /// The access point with this address.
    pub fn ap(&mut self, bssid: &str) -> &mut Ap {
        self.aps.iter_mut().find(|a| a.bssid == bssid).expect("known radio")
    }

    /// Sets signal levels, in dBm.
    pub fn levels(&mut self, list: &[(&str, i32)]) {
        for (b, l) in list {
            self.ap(b).level = *l;
        }
    }

    /// Puts the laptop on a radio at once (the user, the OS or the test setup did it).
    pub fn join(&mut self, bssid: &str) {
        self.want = self.ap(bssid).ssid.clone();
        self.on = Some(bssid.to_string());
        self.pending = None;
        self.rescan();
    }

    /// The radio in use, if connected.
    pub fn on(&self) -> Option<&str> {
        if self.linkable() { self.on.as_deref() } else { None }
    }

    /// Runs `f` at `secs` from now.
    pub fn after(&mut self, secs: f64, f: impl FnOnce(&mut World) + 'static) {
        self.events.push((self.mono + secs, Box::new(f)));
    }

    fn linkable(&self) -> bool {
        self.iface_present && !self.radio_off && !self.user_disconnected
    }

    fn rescan(&mut self) {
        self.results = self
            .aps
            .iter()
            .filter(|a| a.on_air && !self.deaf)
            .map(|a| Radio {
                bssid: Bssid::parse(&a.bssid).unwrap(),
                ssid: a.ssid.clone(),
                freq: a.freq,
                level: a.level,
            })
            .collect();
        self.scans += 1;
    }

    /// The radio the stack would pick itself: strongest of the wanted name that is on the air,
    /// lets the laptop in and is not on the keep-off list.
    fn pick(&self) -> Option<String> {
        let off = self.keep_off.get(&self.want);
        self.aps
            .iter()
            .filter(|a| a.on_air && !a.deny && a.ssid == self.want)
            .filter(|a| !off.is_some_and(|l| l.iter().any(|b| b.as_str() == a.bssid)))
            .max_by_key(|a| a.level)
            .map(|a| a.bssid.clone())
    }

    fn accepts(&self, b: &str) -> bool {
        self.aps.iter().any(|a| a.bssid == b && a.on_air && !a.deny)
    }

    fn step(&mut self, dt: f64) {
        self.mono += dt;
        self.wall_frac += dt;
        let whole = self.wall_frac.floor();
        self.wall += whole as i64;
        self.wall_frac -= whole;
        self.tx += self.tx_rate * dt;
        if self.scan_done.is_some_and(|at| self.mono + 1e-9 >= at) {
            self.scan_done = None;
            self.rescan();
        }
        if !self.linkable() {
            self.on = None;
            self.pending = None;
            return;
        }
        if let Some(b) = self.on.clone()
            && !self.accepts(&b)
        {
            self.on = None;
        }
        if self.on.is_none() && self.pending.is_none() {
            self.pending = Some((self.mono + 1.5, None));
        }
        if let Some((at, target)) = self.pending.clone()
            && self.mono + 1e-9 >= at
        {
            self.pending = None;
            self.on = target.filter(|t| self.accepts(t)).or_else(|| self.pick());
        }
    }

    /// Advances virtual time, firing scheduled events and finishing associations on the way.
    pub fn advance(&mut self, dt: f64) {
        let end = self.mono + dt;
        self.advance_while(end, |_| true);
    }

    /// Advances virtual time to `end`, or until `go_on` says no.
    fn advance_while(&mut self, end: f64, go_on: impl Fn(&World) -> bool) {
        while self.mono < end - 1e-9 && go_on(self) {
            let next_event = self.events.iter().map(|e| e.0).fold(f64::INFINITY, f64::min);
            let to = end.min(self.mono + 0.5).min(next_event.max(self.mono));
            self.step(to - self.mono);
            while let Some(i) = self.events.iter().position(|e| e.0 <= self.mono + 1e-9) {
                let (_, f) = self.events.remove(i);
                f(self);
            }
        }
    }

    /// True when traffic gets from the laptop through the radio in use.
    fn passes(&self) -> bool {
        let Some(b) = self.on() else { return false };
        !self.route_lost && self.aps.iter().any(|a| a.bssid == b && a.alive)
    }

    fn answer(&mut self, ok: bool, timeout: f64) -> bool {
        self.advance(if ok { 0.01 } else { timeout });
        ok
    }
}

/// A shared handle to the world; one clone per trait object.
#[derive(Clone)]
pub struct Sim(pub Rc<RefCell<World>>);

impl Clock for Sim {
    fn wall(&self) -> i64 {
        self.0.borrow().wall
    }
    fn mono(&self) -> f64 {
        self.0.borrow().mono
    }
    fn sleep(&self, secs: f64) {
        let mut w = self.0.borrow_mut();
        let before = w.wall;
        let end = w.mono + secs;
        w.advance_while(end, |w| !w.stopping); // a stop ends a sleep early, like the real clock
        if !w.stopping && ((w.wall - before) as f64 - secs).abs() > JUMP_SLACK {
            w.jumped = true;
        }
    }
    fn stopping(&self) -> bool {
        self.0.borrow().stopping
    }
    fn take_jump(&self) -> bool {
        std::mem::take(&mut self.0.borrow_mut().jumped)
    }
}

impl Wifi for Sim {
    fn name(&self) -> String {
        "the lab stack".into()
    }
    fn caps(&mut self) -> Caps {
        self.0.borrow().caps.clone()
    }
    fn link(&mut self) -> Link {
        let w = self.0.borrow();
        if !w.iface_present {
            return Link::bare(LinkState::NoInterface);
        }
        if w.user_disconnected && w.caps.user_disconnect {
            return Link::bare(LinkState::UserDisconnected);
        }
        let Some(ap) = w.on().and_then(|b| w.aps.iter().find(|a| a.bssid == b)) else {
            return Link::bare(LinkState::Disconnected);
        };
        if !w.caps.bssid {
            // ConnMan shows the name even though it has no radio identity to offer.
            let ssid = w.name_visible.then(|| ap.ssid.clone());
            return Link { ssid, ..Link::bare(LinkState::Connected) };
        }
        Link {
            state: LinkState::Connected,
            ssid: Some(ap.ssid.clone()),
            bssid: Bssid::parse(&ap.bssid),
            freq: ap.freq,
            net_id: Some(ap.ssid.clone()),
        }
    }
    fn signal(&mut self) -> Option<i32> {
        let w = self.0.borrow();
        let b = w.on()?;
        w.aps.iter().find(|a| a.bssid == b).map(|a| a.level)
    }
    fn scan(&mut self) -> ScanOutcome {
        let mut w = self.0.borrow_mut();
        if w.scan_refused || !w.iface_present {
            return ScanOutcome::Refused("FAIL".into());
        }
        if w.scan_busy {
            return ScanOutcome::Busy;
        }
        w.scan_done = Some(w.mono + 2.0);
        ScanOutcome::Started
    }
    fn radios(&mut self) -> Vec<Radio> {
        let w = self.0.borrow();
        if w.caps.list_radios { w.results.clone() } else { Vec::new() }
    }
    fn scan_mark(&mut self) -> u64 {
        self.0.borrow().scans
    }
    fn heard_since(&mut self, mark: u64) -> usize {
        let w = self.0.borrow();
        if w.scans > mark { w.results.len() } else { 0 }
    }
    fn roam(&mut self, bssid: &Bssid) -> bool {
        let mut w = self.0.borrow_mut();
        assert!(w.caps.steer, "the engine steered a stack that cannot");
        w.overruled += u32::from(w.user_disconnected);
        w.on = None;
        let at = w.mono + 1.0;
        w.pending = Some((at, Some(bssid.to_string())));
        true
    }
    fn networks_named(&mut self, ssid: &str) -> Vec<String> {
        self.0.borrow().saved.iter().filter(|s| *s == ssid).cloned().collect()
    }
    fn keep_off(&mut self, id: &str) -> Vec<Bssid> {
        self.0.borrow().keep_off.get(id).cloned().unwrap_or_default()
    }
    fn set_keep_off(&mut self, id: &str, list: &[Bssid]) -> bool {
        let mut w = self.0.borrow_mut();
        assert!(w.caps.keep_off, "the engine set a keep-off list on a stack without one");
        w.keep_off.insert(id.into(), list.to_vec());
        true
    }
    fn reconnect(&mut self) {
        let mut w = self.0.borrow_mut();
        w.reconnects += 1;
        w.overruled += u32::from(w.user_disconnected);
        w.on = None;
        let at = w.mono + 1.5;
        w.pending = Some((at, None));
    }
    fn daemon_alive(&mut self) -> bool {
        true
    }
    fn daemon_name(&self) -> String {
        "the lab daemon".into()
    }
    fn switch_network(&mut self, ssid: &str) -> bool {
        let mut w = self.0.borrow_mut();
        if w.switch_fails {
            return false;
        }
        w.overruled += u32::from(w.user_disconnected);
        w.want = ssid.into();
        w.on = None;
        let at = w.mono + 1.5;
        w.pending = Some((at, None));
        true
    }
    fn saved_names(&mut self) -> Vec<String> {
        self.0.borrow().saved.clone()
    }
}

impl Net for Sim {
    fn ping(&mut self, _target: Ipv4Addr, timeout: f64) -> bool {
        let mut w = self.0.borrow_mut();
        let mut ok = w.passes() && w.upstream && !w.icmp_blocked && !w.bound_blocked;
        if w.half_loss {
            w.loss_n += 1;
            ok = ok && w.loss_n.is_multiple_of(2);
        }
        w.answer(ok, timeout)
    }
    fn ping_burst(&mut self, _target: Ipv4Addr, count: u32, interval: f64, wait: f64) -> u32 {
        let mut w = self.0.borrow_mut();
        let mut answers = 0;
        for _ in 0..count {
            answers += u32::from(w.passes() && !w.router_ignores && !w.bound_blocked);
            w.advance(interval);
        }
        w.advance(wait);
        answers
    }
    fn tcp_check(&mut self, _target: Ipv4Addr, _port: u16, timeout: f64) -> bool {
        let mut w = self.0.borrow_mut();
        let ok = w.passes() && w.upstream && !w.bound_blocked;
        w.answer(ok, timeout)
    }
    fn ping_default_route(&mut self, _target: Ipv4Addr, timeout: f64) -> bool {
        let mut w = self.0.borrow_mut();
        let ok = if w.ethernet_up { !w.ethernet_dead } else { w.passes() && w.upstream && !w.icmp_blocked };
        w.answer(ok, timeout)
    }
    fn other_physical_up(&mut self) -> bool {
        self.0.borrow().ethernet_up
    }
    fn gateway(&mut self) -> Option<Ipv4Addr> {
        let w = self.0.borrow();
        (w.on().is_some() && !w.route_lost).then_some(Ipv4Addr::new(192, 168, 1, 1))
    }
    fn tx_bytes(&mut self) -> Option<u64> {
        let w = self.0.borrow();
        (!w.tx_hidden).then_some(w.tx as u64)
    }
}

impl Card for Sim {
    fn present(&mut self) -> bool {
        self.0.borrow().iface_present
    }
    fn iface(&self) -> String {
        "wlant".into()
    }
    fn radio_off(&mut self) -> bool {
        self.0.borrow().radio_off
    }
    fn kernel_errors(&mut self, window: f64) -> Option<(u32, String)> {
        let w = self.0.borrow();
        let hits: Vec<&String> = w.kernel.iter().filter(|k| k.0 >= w.mono - window).map(|k| &k.1).collect();
        Some((hits.len() as u32, hits.last().map(|s| s.to_string()).unwrap_or_default()))
    }
    fn reset(&mut self, level: u8) -> String {
        let mut w = self.0.borrow_mut();
        w.resets.push(level);
        if let Some(fix) = w.on_reset {
            fix(&mut w);
        }
        format!("lab stand-in: level {level} done")
    }
    fn reset_marker(&self, _level: u8) -> String {
        "adapter".into()
    }
    fn finish_reset(&mut self, marker: &str) -> String {
        self.0.borrow_mut().finished.push(marker.into());
        "adapter turned on".into()
    }
    fn after_reset(&mut self) -> Option<String> {
        let mut w = self.0.borrow_mut();
        std::mem::take(&mut w.route_lost)
            .then(|| "the default route was lost in the reset: put back".to_string())
    }
}

impl SpeedTest for Sim {
    fn run(&mut self) -> (u64, u64) {
        let mut w = self.0.borrow_mut();
        let b = w.on().unwrap_or("").to_string();
        w.advance(5.0);
        w.tested.push(b.clone());
        w.speeds.get(&b).copied().unwrap_or((0, 0))
    }
    fn reachable(&mut self) -> bool {
        let mut w = self.0.borrow_mut();
        let ok = w.passes() && w.upstream && w.https_ok;
        w.answer(ok, 4.0)
    }
    fn available(&mut self) -> bool {
        true
    }
}

/// An engine running in a fake world, with its log.
pub struct Rig {
    pub w: Rc<RefCell<World>>,
    pub e: Engine,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Rig {
    /// Settings the lab tests used: good signal −35 dBm, speed check off.
    pub fn settings() -> Settings {
        let mut s = Settings::defaults();
        s.good = -35;
        s.speedn = 0;
        s
    }

    /// Starts an engine in `world` with an empty record and state.
    pub fn start(world: World, cfg: Settings) -> Rig {
        Rig::start_with(world, cfg, FailedRadios::memory(), State::memory())
    }

    /// Starts an engine in `world` with the given failed-radio record and state.
    pub fn start_with(world: World, cfg: Settings, db: FailedRadios, state: State) -> Rig {
        Rig::attach(Rc::new(RefCell::new(world)), cfg, db, state)
    }

    /// Starts an engine in an existing world (a restart of the watcher).
    pub fn attach(w: Rc<RefCell<World>>, cfg: Settings, db: FailedRadios, state: State) -> Rig {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sim = Sim(w.clone());
        let mut e = Engine::new(
            cfg,
            Parts {
                wifi: Box::new(sim.clone()),
                net: Box::new(sim.clone()),
                card: Box::new(sim.clone()),
                speed: Box::new(sim.clone()),
                clock: Box::new(sim),
                log: Logger::new(Sink::Memory(lines.clone())),
                db,
                state,
            },
        );
        e.start();
        Rig { w, e, lines }
    }

    /// Runs for `secs` of virtual time.
    pub fn run_for(&mut self, secs: f64) {
        let end = self.w.borrow().mono + secs;
        while self.w.borrow().mono < end {
            self.e.tick();
        }
    }

    /// Runs until the watcher is asked to stop, then stops it.
    pub fn run_to_stop(&mut self) {
        while !self.w.borrow().stopping {
            self.e.tick();
        }
        self.e.stop();
    }

    /// Runs until the log contains `text`, at most `secs` of virtual time.
    pub fn until(&mut self, text: &str, secs: f64) {
        let end = self.w.borrow().mono + secs;
        while self.count(text) == 0 {
            assert!(self.w.borrow().mono < end, "no {text:?} within {secs} s; log:\n{}", self.log());
            self.e.tick();
        }
    }

    /// The whole log.
    pub fn log(&self) -> String {
        self.lines.lock().unwrap().join("\n")
    }

    /// How many log lines contain `text`.
    pub fn count(&self, text: &str) -> usize {
        self.lines.lock().unwrap().iter().filter(|l| l.contains(text)).count()
    }

    /// Asserts which radio the laptop is on.
    pub fn assert_on(&self, bssid: &str) {
        assert_eq!(self.w.borrow().on(), Some(bssid), "log:\n{}", self.log());
    }

    /// Asserts that no log line contains `text`.
    pub fn assert_never(&self, text: &str) {
        assert_eq!(self.count(text), 0, "unexpected {text:?}; log:\n{}", self.log());
    }

    /// Failures recorded for a radio.
    pub fn fails(&self, bssid: &str) -> u32 {
        self.e.db().fails(bssid)
    }

    /// True when `bssid` is on the keep-off list of network `ssid`.
    pub fn kept_off(&self, ssid: &str, bssid: &str) -> bool {
        self.w.borrow().keep_off.get(ssid).is_some_and(|l| l.iter().any(|b| b.as_str() == bssid))
    }
}
