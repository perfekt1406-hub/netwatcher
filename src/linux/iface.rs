//! The Wi-Fi interface on Linux: finding it, following it when a driver reset brings it back
//! under another name, and the few kernel calls that change it (link up/down, rename, route).
//!
//! Everything read from `/sys` and `/proc` goes through `Roots`, so the tests can point it at a
//! fake tree, and everything that changes the machine goes through `LinkControl`, so the reset
//! logic in `card` is tested without touching a real interface.

use std::cell::RefCell;
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::net::{self, DefaultRoute};

/// Where the kernel's file trees are mounted.
#[derive(Clone, Debug)]
pub struct Roots {
    /// The sysfs mount, normally `/sys`.
    pub sys: PathBuf,
    /// The procfs mount, normally `/proc`.
    pub proc: PathBuf,
    /// The folder for run-time files (sockets, init system markers), normally `/run`.
    pub run: PathBuf,
}

impl Roots {
    /// The real trees of this machine.
    pub fn system() -> Roots {
        Roots { sys: "/sys".into(), proc: "/proc".into(), run: "/run".into() }
    }

    /// The sysfs folder of network interface `name`.
    pub fn net_dir(&self, name: &str) -> PathBuf {
        self.sys.join("class/net").join(name)
    }
}

/// The bus a card sits on, which decides how it can be detected again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bus {
    /// PCI or PCI Express.
    Pci,
    /// USB.
    Usb,
    /// Anything else (SDIO, platform, virtual): only the driver can be rebound.
    Other,
}

impl Bus {
    /// The bus as one word, for the reset marker.
    pub fn word(self) -> &'static str {
        match self {
            Bus::Pci => "pci",
            Bus::Usb => "usb",
            Bus::Other => "other",
        }
    }

    /// The bus named by `word` (a sysfs subsystem name, or a word from `Bus::word`).
    pub fn from_word(word: &str) -> Bus {
        match word {
            "pci" => Bus::Pci,
            "usb" => Bus::Usb,
            _ => Bus::Other,
        }
    }
}

/// The hardware behind an interface. Remembered from when it was last seen working, because the
/// links it is read from vanish together with the interface or the driver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// The device's own sysfs folder; the same before and after a reset.
    pub path: PathBuf,
    /// The driver's sysfs folder (with `bind` and `unbind`), when one is bound.
    pub driver: Option<PathBuf>,
    /// The bus it sits on.
    pub bus: Bus,
}

impl Device {
    /// Looks up the device behind interface `name`. Output: `None` for a virtual interface.
    pub fn of(roots: &Roots, name: &str) -> Option<Device> {
        // Path::canonicalize: resolves the sysfs link; it fails when there is no device.
        let path = roots.net_dir(name).join("device").canonicalize().ok()?;
        let driver = path.join("driver").canonicalize().ok();
        let bus = path.join("subsystem").canonicalize().ok();
        let bus = bus.as_deref().and_then(file_name).map_or(Bus::Other, |n| Bus::from_word(&n));
        Some(Device { path, driver, bus })
    }

    /// The driver's name, e.g. `iwlwifi`.
    pub fn driver_name(&self) -> Option<String> {
        file_name(self.driver.as_deref()?)
    }
}

/// The last component of `path` as text.
pub fn file_name(path: &Path) -> Option<String> {
    path.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// Every network interface name, sorted.
///
/// Output: the names, or the error of reading `/sys/class/net`.
pub fn all_interfaces(roots: &Roots) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(roots.sys.join("class/net"))? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}

/// True when `name` is a Wi-Fi interface other than a Wi-Fi Direct helper (`p2p-*`).
pub fn is_wifi(roots: &Roots, name: &str) -> bool {
    let dir = roots.net_dir(name);
    !name.starts_with("p2p-") && (dir.join("wireless").exists() || dir.join("phy80211").exists())
}

