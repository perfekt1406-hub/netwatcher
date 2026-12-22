//! `Card` for Linux: is the card there, is its radio switched off, did it log errors, and
//! resetting it (`wifi-driver-reset.sh` of the original watcher, for any card).
//!
//! Two kinds of reset:
//! - `adapter`: the link goes down and up again. Nothing is unloaded, so it suits every card.
//! - `driver`: level 1 unbinds the driver from the card and binds it again, which also works for
//!   drivers built into the kernel; level 2 also takes the card off its bus and detects it again.
//!
//! Taking a link down makes the kernel drop its routes, and simple DHCP clients (udhcpc,
//! ifupdown) do not put the default route back. It is therefore recorded before a reset and
//! restored afterwards. Every step reports a line and a failed step never stops the later ones,
//! because leaving the card half reset is worse than an imperfect reset.

use std::io::{self, Write};
use std::net::Ipv4Addr;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use regex::Regex;

use super::iface::{self, Bus, Device, KernelLinks, LinkControl, Roots, Tracker};
use super::kmsg;
use super::net::{self, DefaultRoute};
use crate::command;
use crate::config::{ResetMode, Settings};
use crate::platform::Card;

/// Seconds to wait for the interface to come back after a driver reset.
const RETURN_WAIT: u64 = 20;
/// Tries to put the card back on its bus and bind its driver.
const REATTACH_TRIES: u32 = 3;
/// Seconds to wait for wpa_supplicant to answer before its service is restarted.
const SUPPLICANT_WAIT: u64 = 10;
/// Separates the fields of a reset marker; it does not occur in interface or sysfs names.
const MARKER_SEPARATOR: char = '|';

/// `Card` over the interface followed by a tracker.
pub struct LinuxCard {
    tracker: Rc<Tracker>,
    links: Box<dyn LinkControl>,
    mode: ResetMode,
    pattern: Option<Regex>,
    /// The default route and the address the interface had before the last reset.
    before: Option<(DefaultRoute, Ipv4Addr)>,
    /// True once the kernel log turned out to be unreadable, so that is said only once.
    log_unreadable: bool,
}

impl LinuxCard {
    /// The card behind the interface `tracker` follows, reset the way `cfg` asks.
    pub fn new(tracker: Rc<Tracker>, cfg: &Settings) -> LinuxCard {
        LinuxCard::with_links(tracker, cfg, Box::new(KernelLinks))
    }

    /// Like `new`, with the interface changes going through `links` (tests pass a recorder).
    fn with_links(tracker: Rc<Tracker>, cfg: &Settings, links: Box<dyn LinkControl>) -> LinuxCard {
        let driver = tracker.device().and_then(|d| d.driver_name());
        let pattern = kmsg::pattern(cfg.drvpat.as_deref(), driver.as_deref());
        LinuxCard { tracker, links, mode: cfg.reset, pattern, before: None, log_unreadable: false }
    }

    /// The device to rebind, when driver resets are asked for and there is one.
    fn driver_target(&self) -> Option<Device> {
        if self.mode == ResetMode::Driver { self.tracker.device() } else { None }
    }

    /// Remembers the default route and address of `name` for `after_reset`. Without a route now,
    /// what an earlier reset remembered stays: that reset may be what lost the route.
    fn remember_route(&mut self, name: &str, steps: &mut Vec<String>) {
        let Some(route) = net::default_route(self.tracker.roots(), name) else { return };
        match self.links.address(name) {
            Ok(address) => self.before = address.map(|a| (route, a)),
            Err(e) => steps.push(format!("could not read the address of {name}: {e}")),
        }
    }

    /// Turns the link off, waits, and turns it on again. Longer at level 2.
    fn reset_adapter(&self, name: &str, level: u8, steps: &mut Vec<String>) {
        let secs = if level >= 2 { 10 } else { 2 };
        if let Err(e) = self.links.set_up(name, false) {
            steps.push(format!("could not turn {name} off: {e}"));
            return;
        }
        self.links.pause(secs);
        if turn_on(self.links.as_ref(), name, steps) {
            steps.push(format!("{name} was turned off for {secs} s and on again"));
        }
    }

