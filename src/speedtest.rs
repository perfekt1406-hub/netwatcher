//! The speed test of the link in use, and the HTTPS check that opens the speed check.
//!
//! The built-in test runs the system `curl` (present on every supported OS) against
//! Cloudflare's speed-test service, bound to the Wi-Fi: a download of up to 4 s, then an upload
//! of 64 KB for up to 10 s. The upload counts because on capped networks it is what breaks
//! first. `WIFI_GUARD_SPEEDTEST` swaps in a custom command that prints `DOWN UP` in B/s.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::command;
use crate::config::Settings;
use crate::platform::SpeedTest;

/// The download: 5 MB, more than any tested link moves in the time allowed.
const DOWN_URL: &str = "https://speed.cloudflare.com/__down?bytes=5000000";
/// The upload endpoint.
const UP_URL: &str = "https://speed.cloudflare.com/__up";
/// An empty download, used to see whether an HTTPS request completes at all.
const REACH_URL: &str = "https://speed.cloudflare.com/__down?bytes=0";
/// Longest download, in seconds.
const DOWN_SECS: u32 = 4;
/// Longest upload, in seconds.
const UP_SECS: u32 = 10;
/// Longest reachability check, in seconds. Generous: on a slow, lossy link the TLS handshake alone
/// was seen to take 3 to 6 s.
const REACH_SECS: u32 = 10;
/// Bytes uploaded.
const UP_BYTES: usize = 65536;
/// Longest run of a custom command.
const CUSTOM_LIMIT: Duration = Duration::from_secs(60);
/// What curl prints after a transfer, also after one it cut off itself.
const REPORT: &str = "%{http_code} %{size_download} %{size_upload} %{time_total}";

/// Builds the speed test for `iface`: the custom command when set, else the built-in one.
///
/// Inputs: the Wi-Fi interface name, the settings. Output: the speed test.
pub fn open(iface: &str, cfg: &Settings) -> Box<dyn SpeedTest> {
    let curl = Curl { program: curl_program(), iface: iface.to_string(), found: None };
    match &cfg.speedtest {
        Some(argv) => Box::new(CustomTest { argv: argv.clone(), curl }),
        None => Box::new(curl),
    }
}

/// The built-in speed test.
struct Curl {
    program: String,
    iface: String,
    /// Whether curl exists; looked up once.
    found: Option<bool>,
}

impl Curl {
    /// Runs one HTTPS request bound to the Wi-Fi.
    ///
    /// Inputs: URL, time limit in seconds, further curl arguments. Output: what was transferred,
    /// or `None` when curl did not run.
    fn request(&self, url: &str, secs: u32, extra: &[&str]) -> Option<Transfer> {
        let mut argv = curl_argv(&self.program, bind_target(&self.iface).as_deref(), secs);
        argv.extend(extra.iter().map(|s| s.to_string()));
        argv.push(url.to_string());
        // command::run: runs argv without a shell. curl stops itself at `secs`; the longer limit
        // here only catches a hung curl. Its exit status is ignored: a cut-off transfer is an
        // error to curl, but its report is what we want.
        let out = command::run(&argv, &[], Duration::from_secs(u64::from(secs) + 3));
        parse_report(&out.stdout)
    }
}

impl SpeedTest for Curl {
    /// Downloads, then uploads. Output: (down, up) in B/s, 0 where nothing got through.
    fn run(&mut self) -> (u64, u64) {
        let down = self.request(DOWN_URL, DOWN_SECS, &[]).map_or(0, |t| down_rate(&t));
        let body = match UploadFile::create(&std::env::temp_dir()) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("netwatcher: cannot write the speed test's upload file: {e}");
                return (down, 0);
            }
        };
        let data = format!("@{}", body.path.display());
        // An empty `Expect:` stops curl from waiting up to 1 s for a "100 Continue".
        let up = self.request(UP_URL, UP_SECS, &["-H", "Expect:", "--data-binary", &data]);
        (down, up.map_or(0, |t| up_rate(&t)))
    }

    /// True when a small HTTPS request completes with status 200.
    fn reachable(&mut self) -> bool {
        self.request(REACH_URL, REACH_SECS, &[]).is_some_and(|t| t.code == 200)
    }

    /// True when curl can be started.
    fn available(&mut self) -> bool {
        if let Some(found) = self.found {
            return found;
        }
        // command::run_words: `curl --version` exits 0 without touching the network.
        let found = command::run_words(&[&self.program, "--version"], Duration::from_secs(5)).ok;
        self.found = Some(found);
        found
    }
}