/// Chooses the interface to watch.
///
/// Input `forced`: the `WIFI_IF` setting, which wins when set. Otherwise the Wi-Fi interface
/// holding a default route is preferred over the first one. Output: its name, or a sentence
/// saying what is missing.
pub fn find(roots: &Roots, forced: Option<&str>) -> Result<String, String> {
    if let Some(name) = forced {
        if roots.net_dir(name).exists() {
            return Ok(name.to_string());
        }
        return Err(format!("the interface {name} (WIFI_IF) does not exist"));
    }
    let all = all_interfaces(roots).map_err(|e| format!("cannot list the network interfaces: {e}"))?;
    let wifi: Vec<String> = all.into_iter().filter(|n| is_wifi(roots, n)).collect();
    let routed = wifi.iter().find(|n| net::default_route(roots, n).is_some());
    routed.or(wifi.first()).cloned().ok_or_else(|| "no Wi-Fi interface found".to_string())
}

/// The Wi-Fi interface that sits on the device at `path`, whatever it is called now.
///
/// Input `prefer`: the name to return when several interfaces share the device.
pub fn on_device(roots: &Roots, path: &Path, prefer: &str) -> Option<String> {
    // An unreadable interface list means the same as an empty one here: the card is not back.
    let names = all_interfaces(roots).unwrap_or_default();
    let mut found = names.into_iter().filter(|n| {
        is_wifi(roots, n) && roots.net_dir(n).join("device").canonicalize().is_ok_and(|p| p == path)
    });
    let first = found.next()?;
    if first == prefer || found.any(|n| n == prefer) {
        return Some(prefer.to_string());
    }
    Some(first)
}

/// The interface's current name, shared by `Net` and `Card`.
///
/// It follows the device rather than the name, so an interface that comes back renamed (by the
/// kernel after a reset, or by udev a moment later) is picked up by its next user.
pub struct Tracker {
    roots: Roots,
    name: RefCell<String>,
    device: RefCell<Option<Device>>,
}

impl Tracker {
    /// Starts following interface `name`, remembering the device behind it.
    pub fn new(roots: Roots, name: &str) -> Tracker {
        let device = RefCell::new(Device::of(&roots, name));
        Tracker { roots, name: RefCell::new(name.to_string()), device }
    }

    /// The trees this tracker reads.
    pub fn roots(&self) -> &Roots {
        &self.roots
    }

    /// The device behind the interface, as it was when this place was first seen.
    pub fn device(&self) -> Option<Device> {
        self.device.borrow().clone()
    }

    /// Records that the interface is now called `name`.
    pub fn set(&self, name: &str) {
        *self.name.borrow_mut() = name.to_string();
    }

    /// The interface's name right now; the last known one while it is gone.
    pub fn current(&self) -> String {
        let name = self.name.borrow().clone();
        let Some(device) = self.device() else { return name };
        let here = self.roots.net_dir(&name).join("device").canonicalize();
        if here.is_ok_and(|p| p == device.path) {
            return name;
        }
        // Either gone, renamed, or the name now belongs to other hardware.
        match on_device(&self.roots, &device.path, &name) {
            Some(new) => {
                self.set(&new);
                new
            }
            None => {
                self.adopt(&device, &name);
                name
            }
        }
    }

    /// Follows interface `name` to other hardware once the device `old` is gone: a USB adapter
    /// plugged into another port. A reset of the old place would switch the link off, find no
    /// card there and leave it off.
    fn adopt(&self, old: &Device, name: &str) {
        if old.path.exists() || !is_wifi(&self.roots, name) {
            return;
        }
        if let Some(new) = Device::of(&self.roots, name) {
            *self.device.borrow_mut() = Some(new);
        }
    }

    /// True when the interface exists.
    pub fn present(&self) -> bool {
        self.roots.net_dir(&self.current()).exists()
    }
}

/// The changes a reset makes to an interface.
pub trait LinkControl {
    /// Switches interface `name` on or off.
    fn set_up(&self, name: &str, up: bool) -> io::Result<()>;
    /// Renames interface `old` (which must be off) to `new`.
    fn rename(&self, old: &str, new: &str) -> io::Result<()>;
    /// The interface's IPv4 address. Output: `Ok(None)` when it has none.
    fn address(&self, name: &str) -> io::Result<Option<Ipv4Addr>>;
    /// Adds a default route.
    fn add_default_route(&self, route: &DefaultRoute) -> io::Result<()>;
    /// Waits `secs` seconds.
    fn pause(&self, secs: u64);
}

/// The real interface, changed through the kernel's classic network ioctls.
pub struct KernelLinks;