    /// Rebinds the driver of `device`; at level 2 also takes the card off its bus and back.
    fn reset_driver(&self, name: &str, device: &Device, level: u8, steps: &mut Vec<String>) {
        let roots = self.tracker.roots();
        steps.push(format!("level {level}, card at {}", iface::file_name(&device.path).unwrap_or_default()));
        let supplicant = supplicant_socket(roots, name).filter(|s| answers(s));
        // A card that is already gone has no link to turn off; the reset is what brings it back.
        if self.tracker.present()
            && let Err(e) = self.links.set_up(name, false)
        {
            steps.push(format!("could not turn {name} off: {e}"));
        }
        unbind(device, steps);
        if level >= 2 {
            detach(device, steps);
        }
        self.links.pause(2);
        reattach(roots, self.links.as_ref(), device, steps);
        let Some(now) = bring_back(roots, self.links.as_ref(), device, name, steps) else { return };
        self.tracker.set(&now);
        if supplicant.is_some() && !process_running(roots, "NetworkManager") {
            self.revive_supplicant(&now, steps);
        }
    }

    /// Restarts a standalone wpa_supplicant that did not survive the reset.
    fn revive_supplicant(&self, name: &str, steps: &mut Vec<String>) {
        let roots = self.tracker.roots();
        for _ in 0..SUPPLICANT_WAIT {
            if supplicant_socket(roots, name).is_some_and(|s| answers(&s)) {
                return;
            }
            self.links.pause(1);
        }
        let Some(argv) = restart_command(roots, name, &unit_enabled) else {
            steps.push("wpa_supplicant does not answer, and no known init system can restart it".into());
            return;
        };
        // command::run: the init system's restart command, without a shell; 30 s at most.
        let out = command::run(&argv, &[], Duration::from_secs(30));
        steps.push(if out.ok {
            "wpa_supplicant did not answer: restarted".to_string()
        } else {
            format!("wpa_supplicant did not answer and could not be restarted: {}", out.text())
        });
    }
}

impl Card for LinuxCard {
    fn present(&mut self) -> bool {
        self.tracker.present()
    }

    fn iface(&self) -> String {
        self.tracker.current()
    }

    fn radio_off(&mut self) -> bool {
        let phy = self.tracker.roots().net_dir(&self.tracker.current()).join("phy80211");
        // No folder means no interface or no switch: neither is "switched off".
        let Ok(entries) = std::fs::read_dir(phy) else { return false };
        entries.flatten().filter(|e| e.file_name().to_string_lossy().starts_with("rfkill")).any(|e| {
            // `soft` is the software switch, `hard` the physical one; 1 means blocked.
            ["soft", "hard"].iter().any(|kind| {
                std::fs::read_to_string(e.path().join(kind)).is_ok_and(|state| state.trim() == "1")
            })
        })
    }

    fn kernel_errors(&mut self, window: f64) -> Option<(u32, String)> {
        match kmsg::errors(self.pattern.as_ref()?, window) {
            Ok(found) => Some(found),
            Err(e) => {
                if !self.log_unreadable {
                    eprintln!("netwatcher: cannot read the kernel log (/dev/kmsg): {e}");
                    self.log_unreadable = true;
                }
                None
            }
        }
    }

    fn reset(&mut self, level: u8) -> String {
        let name = self.tracker.current();
        let mut steps = Vec::new();
        self.remember_route(&name, &mut steps);
        match self.driver_target() {
            Some(device) => self.reset_driver(&name, &device, level, &mut steps),
            None => {
                if self.mode == ResetMode::Driver {
                    steps.push(format!("{name} has no device to rebind: turning it off and on instead"));
                }
                self.reset_adapter(&name, level, &mut steps);
            }
        }
        steps.join("\n")
    }

    /// `adapter|IFACE`, or `driver|IFACE|BUS|DRIVER FOLDER|DEVICE FOLDER`.
    fn reset_marker(&self, _level: u8) -> String {
        let name = self.tracker.current();
        let fields = match self.driver_target() {
            None => vec!["adapter".to_string(), name],
            Some(d) => vec![
                "driver".to_string(),
                name,
                d.bus.word().to_string(),
                d.driver.as_deref().map(|p| p.display().to_string()).unwrap_or_default(),
                d.path.display().to_string(),
            ],
        };
        fields.join(&MARKER_SEPARATOR.to_string())
    }