/// The user's own speed test command; reachability still uses curl.
struct CustomTest {
    argv: Vec<String>,
    curl: Curl,
}

impl SpeedTest for CustomTest {
    /// Runs the command and reads `DOWN UP` from its output; (0, 0) when it fails.
    fn run(&mut self) -> (u64, u64) {
        // command::run: direct argv, no shell, minimal environment.
        let out = command::run(&self.argv, &[], CUSTOM_LIMIT);
        if !out.ok {
            return (0, 0);
        }
        parse_custom(&out.stdout)
    }

    /// True when a small HTTPS request completes with status 200.
    fn reachable(&mut self) -> bool {
        self.curl.reachable()
    }

    /// A configured command counts as available.
    fn available(&mut self) -> bool {
        true
    }
}

/// One finished (or cut off) transfer as curl reports it.
#[derive(Debug, PartialEq)]
struct Transfer {
    code: u32,
    down: u64,
    up: u64,
    secs: f64,
}

/// Parses curl's report line (see `REPORT`). Output: `None` when it is not one.
fn parse_report(text: &str) -> Option<Transfer> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let [code, down, up, secs] = words.as_slice() else { return None };
    Some(Transfer {
        code: code.parse().ok()?,
        down: down.parse().ok()?,
        up: up.parse().ok()?,
        secs: secs.parse().ok()?,
    })
}

/// Download rate in B/s: bytes over time; 0 unless the server answered 200 (a captive portal's
/// page is not a measurement).
fn down_rate(t: &Transfer) -> u64 {
    if t.code != 200 || t.secs <= 0.0 { 0 } else { (t.down as f64 / t.secs) as u64 }
}

/// Upload rate in B/s: bytes over time when it completed with 200; otherwise what got out,
/// spread over the full time allowed.
fn up_rate(t: &Transfer) -> u64 {
    if t.code == 200 && t.secs > 0.0 { (t.up as f64 / t.secs) as u64 } else { t.up / u64::from(UP_SECS) }
}

/// Parses a custom command's `DOWN UP`; anything but exactly two whole numbers is (0, 0).
fn parse_custom(text: &str) -> (u64, u64) {
    let words: Vec<&str> = text.split_whitespace().collect();
    let [down, up] = words.as_slice() else { return (0, 0) };
    match (down.parse(), up.parse()) {
        (Ok(d), Ok(u)) => (d, u),
        _ => (0, 0),
    }
}

/// The curl arguments shared by every request.
///
/// Inputs: the program, what to bind to (if known), the time limit. Output: argv without a URL.
fn curl_argv(program: &str, bind: Option<&str>, secs: u32) -> Vec<String> {
    let secs = secs.to_string();
    let sink = if cfg!(windows) { "NUL" } else { "/dev/null" };
    // `-q` must come first: it skips the user's .curlrc. No proxy: the link itself is measured.
    let mut words = vec![program, "-q", "-s", "-o", sink, "-w", REPORT, "--noproxy", "*"];
    words.extend(["--proto", "=https", "--max-time", &secs]);
    if let Some(b) = bind {
        words.extend(["--interface", b]);
    }
    words.into_iter().map(str::to_string).collect()
}