/// The kernel's `struct rtentry` (`linux/route.h`), which libc does not define for glibc.
#[repr(C)]
struct RtEntry {
    pad1: libc::c_ulong,
    dst: libc::sockaddr,
    gateway: libc::sockaddr,
    genmask: libc::sockaddr,
    flags: libc::c_ushort,
    pad2: libc::c_short,
    pad3: libc::c_ulong,
    pad4: *mut libc::c_void,
    metric: libc::c_short,
    dev: *mut libc::c_char,
    mtu: libc::c_ulong,
    window: libc::c_ulong,
    irtt: libc::c_ushort,
}

/// `name` as the fixed, zero-terminated field the ioctls use; an error when it does not fit.
fn name_field(name: &str) -> io::Result<[libc::c_char; libc::IFNAMSIZ]> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() >= libc::IFNAMSIZ || bytes.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not an interface name"));
    }
    let mut field = [0; libc::IFNAMSIZ];
    for (slot, byte) in field.iter_mut().zip(bytes) {
        *slot = *byte as libc::c_char;
    }
    Ok(field)
}

/// An empty request about interface `name`.
fn request(name: &str) -> io::Result<libc::ifreq> {
    // SAFETY: ifreq is a plain C struct of integers, arrays and a raw pointer in a union; all
    // zero bytes is a valid value for each of them.
    let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
    req.ifr_name = name_field(name)?;
    Ok(req)
}

/// Runs an interface ioctl.
///
/// Inputs: the request code and its argument. `T` must be the struct the kernel expects for
/// `code` (`ifreq`, or `RtEntry` for routes). Output: the OS error on failure.
fn control<T>(code: libc::c_ulong, arg: &mut T) -> io::Result<()> {
    // UdpSocket::bind: these ioctls work on any IPv4 socket; nothing is sent through it.
    let sock = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    // SAFETY: the descriptor is open for the whole call, and arg is an exclusive reference to
    // the struct that belongs to this request code (see the contract above).
    let rc = unsafe { libc::ioctl(sock.as_raw_fd(), code as _, std::ptr::from_mut(arg)) };
    if rc < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// An IPv4 address as the generic socket address the ioctls take.
fn sockaddr(ip: Ipv4Addr) -> libc::sockaddr {
    // SAFETY: sockaddr is plain integers; all zero bytes is valid.
    let mut addr: libc::sockaddr = unsafe { std::mem::zeroed() };
    addr.sa_family = libc::AF_INET as libc::sa_family_t;
    // sa_data holds the port (2 bytes) and then the address, both in network order.
    for (slot, byte) in addr.sa_data[2..6].iter_mut().zip(ip.octets()) {
        *slot = byte as libc::c_char;
    }
    addr
}

impl LinkControl for KernelLinks {
    fn set_up(&self, name: &str, up: bool) -> io::Result<()> {
        let mut req = request(name)?;
        control(libc::SIOCGIFFLAGS, &mut req)?;
        // SAFETY: SIOCGIFFLAGS succeeded, so the kernel filled the flags member of the union.
        let flags = unsafe { req.ifr_ifru.ifru_flags };
        let bit = libc::IFF_UP as libc::c_short;
        req.ifr_ifru.ifru_flags = if up { flags | bit } else { flags & !bit };
        control(libc::SIOCSIFFLAGS, &mut req)
    }

    fn rename(&self, old: &str, new: &str) -> io::Result<()> {
        let mut req = request(old)?;
        req.ifr_ifru.ifru_newname = name_field(new)?;
        control(libc::SIOCSIFNAME, &mut req)
    }

    fn address(&self, name: &str) -> io::Result<Option<Ipv4Addr>> {
        let mut req = request(name)?;
        match control(libc::SIOCGIFADDR, &mut req) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(libc::EADDRNOTAVAIL) => return Ok(None),
            Err(e) => return Err(e),
        }
        // SAFETY: SIOCGIFADDR succeeded, so the kernel filled the address member of the union.
        let data = unsafe { req.ifr_ifru.ifru_addr }.sa_data;
        Ok(Some(Ipv4Addr::new(data[2] as u8, data[3] as u8, data[4] as u8, data[5] as u8)))
    }

    fn add_default_route(&self, route: &DefaultRoute) -> io::Result<()> {
        // The kernel reads the name through this pointer, so it must outlive the call below.
        let mut dev = name_field(&route.iface)?;
        let any = sockaddr(Ipv4Addr::UNSPECIFIED);
        // This interface counts metrics from 1, /proc/net/route from 0; the field is 16 bits.
        let metric = libc::c_short::try_from(route.metric.saturating_add(1)).unwrap_or(libc::c_short::MAX);
        let mut entry = RtEntry {
            pad1: 0,
            dst: any,
            gateway: sockaddr(route.gateway),
            genmask: any,
            flags: libc::RTF_UP | libc::RTF_GATEWAY,
            pad2: 0,
            pad3: 0,
            pad4: std::ptr::null_mut(),
            metric,
            dev: dev.as_mut_ptr(),
            mtu: 0,
            window: 0,
            irtt: 0,
        };
        control(libc::SIOCADDRT, &mut entry)
    }

    fn pause(&self, secs: u64) {
        std::thread::sleep(Duration::from_secs(secs));
    }
}