    fn finish_reset(&mut self, marker: &str) -> String {
        finish(self.tracker.roots(), self.links.as_ref(), marker)
    }

    fn after_reset(&mut self) -> Option<String> {
        let (mut route, address) = self.before.take()?;
        let name = self.tracker.current();
        if net::default_route(self.tracker.roots(), &name).is_some() {
            return None;
        }
        // Another address, or none yet, means a DHCP client is at work; it brings its own route,
        // and the old router may not even exist on this network.
        if !matches!(self.links.address(&name), Ok(Some(now)) if now == address) {
            return None;
        }
        route.iface = name;
        match self.links.add_default_route(&route) {
            Ok(()) => Some("the default route was lost in the reset: put back".to_string()),
            Err(e) => Some(format!("the default route was lost in the reset and could not be put back: {e}")),
        }
    }
}

/// Completes a reset that was cut off, given the marker stored while it ran.
///
/// Every step first checks whether it is needed, so doing this twice, or after a reboot that
/// already repaired everything, is harmless. Output: what was done, one step per line.
pub fn finish(roots: &Roots, links: &dyn LinkControl, marker: &str) -> String {
    let fields: Vec<&str> = marker.split(MARKER_SEPARATOR).collect();
    let mut steps = Vec::new();
    match fields[..] {
        ["adapter", name] => {
            if turn_on(links, name, &mut steps) {
                steps.push(format!("{name} turned on"));
            }
        }
        ["driver", name, bus, driver, path] => {
            let driver = Some(driver).filter(|d| !d.is_empty()).map(PathBuf::from);
            let device = Device { path: path.into(), driver, bus: Bus::from_word(bus) };
            reattach(roots, links, &device, &mut steps);
            bring_back(roots, links, &device, name, &mut steps);
        }
        _ => steps.push(format!("unknown reset marker {marker:?}: nothing done")),
    }
    steps.join("\n")
}

/// Turns interface `name` on, trying three times. Output: success; a failure adds a step.
fn turn_on(links: &dyn LinkControl, name: &str, steps: &mut Vec<String>) -> bool {
    for attempt in 1..=3 {
        match links.set_up(name, true) {
            Ok(()) => return true,
            Err(e) if attempt == 3 => steps.push(format!("could not turn {name} on: {e}")),
            Err(_) => links.pause(1),
        }
    }
    false
}

/// Writes `text` to an existing sysfs control file; the kernel acts before the write returns.
fn write_control(file: &Path, text: &str) -> io::Result<()> {
    std::fs::OpenOptions::new().write(true).open(file)?.write_all(text.as_bytes())
}

/// Writes `text` to a control file and reports it: `done` on success, else what failed.
///
/// Output: success.
fn control_step(file: &Path, text: &str, done: &str, steps: &mut Vec<String>) -> bool {
    match write_control(file, text) {
        Ok(()) => steps.push(done.to_string()),
        Err(e) => {
            steps.push(format!("failed: {done} ({}: {e})", file.display()));
            return false;
        }
    }
    true
}

/// Unbinds the driver from `device`, if one is bound.
fn unbind(device: &Device, steps: &mut Vec<String>) {
    let bound = device.path.join("driver");
    if !bound.exists() {
        return;
    }
    let id = iface::file_name(&device.path).unwrap_or_default();
    control_step(&bound.join("unbind"), &id, "driver unbound", steps);
}

/// The folder of the USB device that `path` belongs to. The network interface sits on one of its
/// functions, named like `1-2:1.0`, and only the device above it can be switched off.
fn usb_device(path: &Path) -> &Path {
    let is_function = iface::file_name(path).is_some_and(|n| n.contains(':'));
    if is_function { path.parent().unwrap_or(path) } else { path }
}