/// What `--interface` gets on Unix: the interface name, marked so that curl never takes it for a
/// host name.
#[cfg(not(windows))]
fn bind_target(iface: &str) -> Option<String> {
    Some(format!("if!{iface}"))
}

/// What `--interface` gets on Windows, where curl takes no interface names: the Wi-Fi's IPv4
/// address, or nothing (the default route) when it is not known.
#[cfg(windows)]
fn bind_target(iface: &str) -> Option<String> {
    adapter::ipv4_of(iface).map(|ip| format!("host!{ip}"))
}

/// The curl to run: found through the fixed `PATH` of `crate::command` on Unix; the one that
/// ships in System32 on Windows, so nothing placed earlier in the search order is picked.
fn curl_program() -> String {
    if !cfg!(windows) {
        return "curl".to_string();
    }
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    format!("{root}\\System32\\curl.exe")
}

/// The upload's body in a private temporary file, deleted when dropped.
struct UploadFile {
    path: PathBuf,
}

impl UploadFile {
    /// Creates the file in `dir` under an unpredictable name, readable by its owner only.
    ///
    /// Output: the file, filled with `UP_BYTES` random bytes, or the I/O error.
    fn create(dir: &Path) -> std::io::Result<UploadFile> {
        // RandomState: std's randomly keyed hasher; a cheap source of unpredictable numbers.
        let random = RandomState::new();
        let path = dir.join(format!("netwatcher-{:016x}", random.hash_one("name")));
        let mut opts = std::fs::OpenOptions::new();
        // create_new: fails when the name exists, so a planted file or link is never followed.
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&path)?;
        // Built before writing, so a failed write still deletes the file.
        let made = UploadFile { path };
        // Random bytes: a VPN or proxy that compresses must not make the link look faster.
        let body: Vec<u8> = (0..UP_BYTES / 8).flat_map(|i| random.hash_one(i).to_le_bytes()).collect();
        file.write_all(&body)?;
        Ok(made)
    }
}

impl Drop for UploadFile {
    /// Deletes the file.
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(&self.path) {
            eprintln!("netwatcher: cannot delete {}: {e}", self.path.display());
        }
    }
}

/// Finds the Wi-Fi adapter's IPv4 address on Windows.
#[cfg(windows)]
mod adapter {
    use std::net::Ipv4Addr;

    use windows::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
        IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    /// The IPv4 address of the adapter called `iface`.
    ///
    /// Input: the adapter's connection name, description or GUID (with or without braces).
    /// Output: its first IPv4 address, or `None`.
    pub fn ipv4_of(iface: &str) -> Option<Ipv4Addr> {
        let mut size: u32 = 32 * 1024;
        // Two tries: the first may report that the list needs a larger buffer.
        for _ in 0..2 {
            // u64 elements keep the buffer aligned for the structures written into it.
            let mut buf = vec![0u64; (size as usize).div_ceil(8)];
            let head = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
            let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
            // SAFETY: `head` points to `size` writable, aligned bytes, and `size` outlives the
            // call. GetAdaptersAddresses fills a linked list inside that buffer; 0 = success.
            let rc =
                unsafe { GetAdaptersAddresses(u32::from(AF_INET.0), flags, None, Some(head), &mut size) };
            if rc == 0 {
                // SAFETY: the call succeeded, so `head` starts a valid list living in `buf`.
                return unsafe { find(head, iface) };
            }
        }
        None
    }