/// Fake trees for the tests of this folder. Built at run time and not checked in, because sysfs
/// needs symbolic links and colons in names, which a Windows checkout cannot hold.
#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    /// A temporary `/sys`, `/proc` and `/run`, removed when dropped.
    pub struct Tree {
        _dir: tempfile::TempDir,
        /// The roots pointing into it.
        pub roots: Roots,
    }

    impl Tree {
        /// An empty machine: no interfaces, no routes.
        pub fn new() -> Tree {
            let dir = tempfile::tempdir().unwrap();
            // Canonical, so paths compare equal even when the temp folder is itself a link.
            let base = dir.path().canonicalize().unwrap();
            let roots = Roots { sys: base.join("sys"), proc: base.join("proc"), run: base.join("run") };
            fs::create_dir_all(roots.sys.join("class/net")).unwrap();
            fs::create_dir_all(roots.proc.join("net")).unwrap();
            fs::create_dir_all(&roots.run).unwrap();
            let tree = Tree { _dir: dir, roots };
            tree.routes("");
            tree
        }

        /// Sets the lines of `/proc/net/route` below its heading.
        pub fn routes(&self, lines: &str) {
            let head = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n";
            fs::write(self.roots.proc.join("net/route"), format!("{head}{lines}")).unwrap();
        }

        /// Adds a device called `id` on `bus` with `driver` bound. Output: its folder.
        pub fn device(&self, bus: &str, id: &str, driver: &str) -> PathBuf {
            let sys = &self.roots.sys;
            let (dev, bus_dir) = (sys.join("devices").join(id), sys.join("bus").join(bus));
            let drv = bus_dir.join("drivers").join(driver);
            fs::create_dir_all(&dev).unwrap();
            fs::create_dir_all(&drv).unwrap();
            for file in [drv.join("bind"), drv.join("unbind"), dev.join("remove"), bus_dir.join("rescan")] {
                fs::write(file, "").unwrap();
            }
            symlink(&drv, dev.join("driver")).unwrap();
            symlink(&bus_dir, dev.join("subsystem")).unwrap();
            dev
        }

        /// Adds interface `name`, on `device` when given, as Wi-Fi when `wifi`.
        pub fn interface(&self, name: &str, device: Option<&Path>, wifi: bool) {
            let dir = self.roots.net_dir(name);
            fs::create_dir_all(&dir).unwrap();
            if wifi {
                fs::create_dir_all(dir.join("phy80211")).unwrap();
            }
            if let Some(dev) = device {
                symlink(dev, dir.join("device")).unwrap();
            }
        }

        /// Renames interface `old` to `new`.
        pub fn rename(&self, old: &str, new: &str) {
            fs::rename(self.roots.net_dir(old), self.roots.net_dir(new)).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::Tree;
    use super::*;

    /// A default route line for `iface` in the format of `/proc/net/route`.
    fn default_line(iface: &str) -> String {
        format!("{iface}\t00000000\t01000A0A\t0003\t0\t0\t600\t00000000\t0\t0\t0\n")
    }

    mod finding {
        use super::*;

        #[test]
        fn it_skips_wired_and_wifi_direct_interfaces() {
            let t = Tree::new();
            t.interface("eth0", None, false);
            t.interface("p2p-dev-wlan0", None, true);
            t.interface("wlan0", None, true);
            assert_eq!(find(&t.roots, None).unwrap(), "wlan0");
        }

        #[test]
        fn it_prefers_the_one_with_a_default_route() {
            let t = Tree::new();
            t.interface("wlan0", None, true);
            t.interface("wlan1", None, true);
            t.routes(&default_line("wlan1"));
            assert_eq!(find(&t.roots, None).unwrap(), "wlan1");
        }

        #[test]
        fn it_obeys_the_setting() {
            let t = Tree::new();
            t.interface("wlan0", None, true);
            t.interface("wlan1", None, true);
            assert_eq!(find(&t.roots, Some("wlan1")).unwrap(), "wlan1");
            assert!(find(&t.roots, Some("wlan7")).unwrap_err().contains("wlan7"));
        }

        #[test]
        fn it_says_when_there_is_none() {
            let t = Tree::new();
            t.interface("eth0", None, false);
            assert_eq!(find(&t.roots, None).unwrap_err(), "no Wi-Fi interface found");
        }
    }

    mod devices {
        use super::*;

        #[test]
        fn it_reads_the_driver_and_the_bus() {
            let t = Tree::new();
            let dev = t.device("pci", "0000:03:00.0", "iwlwifi");
            t.interface("wlan0", Some(&dev), true);
            let d = Device::of(&t.roots, "wlan0").unwrap();
            assert_eq!((d.path.clone(), d.bus), (dev, Bus::Pci));
            assert_eq!(d.driver_name().as_deref(), Some("iwlwifi"));
        }

        #[test]
        fn it_has_none_for_a_virtual_interface() {
            let t = Tree::new();
            t.interface("wlan0", None, true);
            assert_eq!(Device::of(&t.roots, "wlan0"), None);
        }
    }

    mod tracking {
        use super::*;

        #[test]
        fn it_follows_the_device_to_a_new_name() {
            let t = Tree::new();
            let dev = t.device("pci", "0000:03:00.0", "iwlwifi");
            t.interface("wlan0", Some(&dev), true);
            let tracker = Tracker::new(t.roots.clone(), "wlan0");
            t.rename("wlan0", "wlp3s0");
            assert_eq!(tracker.current(), "wlp3s0");
            assert!(tracker.present());
        }

        #[test]
        fn it_follows_an_adapter_plugged_into_another_port() {
            let t = Tree::new();
            let dev = t.device("usb", "1-2:1.0", "rtw_8822bu");
            t.interface("wlan0", Some(&dev), true);
            let tracker = Tracker::new(t.roots.clone(), "wlan0");
            std::fs::remove_dir_all(t.roots.net_dir("wlan0")).unwrap();
            std::fs::remove_dir_all(&dev).unwrap();
            let other = t.device("usb", "1-3:1.0", "rtw_8822bu");
            t.interface("wlan0", Some(&other), true);
            assert_eq!(tracker.current(), "wlan0");
            assert_eq!(tracker.device().unwrap().path, other);
        }

        #[test]
        fn it_keeps_the_last_name_while_the_interface_is_gone() {
            let t = Tree::new();
            let dev = t.device("pci", "0000:03:00.0", "iwlwifi");
            t.interface("wlan0", Some(&dev), true);
            let tracker = Tracker::new(t.roots.clone(), "wlan0");
            std::fs::remove_dir_all(t.roots.net_dir("wlan0")).unwrap();
            assert_eq!(tracker.current(), "wlan0");
            assert!(!tracker.present());
        }
    }

    mod kernel_calls {
        use super::*;

        #[test]
        fn it_reads_the_loopback_address() {
            assert_eq!(KernelLinks.address("lo").unwrap(), Some(Ipv4Addr::LOCALHOST));
        }

        #[test]
        fn it_reports_a_missing_interface_and_a_bad_name() {
            let missing = KernelLinks.set_up("nosuchif0", true).unwrap_err();
            assert_eq!(missing.raw_os_error(), Some(libc::ENODEV));
            let long = KernelLinks.set_up("a-name-longer-than-fits", true).unwrap_err();
            assert_eq!(long.kind(), io::ErrorKind::InvalidInput);
        }
    }
}