/// Takes `device` off its bus. SDIO and platform cards cannot be, and are only rebound: the
/// controller above them may also carry the disk.
fn detach(device: &Device, steps: &mut Vec<String>) {
    match device.bus {
        Bus::Pci if !device.path.exists() => {}
        Bus::Pci => {
            control_step(&device.path.join("remove"), "1", "card removed from the PCI bus", steps);
        }
        Bus::Usb => {
            let file = usb_device(&device.path).join("authorized");
            control_step(&file, "0", "card switched off on the USB bus", steps);
        }
        Bus::Other => steps.push("this card's bus cannot detect it again: only the driver is rebound".into()),
    }
}

/// Puts `device` back on its bus and binds its driver, trying a few times: a card whose firmware
/// crashed often needs a moment, and giving up would leave it without a driver.
fn reattach(roots: &Roots, links: &dyn LinkControl, device: &Device, steps: &mut Vec<String>) {
    for attempt in 1..=REATTACH_TRIES {
        let mut tried = Vec::new();
        let back = try_reattach(roots, links, device, &mut tried);
        // A step that repeats itself is reported once.
        for step in tried {
            if !steps.contains(&step) {
                steps.push(step);
            }
        }
        if back || attempt == REATTACH_TRIES {
            return;
        }
        links.pause(2);
    }
}

/// One try of `reattach`; each step only when it is needed. Output: false when the card is not
/// back and another try may help.
fn try_reattach(roots: &Roots, links: &dyn LinkControl, device: &Device, steps: &mut Vec<String>) -> bool {
    if device.bus == Bus::Pci && !device.path.exists() {
        control_step(&roots.sys.join("bus/pci/rescan"), "1", "PCI bus scanned again", steps);
        // The kernel binds the driver by itself after a rescan; give it time to do so.
        links.pause(2);
    }
    if device.bus == Bus::Usb {
        let file = usb_device(&device.path).join("authorized");
        // Unreadable means the device is unplugged, which the check below reports.
        if std::fs::read_to_string(&file).is_ok_and(|state| state.trim() == "0") {
            control_step(&file, "1", "card switched on again on the USB bus", steps);
            links.pause(2);
        }
    }
    if !device.path.exists() {
        steps.push("the card is not on its bus".to_string());
        return false;
    }
    if device.path.join("driver").exists() {
        return true;
    }
    let Some(driver) = &device.driver else {
        steps.push("the card has no driver, and which one it had is not known".to_string());
        return true;
    };
    let id = iface::file_name(&device.path).unwrap_or_default();
    control_step(&driver.join("bind"), &id, "driver bound", steps)
}

/// Waits for the interface of `device`, gives it back its name `old`, and turns it on.
///
/// The Wi-Fi stack's connection was opened by name, so the old name is worth restoring. Output:
/// the interface's name now, or `None` when it did not come back in time.
fn bring_back(
    roots: &Roots,
    links: &dyn LinkControl,
    device: &Device,
    old: &str,
    steps: &mut Vec<String>,
) -> Option<String> {
    let mut waited = 0;
    let mut name = loop {
        if let Some(found) = iface::on_device(roots, &device.path, old) {
            break found;
        }
        if waited >= RETURN_WAIT {
            steps.push(format!("the card did not come back within {RETURN_WAIT} s"));
            return None;
        }
        links.pause(1);
        waited += 1;
    };
    if name != old {
        // udev renames a new interface a moment after it appears, usually to the old name.
        links.pause(2);
        name = iface::on_device(roots, &device.path, old).unwrap_or(name);
    }
    if name != old {
        // The kernel only renames an interface that is off.
        match links.set_up(&name, false).and_then(|()| links.rename(&name, old)) {
            Ok(()) => {
                steps.push(format!("interface {name} renamed to {old}"));
                name = old.to_string();
            }
            Err(e) => steps.push(format!("the interface is now called {name}, not {old} ({e})")),
        }
    }
    if turn_on(links, &name, steps) {
        steps.push(format!("card back as {name} after {waited} s"));
    }
    Some(name)
}

/// Where a standalone wpa_supplicant for `name` has its control socket, if there is one.
fn supplicant_socket(roots: &Roots, name: &str) -> Option<PathBuf> {
    Some(roots.run.join("wpa_supplicant").join(name)).filter(|p| p.exists())
}

