//! wpa_supplicant over its control socket: the text commands, the parsers of their replies, and
//! the Unix datagram socket that carries them.
//!
//! The socket exists for standalone setups and behind NetworkManager on Arch and Debian/Ubuntu.
//! Our own end lies in `/run/netwatcher`, never in `/tmp`: a supplicant started by systemd with
//! `PrivateTmp` has another `/tmp`, and its replies would go nowhere.

use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use super::wpa::{SavedNet, Status, Supplicant, decode_ssid, join_bssids, parse_bssid_list};
use crate::types::{Bssid, Radio, ScanOutcome};

/// Where wpa_supplicant puts its per-interface sockets.
const CTRL_DIRS: [&str; 2] = ["/run/wpa_supplicant", "/var/run/wpa_supplicant"];
/// Where our end of the socket lies.
const CLIENT_DIR: &str = "/run/netwatcher";
/// Longest wait for a reply.
const REPLY_LIMIT: Duration = Duration::from_secs(2);
/// wpa_supplicant cuts replies at 4096 bytes without saying so; from this size on a reply may be
/// cut (one row is far shorter than the difference), and the rest is asked for in pages.
const MAYBE_CUT: usize = 3500;
/// Most pages read for one list (a stop for a supplicant that repeats itself).
const MAX_PAGES: usize = 64;
/// `BSS` fields: id, bssid, freq, level, ssid (bits 0, 1, 2, 7 and 12 of `WPA_BSS_MASK_*`).
const BSS_FIELDS: &str = "0x1087";
/// `BSS` field `update_idx`: a counter that grows each time a radio is heard.
const BSS_UPDATE_IDX: &str = "BSS RANGE=ALL MASK=0x400000";
/// The keep-off setting, and its name before wpa_supplicant 2.10.
const KEEP_OFF_KEYS: [&str; 2] = ["bssid_ignore", "bssid_blacklist"];

/// Sends one command and returns the reply; `None` when nothing answered in time.
pub trait CtrlPort {
    /// Runs `cmd`. Output: the reply text (names in it are still escaped).
    fn request(&mut self, cmd: &str) -> Option<String>;
}

/// The real control socket of one interface.
pub struct SocketPort {
    server: PathBuf,
    client_dir: PathBuf,
    open: Option<(UnixDatagram, PathBuf)>,
}

impl SocketPort {
    /// Finds and opens the control socket of `iface`.
    ///
    /// Output: the port once the supplicant answered `PING`, or why it cannot be used.
    pub fn open(iface: &str) -> Result<SocketPort, String> {
        let mut why = "no control socket".to_string();
        for dir in CTRL_DIRS {
            match SocketPort::at(&Path::new(dir).join(iface), Path::new(CLIENT_DIR)) {
                Ok(port) => return Ok(port),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => why = format!("control socket: {e}"),
            }
        }
        Err(why)
    }

    /// Opens the control socket at `server`, with our end in `client_dir`.
    pub fn at(server: &Path, client_dir: &Path) -> io::Result<SocketPort> {
        // metadata: tells "not there" from "not allowed" before anything is created.
        fs::metadata(server)?;
        let mut port =
            SocketPort { server: server.to_path_buf(), client_dir: client_dir.to_path_buf(), open: None };
        port.connect()?;
        match port.request("PING").as_deref().map(str::trim) {
            Some("PONG") => Ok(port),
            _ => Err(io::Error::new(io::ErrorKind::TimedOut, "no answer to PING")),
        }
    }

    /// Binds a fresh socket of our own and connects it to the supplicant's.
    fn connect(&mut self) -> io::Result<()> {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        self.close();
        make_private_dir(&self.client_dir)?;
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        let own = self.client_dir.join(format!("wpa-{}-{n}", std::process::id()));
        remove_socket(&own)?;
        // The supplicant replies to the address this socket is bound to.
        let sock = UnixDatagram::bind(&own)?;
        self.open = Some((sock, own));
        let Some((sock, _)) = &self.open else { return Ok(()) };
        sock.set_read_timeout(Some(REPLY_LIMIT))?;
        sock.set_write_timeout(Some(REPLY_LIMIT))?;
        sock.connect(&self.server)
    }