    /// Walks the adapter list for `iface` and returns its first IPv4 address.
    ///
    /// # Safety
    /// `head` must be null or start a list filled by `GetAdaptersAddresses` that is still alive.
    unsafe fn find(head: *const IP_ADAPTER_ADDRESSES_LH, iface: &str) -> Option<Ipv4Addr> {
        let wanted = iface.trim_matches(['{', '}']);
        let mut next = head;
        // SAFETY: every pointer followed is null-checked or a string the API always sets.
        unsafe {
            while let Some(a) = next.as_ref() {
                let names = [
                    a.FriendlyName.to_string().unwrap_or_default(),
                    a.Description.to_string().unwrap_or_default(),
                    a.AdapterName.to_string().unwrap_or_default(),
                ];
                next = a.Next;
                if !names.iter().any(|n| n.trim_matches(['{', '}']).eq_ignore_ascii_case(wanted)) {
                    continue;
                }
                let addr = a.FirstUnicastAddress.as_ref()?.Address.lpSockaddr;
                // Only AF_INET was asked for, so the address is a SOCKADDR_IN.
                let v4 = addr.cast::<SOCKADDR_IN>().as_ref()?;
                return Some(Ipv4Addr::from(v4.sin_addr.S_un.S_addr.to_ne_bytes()));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod rates {
        use super::*;

        #[test]
        fn it_divides_a_download_by_its_time() {
            let t = parse_report("200 2000000 0 4.000").unwrap();
            assert_eq!(down_rate(&t), 500_000);
        }

        #[test]
        fn it_ignores_a_portals_page() {
            assert_eq!(down_rate(&parse_report("302 2000 0 0.1").unwrap()), 0);
        }

        #[test]
        fn it_divides_a_finished_upload_by_its_time() {
            assert_eq!(up_rate(&parse_report("200 0 65536 2.0").unwrap()), 32_768);
        }

        #[test]
        fn it_spreads_a_cut_off_upload_over_ten_seconds() {
            assert_eq!(up_rate(&parse_report("000 0 40000 10.001").unwrap()), 4_000);
        }

        #[test]
        fn it_rejects_a_report_that_is_not_one() {
            assert_eq!(parse_report(""), None);
            assert_eq!(parse_report("200 x 0 1"), None);
        }
    }

    mod custom_output {
        use super::*;

        #[test]
        fn it_reads_two_numbers() {
            assert_eq!(parse_custom("300000 5000\n"), (300_000, 5_000));
        }

        #[test]
        fn it_is_zero_for_anything_else() {
            for bad in ["abc", "", "1", "1 2 3", "-1 5", "1 x"] {
                assert_eq!(parse_custom(bad), (0, 0), "{bad:?}");
            }
        }
    }

    mod curl_arguments {
        use super::*;

        #[test]
        fn it_skips_curlrc_first_and_binds() {
            let argv = curl_argv("curl", Some("if!wlan9"), 4);
            assert_eq!(argv[1], "-q");
            assert!(argv.windows(2).any(|w| w == ["--interface", "if!wlan9"]));
            assert!(argv.windows(2).any(|w| w == ["--max-time", "4"]));
        }
    }

    mod upload_file {
        use super::*;

        #[test]
        fn it_is_filled_and_deleted_afterwards() {
            let dir = tempfile::tempdir().unwrap();
            let f = UploadFile::create(dir.path()).unwrap();
            let path = f.path.clone();
            assert_eq!(std::fs::metadata(&path).unwrap().len(), UP_BYTES as u64);
            drop(f);
            assert!(!path.exists());
        }

        #[cfg(unix)]
        #[test]
        fn it_is_private() {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let f = UploadFile::create(dir.path()).unwrap();
            assert_eq!(std::fs::metadata(&f.path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[cfg(unix)]
    mod custom_command {
        use super::*;

        /// Opens the speed test with `command` as the custom one.
        fn with(command: &[&str]) -> Box<dyn SpeedTest> {
            let mut cfg = Settings::defaults();
            cfg.speedtest = Some(command.iter().map(|s| s.to_string()).collect());
            open("wlan9", &cfg)
        }

        #[test]
        fn it_runs_and_parses() {
            let mut t = with(&["echo", "300000 5000"]);
            assert!(t.available());
            assert_eq!(t.run(), (300_000, 5_000));
        }

        #[test]
        fn it_is_zero_when_the_command_fails() {
            assert_eq!(with(&["sh", "-c", "echo 1 2; exit 1"]).run(), (0, 0));
        }
    }
}