/// True when a process is listening on `socket`; one left behind by a crash refuses.
fn answers(socket: &Path) -> bool {
    UnixDatagram::unbound().and_then(|s| s.connect(socket)).is_ok()
}

/// True when a process called `name` (at most 15 characters) is running.
fn process_running(roots: &Roots, name: &str) -> bool {
    // Processes may end while being listed; those are simply not running.
    let Ok(entries) = std::fs::read_dir(&roots.proc) else { return false };
    entries.flatten().any(|e| std::fs::read_to_string(e.path().join("comm")).is_ok_and(|c| c.trim() == name))
}

/// True when systemd starts `unit` at boot.
fn unit_enabled(unit: &str) -> bool {
    // systemctl is-enabled: exits 0 for an enabled unit.
    command::run_words(&["systemctl", "is-enabled", "--quiet", unit], Duration::from_secs(10)).ok
}

/// The command restarting wpa_supplicant under this machine's init system.
///
/// Inputs: the trees, the interface, and a check whether a systemd unit is enabled (some setups
/// run one instance per interface). Output: its argv, or `None` for an unknown init system.
fn restart_command(roots: &Roots, name: &str, enabled: &dyn Fn(&str) -> bool) -> Option<Vec<String>> {
    let words = |w: &[&str]| Some(w.iter().map(|s| s.to_string()).collect());
    // Each init system leaves its own folder in /run while it is in charge.
    if roots.run.join("systemd/system").exists() {
        let instance = format!("wpa_supplicant@{name}.service");
        let unit = if enabled(&instance) { instance.as_str() } else { "wpa_supplicant.service" };
        return words(&["systemctl", "restart", unit]);
    }
    if roots.run.join("openrc").exists() {
        return words(&["rc-service", "wpa_supplicant", "restart"]);
    }
    if roots.run.join("runit").exists() {
        return words(&["sv", "restart", "wpa_supplicant"]);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::iface::fake::Tree;
    use std::cell::RefCell;
    use std::fs;

    /// What a fake reset does to the fake machine, given the call just made.
    type Hook = Box<dyn Fn(&str)>;

    /// Records interface changes and lets a hook play the kernel's part.
    struct FakeLinks {
        calls: Rc<RefCell<Vec<String>>>,
        address: Option<Ipv4Addr>,
        fails: bool,
        hook: Hook,
    }

    impl FakeLinks {
        /// Notes `call` and runs the hook. Output: an error when this fake refuses changes.
        fn note(&self, call: String) -> io::Result<()> {
            (self.hook)(&call);
            self.calls.borrow_mut().push(call);
            if self.fails { Err(io::Error::from_raw_os_error(libc::EPERM)) } else { Ok(()) }
        }
    }

    impl LinkControl for FakeLinks {
        fn set_up(&self, name: &str, up: bool) -> io::Result<()> {
            self.note(format!("{name} {}", if up { "up" } else { "down" }))
        }
        fn rename(&self, old: &str, new: &str) -> io::Result<()> {
            self.note(format!("rename {old} {new}"))
        }
        fn address(&self, _name: &str) -> io::Result<Option<Ipv4Addr>> {
            Ok(self.address)
        }
        fn add_default_route(&self, route: &DefaultRoute) -> io::Result<()> {
            self.note(format!("route {} via {} metric {}", route.iface, route.gateway, route.metric))
        }
        fn pause(&self, secs: u64) {
            // Waiting never fails, whatever this fake refuses.
            let _ = self.note(format!("wait {secs}"));
        }
    }

    /// The address the fake interface has.
    const ADDRESS: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 50);

    /// A card on `wlan0` of `tree` and the list of calls it makes.
    fn card(tree: &Tree, mode: ResetMode, fails: bool, hook: Hook) -> (LinuxCard, Rc<RefCell<Vec<String>>>) {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let links = FakeLinks { calls: calls.clone(), address: Some(ADDRESS), fails, hook };
        let cfg = Settings { reset: mode, ..Settings::defaults() };
        let tracker = Rc::new(Tracker::new(tree.roots.clone(), "wlan0"));
        (LinuxCard::with_links(tracker, &cfg, Box::new(links)), calls)
    }

    /// A hook that does nothing.
    fn idle() -> Hook {
        Box::new(|_| {})
    }

    /// A machine whose `wlan0` sits on a PCI card. Output: the tree and the device folder.
    fn pci_machine() -> (Tree, PathBuf) {
        let t = Tree::new();
        let dev = t.device("pci", "0000:03:00.0", "iwlwifi");
        t.interface("wlan0", Some(&dev), true);
        (t, dev)
    }

    /// The text of a file in the fake tree.
    fn text(path: PathBuf) -> String {
        fs::read_to_string(path).unwrap()
    }

    mod switch {
        use super::*;

        #[test]
        fn it_sees_either_kind_of_block() {
            for (soft, hard, off) in [("0", "0", false), ("1", "0", true), ("0", "1", true)] {
                let (t, _) = pci_machine();
                let dir = t.roots.net_dir("wlan0").join("phy80211/rfkill1");
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("soft"), format!("{soft}\n")).unwrap();
                fs::write(dir.join("hard"), format!("{hard}\n")).unwrap();
                assert_eq!(card(&t, ResetMode::Adapter, false, idle()).0.radio_off(), off);
            }
        }
    }

    mod adapter {
        use super::*;

        #[test]
        fn it_waits_longer_at_level_two() {
            let (t, _) = pci_machine();
            let (mut c, calls) = card(&t, ResetMode::Adapter, false, idle());
            assert_eq!(c.reset(1), "wlan0 was turned off for 2 s and on again");
            c.reset(2);
            let want = ["wlan0 down", "wait 2", "wlan0 up", "wlan0 down", "wait 10", "wlan0 up"];
            assert_eq!(*calls.borrow(), want);
        }

        #[test]
        fn it_reports_missing_permission() {
            let (t, _) = pci_machine();
            let (mut c, _) = card(&t, ResetMode::Adapter, true, idle());
            assert!(c.reset(1).starts_with("could not turn wlan0 off: "));
        }

        #[test]
        fn it_serves_driver_mode_when_there_is_no_device() {
            let t = Tree::new();
            t.interface("wlan0", None, true);
            let (mut c, _) = card(&t, ResetMode::Driver, false, idle());
            assert_eq!(c.reset_marker(1), "adapter|wlan0");
            assert!(c.reset(1).ends_with("on again"));
        }
    }

    // The route lines hold addresses as a little-endian kernel prints them.
    #[cfg(target_endian = "little")]
    mod route {
        use super::*;

        const LINE: &str = "wlan0\t00000000\t010200C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n";

        /// A machine with a default route that is lost when the link goes down.
        fn losing_machine() -> (Tree, Hook) {
            let (t, _) = pci_machine();
            t.routes(LINE);
            let table = t.roots.proc.join("net/route");
            let hook = move |call: &str| {
                if call == "wlan0 down" {
                    fs::write(&table, "heading\n").unwrap();
                }
            };
            (t, Box::new(hook))
        }

        #[test]
        fn it_puts_a_lost_default_route_back_once() {
            let (t, hook) = losing_machine();
            let (mut c, calls) = card(&t, ResetMode::Adapter, false, hook);
            c.reset(1);
            let note = c.after_reset().unwrap();
            assert_eq!(note, "the default route was lost in the reset: put back");
            assert_eq!(calls.borrow().last().unwrap(), "route wlan0 via 192.0.2.1 metric 600");
            assert_eq!(c.after_reset(), None);
        }

        #[test]
        fn it_still_knows_the_route_after_a_second_reset() {
            let (t, hook) = losing_machine();
            let (mut c, _) = card(&t, ResetMode::Adapter, false, hook);
            c.reset(1);
            // The first reset did not bring the link back, so nothing asked for the route yet.
            c.reset(2);
            assert!(c.after_reset().unwrap().ends_with("put back"));
        }

        #[test]
        fn it_leaves_a_route_that_is_still_there() {
            let (t, _) = pci_machine();
            t.routes(LINE);
            let (mut c, _) = card(&t, ResetMode::Adapter, false, idle());
            c.reset(1);
            assert_eq!(c.after_reset(), None);
        }

        #[test]
        fn it_leaves_the_route_to_dhcp_when_the_address_changed() {
            let (t, hook) = losing_machine();
            let (mut c, calls) = card(&t, ResetMode::Adapter, false, hook);
            c.reset(1);
            let other = Some(Ipv4Addr::new(192, 0, 2, 77));
            c.links = Box::new(FakeLinks { calls, address: other, fails: false, hook: idle() });
            assert_eq!(c.after_reset(), None);
        }
    }

    mod driver {
        use super::*;

        #[test]
        fn it_unbinds_and_binds_at_level_one() {
            let (t, dev) = pci_machine();
            let link = dev.join("driver");
            // Plays the kernel: the driver link goes away once the driver is unbound.
            let hook = move |call: &str| {
                if call == "wait 2" && link.exists() {
                    fs::remove_file(&link).unwrap();
                }
            };
            let (mut c, _) = card(&t, ResetMode::Driver, false, Box::new(hook));
            let out = c.reset(1);
            let want = [
                "level 1, card at 0000:03:00.0",
                "driver unbound",
                "driver bound",
                "card back as wlan0 after 0 s",
            ];
            assert_eq!(out.lines().collect::<Vec<_>>(), want);
            let drv = t.roots.sys.join("bus/pci/drivers/iwlwifi");
            assert_eq!(text(drv.join("unbind")), "0000:03:00.0");
            assert_eq!(text(drv.join("bind")), "0000:03:00.0");
        }

        #[test]
        fn it_binds_again_when_the_first_try_fails() {
            let (t, dev) = pci_machine();
            let bind = t.roots.sys.join("bus/pci/drivers/iwlwifi/bind");
            fs::remove_file(&bind).unwrap();
            let (link, control, waits) = (dev.join("driver"), bind.clone(), std::cell::Cell::new(0));
            // Plays a card whose firmware is not ready yet when the driver is bound at first.
            let hook = move |call: &str| {
                if !call.starts_with("wait") {
                    return;
                }
                waits.set(waits.get() + 1);
                match waits.get() {
                    1 => fs::remove_file(&link).unwrap(),
                    2 => fs::write(&control, "").unwrap(),
                    _ => {}
                }
            };
            let (mut c, _) = card(&t, ResetMode::Driver, false, Box::new(hook));
            let out = c.reset(1);
            assert!(out.contains("driver bound\ncard back as wlan0"), "{out}");
            assert_eq!(text(bind), "0000:03:00.0");
        }

        #[test]
        fn it_renames_an_interface_that_came_back_under_another_name() {
            let (t, _) = pci_machine();
            let (was, now) = (t.roots.net_dir("wlan0"), t.roots.net_dir("wlan1"));
            let hook = move |call: &str| match call {
                "wlan0 down" => fs::rename(&was, &now).unwrap(),
                "rename wlan1 wlan0" => fs::rename(&now, &was).unwrap(),
                _ => {}
            };
            let (mut c, _) = card(&t, ResetMode::Driver, false, Box::new(hook));
            assert!(c.reset(1).contains("interface wlan1 renamed to wlan0"));
            assert_eq!(c.iface(), "wlan0");
        }

        #[test]
        fn it_follows_the_new_name_when_renaming_fails() {
            let (t, _) = pci_machine();
            let (was, now) = (t.roots.net_dir("wlan0"), t.roots.net_dir("wlan1"));
            let hook = move |call: &str| {
                if call == "wlan0 down" {
                    fs::rename(&was, &now).unwrap();
                }
            };
            let (mut c, _) = card(&t, ResetMode::Driver, true, Box::new(hook));
            assert!(c.reset(1).contains("the interface is now called wlan1, not wlan0"));
            assert_eq!(c.iface(), "wlan1");
        }

        #[test]
        fn it_removes_and_rescans_a_pci_card_at_level_two() {
            let (t, dev) = pci_machine();
            let (away, back) = (dev.with_extension("gone"), dev.clone());
            let rescan = t.roots.sys.join("bus/pci/rescan");
            // Plays the kernel: the card vanishes once removed and returns after the rescan.
            let hook = move |call: &str| {
                if call != "wait 2" {
                    return;
                }
                if back.exists() {
                    fs::rename(&back, &away).unwrap();
                } else if fs::read_to_string(&rescan).unwrap() == "1" {
                    fs::rename(&away, &back).unwrap();
                }
            };
            let (mut c, _) = card(&t, ResetMode::Driver, false, Box::new(hook));
            let out = c.reset(2);
            assert!(out.contains("card removed from the PCI bus\nPCI bus scanned again\ncard back"), "{out}");
            assert_eq!(text(dev.join("remove")), "1");
        }

        #[test]
        fn it_gives_up_on_a_card_that_stays_away() {
            let (t, dev) = pci_machine();
            let (mut c, _) = card(&t, ResetMode::Driver, false, idle());
            fs::remove_dir_all(t.roots.net_dir("wlan0")).unwrap();
            fs::remove_dir_all(&dev).unwrap();
            let out = c.reset(2);
            assert!(out.contains("the card is not on its bus"), "{out}");
            assert!(out.ends_with("the card did not come back within 20 s"), "{out}");
        }

        #[test]
        fn it_switches_the_whole_usb_device_off() {
            assert_eq!(
                usb_device(Path::new("/sys/devices/usb1/1-2/1-2:1.0")),
                Path::new("/sys/devices/usb1/1-2")
            );
            assert_eq!(usb_device(Path::new("/sys/devices/usb1/1-2")), Path::new("/sys/devices/usb1/1-2"));
        }
    }

    mod finishing {
        use super::*;

        #[test]
        fn it_turns_the_adapter_on() {
            let (t, _) = pci_machine();
            let (mut c, calls) = card(&t, ResetMode::Adapter, false, idle());
            let marker = c.reset_marker(1);
            assert_eq!(c.finish_reset(&marker), "wlan0 turned on");
            assert_eq!(*calls.borrow(), ["wlan0 up"]);
        }

        #[test]
        fn it_binds_a_driver_left_unbound() {
            let (t, dev) = pci_machine();
            let (mut c, _) = card(&t, ResetMode::Driver, false, idle());
            let marker = c.reset_marker(1);
            fs::remove_file(dev.join("driver")).unwrap();
            assert_eq!(c.finish_reset(&marker), "driver bound\ncard back as wlan0 after 0 s");
            assert_eq!(text(t.roots.sys.join("bus/pci/drivers/iwlwifi/bind")), "0000:03:00.0");
        }

        #[test]
        fn it_changes_nothing_for_a_marker_it_does_not_know() {
            let (t, _) = pci_machine();
            let (mut c, calls) = card(&t, ResetMode::Adapter, false, idle());
            assert!(c.finish_reset("something else").starts_with("unknown reset marker"));
            assert!(calls.borrow().is_empty());
        }
    }

    mod supplicant {
        use super::*;

        #[test]
        fn it_restarts_through_the_init_system_in_charge() {
            let argv = |dir: &str, instance: bool| {
                let t = Tree::new();
                fs::create_dir_all(t.roots.run.join(dir)).unwrap();
                restart_command(&t.roots, "wlan0", &|_| instance).map(|a| a.join(" "))
            };
            let plain = Some("systemctl restart wpa_supplicant.service".to_string());
            let instance = Some("systemctl restart wpa_supplicant@wlan0.service".to_string());
            assert_eq!(argv("systemd/system", false), plain);
            assert_eq!(argv("systemd/system", true), instance);
            assert_eq!(argv("openrc", false), Some("rc-service wpa_supplicant restart".to_string()));
            assert_eq!(argv("runit", false), Some("sv restart wpa_supplicant".to_string()));
            assert_eq!(argv("other", false), None);
        }

        #[test]
        fn it_tells_a_live_socket_from_one_left_behind() {
            let t = Tree::new();
            let path = t.roots.run.join("sock");
            let live = UnixDatagram::bind(&path).unwrap();
            assert!(answers(&path));
            drop(live);
            assert!(path.exists() && !answers(&path));
        }
    }
}