    /// Closes our socket and removes its file.
    fn close(&mut self) {
        if let Some((_, path)) = self.open.take() {
            // Nothing depends on the leftover file: names are never reused while it matters.
            let _ = remove_socket(&path);
        }
    }

    /// Sends `cmd` on the open socket and reads its reply.
    fn exchange(&self, cmd: &str) -> io::Result<String> {
        let Some((sock, _)) = &self.open else {
            return Err(io::Error::from(io::ErrorKind::NotConnected));
        };
        let mut buf = vec![0u8; 65536];
        // A reply that came after an earlier time limit must not answer this command.
        sock.set_nonblocking(true)?;
        while sock.recv(&mut buf).is_ok() {}
        sock.set_nonblocking(false)?;
        sock.send(cmd.as_bytes())?;
        loop {
            let len = sock.recv(&mut buf)?;
            // Lines like `<3>CTRL-EVENT-...` are events, not replies.
            if buf.first() != Some(&b'<') {
                return Ok(String::from_utf8_lossy(&buf[..len]).into_owned());
            }
        }
    }
}

impl CtrlPort for SocketPort {
    /// Sends `cmd` and gives the reply; `None` when none came.
    fn request(&mut self, cmd: &str) -> Option<String> {
        if self.open.is_none() {
            self.connect().ok()?;
        }
        match self.exchange(cmd) {
            Ok(reply) => Some(reply),
            Err(e) if is_silence(&e) => {
                // The answer may still come. On this socket it would be taken for the answer to
                // the next command, so the next command gets a new one.
                self.close();
                None
            }
            Err(_) => {
                // The supplicant restarted: its old socket is gone, a new one may be there.
                self.connect().ok()?;
                let again = self.exchange(cmd);
                if again.is_err() {
                    self.close();
                }
                again.ok()
            }
        }
    }
}

impl Drop for SocketPort {
    /// Removes our socket file.
    fn drop(&mut self) {
        self.close();
    }
}

/// True for the errors that mean "no answer in time".
fn is_silence(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
}

/// Makes `dir` when missing, readable by its owner only.
fn make_private_dir(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// Removes a socket file; one that is not there is fine.
fn remove_socket(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The wpa_supplicant client over a control port.
pub struct SocketClient<P: CtrlPort> {
    port: P,
    /// The keep-off setting this version accepted, once known.
    key: Option<&'static str>,
}

impl<P: CtrlPort> SocketClient<P> {
    /// A client on `port`.
    pub fn new(port: P) -> SocketClient<P> {
        SocketClient { port, key: None }
    }

    /// The reply to `cmd`, or an empty text when there was none.
    fn ask(&mut self, cmd: &str) -> String {
        self.port.request(cmd).unwrap_or_default()
    }

    /// Runs `cmd`. Output: true when the reply was `OK`.
    fn ok(&mut self, cmd: &str) -> bool {
        self.ask(cmd).trim() == "OK"
    }

    /// Every radio, read in pages by id (for lists too long for one reply).
    fn radios_paged(&mut self) -> Vec<Radio> {
        let mut all = Vec::new();
        let mut next = 0u64;
        for _ in 0..MAX_PAGES {
            let page = parse_bss(&self.ask(&format!("BSS RANGE={next}- MASK={BSS_FIELDS}")));
            let Some(last) = page.iter().map(|(id, _)| *id).max().filter(|id| *id >= next) else { break };
            all.extend(page.into_iter().map(|(_, r)| r));
            next = last + 1;
        }
        all
    }
}

impl<P: CtrlPort> Supplicant for SocketClient<P> {
    /// Names this transport for the log.
    fn transport(&self) -> &'static str {
        "control socket"
    }

    /// True when the supplicant answers for this interface.
    fn ping(&mut self) -> bool {
        self.ask("PING").trim() == "PONG"
    }

    /// Reads the link state; `None` without an answer.
    fn status(&mut self) -> Option<Status> {
        parse_status(&self.port.request("STATUS")?)
    }

    /// Signal of the link in dBm, when known.
    fn signal(&mut self) -> Option<i32> {
        parse_signal(&self.ask("SIGNAL_POLL"))
    }

    /// Starts a scan; a scan already under way is `Busy`, not a refusal.
    fn scan(&mut self) -> ScanOutcome {
        parse_scan_reply(self.port.request("SCAN").as_deref())
    }

    /// Radios known from the last scans (empty when the stack does not list them).
    fn radios(&mut self) -> Vec<Radio> {
        let reply = self.ask("SCAN_RESULTS");
        let rows = parse_scan_results(&reply);
        if reply.len() < MAYBE_CUT {
            return rows;
        }
        let paged = self.radios_paged();
        if paged.len() > rows.len() { paged } else { rows }
    }

    /// A marker taken before a scan, for `heard_since`.
    fn mark(&mut self) -> u64 {
        parse_update_idx(&self.ask(BSS_UPDATE_IDX)).into_iter().max().unwrap_or(0)
    }

    /// How many radios were heard since `mark`.
    fn heard_since(&mut self, mark: u64) -> usize {
        parse_update_idx(&self.ask(BSS_UPDATE_IDX)).into_iter().filter(|i| *i > mark).count()
    }

    /// True when a move to one radio can be asked for.
    fn can_roam(&mut self) -> bool {
        true
    }

    /// Asks for a move to radio `bssid`. Output: request taken.
    fn roam(&mut self, bssid: &Bssid) -> bool {
        self.ok(&format!("ROAM {bssid}"))
    }

    /// All network blocks, read fresh.
    fn networks(&mut self) -> Vec<SavedNet> {
        let mut reply = self.ask("LIST_NETWORKS");
        let mut all = parse_networks(&reply);
        for _ in 0..MAX_PAGES {
            let Some(last) = all.last().map(|n| n.id.clone()).filter(|_| reply.len() >= MAYBE_CUT) else {
                break;
            };
            reply = self.ask(&format!("LIST_NETWORKS LAST_ID={last}"));
            all.extend(parse_networks(&reply));
        }
        all
    }

    /// The keep-off list of network `id` (empty when unset or unsupported).
    fn keep_off(&mut self, id: &str) -> Vec<Bssid> {
        // An unset list also answers FAIL, so the old name is only a second question.
        let keys = self.key.map_or(KEEP_OFF_KEYS.to_vec(), |k| vec![k]);
        for key in keys {
            let list = parse_bssid_list(&self.ask(&format!("GET_NETWORK {id} {key}")));
            if !list.is_empty() {
                return list;
            }
        }
        Vec::new()
    }

    /// Replaces the keep-off list of network `id`. Output: accepted.
    fn set_keep_off(&mut self, id: &str, list: &[Bssid]) -> bool {
        let keys = self.key.map_or(KEEP_OFF_KEYS.to_vec(), |k| vec![k]);
        for key in keys {
            // The space before an empty list matters: without it the command has no value.
            if self.ok(&format!("SET_NETWORK {id} {key} {}", join_bssids(list))) {
                self.key = Some(key);
                return true;
            }
        }
        false
    }

    /// Connects again to the best allowed network. Output: accepted.
    fn reassociate(&mut self) -> bool {
        self.ok("REASSOCIATE")
    }

    /// Connects to block `id` only. Output: accepted.
    fn select(&mut self, id: &str) -> bool {
        self.ok(&format!("SELECT_NETWORK {id}"))
    }

    /// Allows block `id` again. Output: accepted.
    fn enable(&mut self, id: &str) -> bool {
        self.ok(&format!("ENABLE_NETWORK {id}"))
    }
}

/// Parses `STATUS`. Output: `None` when the reply holds no state (a refusal).
pub fn parse_status(text: &str) -> Option<Status> {
    let field = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('='));
    Some(Status {
        state: field("wpa_state")?.to_string(),
        ssid: field("ssid").map(decode_ssid),
        bssid: field("bssid").and_then(Bssid::parse),
        freq: field("freq").and_then(|f| f.parse().ok()).unwrap_or(0),
        id: field("id").map(str::to_string),
    })
}

/// Parses `SCAN_RESULTS`: a header, then `bssid freq level flags ssid` separated by tabs. Rows
/// without a readable address and level are left out.
pub fn parse_scan_results(text: &str) -> Vec<Radio> {
    text.lines()
        .filter_map(|line| {
            let mut f = line.splitn(5, '\t');
            let bssid = Bssid::parse(f.next()?)?;
            let freq = f.next()?.parse().ok()?;
            let level = f.next()?.parse().ok()?;
            f.next()?;
            Some(Radio { bssid, ssid: decode_ssid(f.next().unwrap_or_default()), freq, level })
        })
        .collect()
}

/// Parses `BSS RANGE=... MASK=0x1087`: `key=value` lines, each record starting at `id=`.
///
/// Output: (id, radio) of every complete record.
pub fn parse_bss(text: &str) -> Vec<(u64, Radio)> {
    let mut records: Vec<Vec<(&str, &str)>> = Vec::new();
    for (key, value) in text.lines().filter_map(|l| l.split_once('=')) {
        if key == "id" {
            records.push(Vec::new());
        }
        if let Some(r) = records.last_mut() {
            r.push((key, value));
        }
    }
    records.iter().filter_map(|r| bss_record(r)).collect()
}

/// One record of `parse_bss`; `None` when a field is missing (the reply was cut there).
fn bss_record(fields: &[(&str, &str)]) -> Option<(u64, Radio)> {
    let get = |key: &str| fields.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
    let radio = Radio {
        bssid: Bssid::parse(get("bssid")?)?,
        ssid: decode_ssid(get("ssid")?),
        freq: get("freq")?.parse().ok()?,
        level: get("level")?.parse().ok()?,
    };
    Some((get("id")?.parse().ok()?, radio))
}

/// Parses `LIST_NETWORKS`: a header, then `id ssid bssid flags` separated by tabs.
pub fn parse_networks(text: &str) -> Vec<SavedNet> {
    text.lines()
        .filter_map(|line| {
            let mut f = line.split('\t');
            let id = f.next().filter(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit()))?;
            let ssid = decode_ssid(f.next()?);
            let disabled = f.nth(1).unwrap_or_default().contains("[DISABLED]");
            Some(SavedNet { id: id.to_string(), ssid, disabled })
        })
        .collect()
}

/// The `RSSI` of `SIGNAL_POLL` in dBm; `None` when there is none (not connected, or a driver that
/// answers 0 or -9999 for "unknown").
pub fn parse_signal(text: &str) -> Option<i32> {
    let rssi = text.lines().find_map(|l| l.strip_prefix("RSSI="))?;
    rssi.trim().parse().ok().filter(|r| (-120..0).contains(r))
}

/// The `update_idx` values of a `BSS` reply.
fn parse_update_idx(text: &str) -> Vec<u64> {
    text.lines().filter_map(|l| l.strip_prefix("update_idx=")?.parse().ok()).collect()
}

/// What the reply to `SCAN` means: `FAIL-BUSY` is a scan already under way, not a fault.
fn parse_scan_reply(reply: Option<&str>) -> ScanOutcome {
    match reply.map(str::trim) {
        Some("OK") => ScanOutcome::Started,
        Some("FAIL-BUSY") => ScanOutcome::Busy,
        Some(other) => ScanOutcome::Refused(other.to_string()),
        None => ScanOutcome::Refused(String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::FakePort;
    use super::*;

    const STATUS: &str = include_str!("../../../tests/fixtures/linux/wifi/wpa_status.txt");
    const SCAN: &str = include_str!("../../../tests/fixtures/linux/wifi/wpa_scan_results.txt");
    const LIST: &str = include_str!("../../../tests/fixtures/linux/wifi/wpa_list_networks.txt");
    const BSS: &str = include_str!("../../../tests/fixtures/linux/wifi/wpa_bss.txt");

    /// The address `02:00:00:00:00:NN`.
    fn mac(n: u8) -> Bssid {
        Bssid::from_bytes(&[2, 0, 0, 0, 0, n]).unwrap()
    }

    mod parsers {
        use super::*;

        #[test]
        fn it_reads_status() {
            let s = parse_status(STATUS).unwrap();
            assert!(s.completed());
            assert_eq!(s.ssid.as_deref(), Some("lab-main"));
            assert_eq!(s.bssid, Some(mac(1)));
            assert_eq!(s.freq, 5180);
            assert_eq!(s.id.as_deref(), Some("0"));
        }

        #[test]
        fn it_has_no_status_in_a_refusal() {
            assert_eq!(parse_status("FAIL\n"), None);
        }

        #[test]
        fn it_reads_scan_results_with_odd_names() {
            let r = parse_scan_results(SCAN);
            let names: Vec<&str> = r.iter().map(|x| x.ssid.as_str()).collect();
            assert_eq!(names, ["lab-main", "lab guest  net", "café", ""]);
            assert_eq!(r[1].bssid, mac(2));
            assert_eq!((r[1].freq, r[1].level), (2437, -61));
        }

        #[test]
        fn it_decodes_names_the_same_in_every_reply() {
            let status = parse_status("wpa_state=COMPLETED\nssid=caf\\xc3\\xa9\n").unwrap();
            let listed = parse_networks("7\tcaf\\xc3\\xa9\tany\t\n");
            let scanned = parse_scan_results(SCAN);
            assert_eq!(status.ssid.as_deref(), Some("café"));
            assert_eq!(listed[0].ssid, "café");
            assert_eq!(scanned[2].ssid, "café");
        }

        #[test]
        fn it_reads_network_blocks_and_their_flags() {
            let n = parse_networks(LIST);
            assert_eq!(n.len(), 3);
            assert_eq!((n[1].id.as_str(), n[1].ssid.as_str(), n[1].disabled), ("1", "lab-guest", false));
            assert!(n[2].disabled);
        }

        #[test]
        fn it_drops_a_bss_record_that_was_cut() {
            let r = parse_bss(BSS);
            assert_eq!(r.len(), 2);
            assert_eq!(r[1].0, 5);
            assert_eq!(r[1].1.ssid, "lab guest  net");
        }

        #[test]
        fn it_reads_the_signal() {
            assert_eq!(parse_signal("RSSI=-58\nLINKSPEED=866\nNOISE=9999\n"), Some(-58));
            assert_eq!(parse_signal("RSSI=-9999\n"), None);
            assert_eq!(parse_signal("FAIL\n"), None);
        }
    }

    mod scanning {
        use super::*;

        #[test]
        fn it_tells_busy_from_refused() {
            assert_eq!(parse_scan_reply(Some("OK\n")), ScanOutcome::Started);
            assert_eq!(parse_scan_reply(Some("FAIL-BUSY\n")), ScanOutcome::Busy);
            assert_eq!(parse_scan_reply(Some("FAIL\n")), ScanOutcome::Refused("FAIL".into()));
            assert_eq!(parse_scan_reply(None), ScanOutcome::Refused(String::new()));
        }

        #[test]
        fn it_counts_radios_heard_after_the_mark() {
            let p = FakePort::new();
            p.then(BSS_UPDATE_IDX, "update_idx=3\nupdate_idx=9\n");
            p.then(BSS_UPDATE_IDX, "update_idx=3\nupdate_idx=10\nupdate_idx=11\n");
            let mut c = SocketClient::new(p);
            let mark = c.mark();
            assert_eq!(mark, 9);
            assert_eq!(c.heard_since(mark), 2);
        }

        #[test]
        fn it_pages_through_a_list_too_long_for_one_reply() {
            let p = FakePort::new();
            let row = |n: u8| format!("{}\t2412\t-50\t[ESS]\t{}\n", mac(n), "n".repeat(32));
            p.put("SCAN_RESULTS", &(0..60).map(row).collect::<String>());
            let rec = |n: u8| format!("id={n}\nbssid={}\nfreq=2412\nlevel=-50\nssid=n\n", mac(n));
            p.put("BSS RANGE=0- MASK=0x1087", &(0..60).map(rec).collect::<String>());
            p.put("BSS RANGE=60- MASK=0x1087", &(60..75).map(rec).collect::<String>());
            assert_eq!(SocketClient::new(p).radios().len(), 75);
        }
    }

    mod keep_off {
        use super::*;

        #[test]
        fn it_uses_the_current_name() {
            let p = FakePort::new();
            p.put("SET_NETWORK 0 bssid_ignore 02:00:00:00:00:01 02:00:00:00:00:02", "OK\n");
            p.put("SET_NETWORK 0 bssid_ignore ", "OK\n");
            let mut c = SocketClient::new(p);
            assert!(c.set_keep_off("0", &[mac(1), mac(2)]));
            assert!(c.set_keep_off("0", &[]));
        }

        #[test]
        fn it_falls_back_to_the_old_name_and_stays_there() {
            let p = FakePort::new();
            p.put("SET_NETWORK 0 bssid_ignore 02:00:00:00:00:01", "FAIL\n");
            p.put("SET_NETWORK 0 bssid_blacklist 02:00:00:00:00:01", "OK\n");
            p.put("GET_NETWORK 0 bssid_blacklist", "02:00:00:00:00:01");
            let mut c = SocketClient::new(p.clone());
            assert!(c.set_keep_off("0", &[mac(1)]));
            assert_eq!(c.keep_off("0"), [mac(1)]);
            assert!(!p.asked().contains(&"GET_NETWORK 0 bssid_ignore".to_string()));
        }

        #[test]
        fn it_reads_fail_as_an_empty_list() {
            let p = FakePort::new();
            p.put("GET_NETWORK 0 bssid_ignore", "FAIL\n");
            p.put("GET_NETWORK 0 bssid_blacklist", "FAIL\n");
            assert!(SocketClient::new(p).keep_off("0").is_empty());
        }
    }

    mod socket {
        use super::*;

        /// A fake supplicant that answers `count` commands with an event line and `PONG`.
        fn serve(path: &Path, count: usize) -> std::thread::JoinHandle<()> {
            let sock = UnixDatagram::bind(path).unwrap();
            std::thread::spawn(move || {
                let mut buf = [0u8; 512];
                for _ in 0..count {
                    let (_, from) = sock.recv_from(&mut buf).unwrap();
                    let to = from.as_pathname().unwrap();
                    sock.send_to(b"<3>CTRL-EVENT-SCAN-STARTED ", to).unwrap();
                    sock.send_to(b"PONG\n", to).unwrap();
                }
            })
        }

        #[test]
        fn it_skips_events_and_comes_back_after_a_restart() {
            let dir = tempfile::tempdir().unwrap();
            let (server, own) = (dir.path().join("wlan"), dir.path().join("own"));
            let first = serve(&server, 1);
            let mut port = SocketPort::at(&server, &own).unwrap();
            first.join().unwrap();
            fs::remove_file(&server).unwrap();
            let second = serve(&server, 1);
            assert_eq!(port.request("PING").as_deref(), Some("PONG\n"));
            second.join().unwrap();
            drop(port);
            assert_eq!(fs::read_dir(&own).unwrap().count(), 0);
        }

        #[test]
        fn it_never_takes_a_late_reply_for_the_next_answer() {
            let dir = tempfile::tempdir().unwrap();
            let (server, own) = (dir.path().join("wlan"), dir.path().join("own"));
            let sock = UnixDatagram::bind(&server).unwrap();
            let supplicant = std::thread::spawn(move || {
                let mut buf = [0u8; 512];
                let mut reply = |text: &[u8], delay: Duration| {
                    let (_, from) = sock.recv_from(&mut buf).unwrap();
                    std::thread::sleep(delay);
                    // A client that gave up may be gone, which a real supplicant ignores too.
                    let _ = sock.send_to(text, from.as_pathname().unwrap());
                };
                reply(b"PONG\n", Duration::ZERO);
                // Busy for longer than the reply limit: this answer comes after the next question.
                reply(b"OK\n", REPLY_LIMIT + Duration::from_millis(500));
                reply(b"wpa_state=COMPLETED\n", Duration::ZERO);
            });
            let mut port = SocketPort::at(&server, &own).unwrap();
            assert_eq!(port.request("SCAN"), None);
            assert_eq!(port.request("STATUS").as_deref(), Some("wpa_state=COMPLETED\n"));
            supplicant.join().unwrap();
        }

        #[test]
        fn it_says_when_there_is_no_socket() {
            let dir = tempfile::tempdir().unwrap();
            let err = SocketPort::at(&dir.path().join("none"), dir.path()).err().unwrap();
            assert_eq!(err.kind(), io::ErrorKind::NotFound);
        }
    }
}
