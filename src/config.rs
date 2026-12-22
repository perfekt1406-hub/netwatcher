//! Settings: one table of every tunable, read from defaults, then an optional `KEY=VALUE` file,
//! then the environment (the environment wins), exactly the names the original scripts used.
//!
//! The file format is shell-compatible (`KEY=value`, `export KEY="value"`, `#` comments), so an
//! old shell config file still parses; unknown keys are ignored. An invalid value is an error:
//! the watcher refuses to start rather than run with a guess.

use std::collections::BTreeMap;
use std::fmt;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

/// Exit code for a configuration error (sysexits `EX_CONFIG`); service units do not restart on it.
pub const EXIT_CONFIG: i32 = 78;

/// One known setting: its name, default (empty = computed or unset) and meaning.
pub struct SettingDef {
    /// Environment / file name.
    pub key: &'static str,
    /// Default value as text ("" = none or computed per OS).
    pub default: &'static str,
    /// One-line meaning, shown by `netwatcher status` and in the docs.
    pub meaning: &'static str,
}

/// Every setting the watcher reads. Names and defaults match the original scripts.
pub const SETTINGS: &[SettingDef] = &[
    SettingDef { key: "WIFI_IF", default: "", meaning: "Wi-Fi interface (empty: detected)" },
    SettingDef { key: "WIFI_GUARD_LOG", default: "", meaning: "log file, or - for stdout" },
    SettingDef {
        key: "WIFI_GUARD_LOGMAX",
        default: "1048576",
        meaning: "log size in bytes before it rotates",
    },
    SettingDef { key: "WIFI_GUARD_DB", default: "", meaning: "failed-radio file" },
    SettingDef {
        key: "WIFI_GUARD_STATE",
        default: "",
        meaning: "state file (reset ladder, speed-check pick)",
    },
    SettingDef { key: "WIFI_GUARD_PID", default: "", meaning: "pid file" },
    SettingDef { key: "WIFI_GUARD_PING", default: "1.1.1.1", meaning: "what \"the internet\" is (IPv4)" },
    SettingDef {
        key: "WIFI_GUARD_TCPPORT",
        default: "443",
        meaning: "TCP port to confirm the internet when ping is blocked",
    },
    SettingDef { key: "WIFI_GUARD_BONUS5", default: "10", meaning: "dB a 5 GHz radio counts more" },
    SettingDef { key: "WIFI_GUARD_FLOOR", default: "-84", meaning: "weaker radios are ignored (dBm)" },
    SettingDef { key: "WIFI_GUARD_HYST", default: "8", meaning: "dB better needed to move" },
    SettingDef {
        key: "WIFI_GUARD_GOOD",
        default: "-65",
        meaning: "at this signal or better, no periodic looks (dBm)",
    },
    SettingDef { key: "WIFI_GUARD_SCANWAIT", default: "6", meaning: "s to wait for a scan" },
    SettingDef {
        key: "WIFI_GUARD_CLEAN",
        default: "300",
        meaning: "answered pings in a row that erase a radio's record",
    },
    SettingDef {
        key: "WIFI_GUARD_NOTUP",
        default: "90",
        meaning: "s without a connection before reconnecting",
    },
    SettingDef {
        key: "WIFI_GUARD_LOOK",
        default: "600",
        meaning: "s between looks while the signal is weak",
    },
    SettingDef { key: "WIFI_GUARD_LOOK1", default: "3600", meaning: "the same on a network with one radio" },
    SettingDef { key: "WIFI_GUARD_BUSY", default: "6144", meaning: "B/s sent that count as a full line" },
    SettingDef {
        key: "WIFI_GUARD_SPEEDN",
        default: "3",
        meaning: "radios in the speed check (below 2 turns it off)",
    },
    SettingDef {
        key: "WIFI_GUARD_SPEEDTEST",
        default: "",
        meaning: "speed test command printing \"DOWN UP\" in B/s (empty: built in)",
    },
    SettingDef {
        key: "WIFI_GUARD_RESET",
        default: "adapter",
        meaning: "card reset: adapter, driver (Linux) or off",
    },
    SettingDef {
        key: "WIFI_GUARD_DRVRESET",
        default: "",
        meaning: "custom reset command, given the level 1 or 2",
    },
    SettingDef {
        key: "WIFI_GUARD_AFTERRESET",
        default: "",
        meaning: "command run after a driver reset (e.g. restart DHCP)",
    },
    SettingDef {
        key: "WIFI_GUARD_DRVPAT",
        default: "",
        meaning: "kernel-log pattern for card errors (empty: from the driver)",
    },
    SettingDef {
        key: "WIFI_GUARD_DRVGAP",
        default: "600",
        meaning: "s within which a second reset goes to level 2",
    },
    SettingDef { key: "WIFI_GUARD_DRVPAUSE", default: "3600", meaning: "s with no resets after level 2" },
    SettingDef { key: "WIFI_GUARD_BACKEND", default: "auto", meaning: "Wi-Fi stack: auto, wpa, nm, iwd" },
    SettingDef {
        key: "WIFI_HOME_NAMES",
        default: "",
        meaning: "network names of one LAN, separated by | (empty: off)",
    },
    SettingDef { key: "WIFI_HOME_CHECK", default: "30", meaning: "s between name-group checks" },
    SettingDef { key: "WIFI_HOME_DOWN", default: "60", meaning: "s without internet before switching names" },
    SettingDef { key: "WIFI_HOME_EVERY", default: "600", meaning: "s between stronger-name looks" },
    SettingDef { key: "WIFI_HOME_HYST", default: "12", meaning: "dB another name must be stronger" },
    SettingDef {
        key: "WIFI_HOME_OFF",
        default: "2400",
        meaning: "s a name that gave no internet is left alone",
    },
    SettingDef { key: "WIFI_HOME_SWITCH", default: "", meaning: "custom name-switch command, given NEW OLD" },
];

/// Where a setting's value came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The built-in default.
    Default,
    /// The config file.
    File,
    /// The environment.
    Env,
}

impl fmt::Display for Source {
    /// Writes `default`, `file` or `env`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Source::Default => "default",
            Source::File => "file",
            Source::Env => "env",
        })
    }
}

/// How the card is reset when it shows a fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetMode {
    /// Turn the Wi-Fi adapter off and on (every OS).
    Adapter,
    /// Rebind the driver, then also re-detect the device on its bus (Linux).
    Driver,
    /// Never reset.
    Off,
}

/// A configuration problem; the message names the setting and the bad value.
#[derive(Debug, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    /// Writes the message.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// All settings, parsed and checked.
#[derive(Clone, Debug)]
pub struct Settings {
    pub iface: Option<String>,
    pub log: String,
    pub log_max: u64,
    pub db: PathBuf,
    pub state: PathBuf,
    pub pid: PathBuf,
    pub ping: Ipv4Addr,
    pub tcp_port: u16,
    pub bonus5: i32,
    pub floor: i32,
    pub hyst: i32,
    pub good: i32,
    pub scanwait: f64,
    pub clean: u32,
    pub notup: u32,
    pub look: f64,
    pub look1: f64,
    pub busy: u64,
    pub speedn: usize,
    pub speedtest: Option<Vec<String>>,
    pub reset: ResetMode,
    pub drvreset: Option<Vec<String>>,
    pub afterreset: Option<Vec<String>>,
    pub drvpat: Option<String>,
    pub drvgap: i64,
    pub drvpause: i64,
    pub backend: String,
    pub home_names: Vec<String>,
    pub home_check: f64,
    pub home_down: f64,
    pub home_every: f64,
    pub home_hyst: i32,
    pub home_off: f64,
    pub home_switch: Option<Vec<String>>,
    /// The config file that was read, if any.
    pub file: Option<PathBuf>,
    /// Every known key with its effective value and source (for `status`).
    pub table: Vec<(&'static str, String, Source)>,
}

/// Default paths for this OS: (config file, log, failed-radio file, state file, pid file).
pub fn default_paths() -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
    if cfg!(windows) {
        // ProgramData: the machine-wide data folder; C:\ProgramData when the variable is missing.
        let base = PathBuf::from(std::env::var("ProgramData").unwrap_or_else(|_| "C:\\ProgramData".into()))
            .join("netwatcher");
        return (
            base.join("netwatcher.conf"),
            base.join("netwatcher.log"),
            base.join("radios"),
            base.join("state"),
            base.join("netwatcher.pid"),
        );
    }
    if cfg!(target_os = "macos") {
        let base = PathBuf::from("/Library/Application Support/netwatcher");
        return (
            PathBuf::from("/etc/netwatcher.conf"),
            PathBuf::from("/Library/Logs/netwatcher.log"),
            base.join("radios"),
            base.join("state"),
            PathBuf::from("/var/run/netwatcher.pid"),
        );
    }
    (
        PathBuf::from("/etc/netwatcher.conf"),
        PathBuf::from("/var/log/netwatcher.log"),
        PathBuf::from("/var/lib/netwatcher/radios"),
        PathBuf::from("/var/lib/netwatcher/state"),
        PathBuf::from("/run/netwatcher.pid"),
    )
}

/// Parses a shell-style `KEY=VALUE` file into a map. Lines that are not assignments are ignored.
///
/// Input: the file's text. Output: key → value (quotes removed, comments stripped).
pub fn parse_file(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for raw in text.lines() {
        let line = raw.trim();
        let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
        let Some((key, rest)) = line.split_once('=') else { continue };
        let key = key.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        out.insert(key.to_string(), unquote(rest));
    }
    out
}

/// Takes the value part of `KEY=value # comment`: a quoted string, or bare text up to a comment.
fn unquote(whole: &str) -> String {
    let rest = whole.trim_start();
    for q in ['"', '\''] {
        if let Some(body) = rest.strip_prefix(q) {
            return body.split(q).next().unwrap_or("").to_string();
        }
    }
    // A comment starts at a # after white space, also when nothing comes before it.
    let comment = whole.match_indices('#').map(|m| m.0).find(|i| whole[..*i].ends_with([' ', '\t']));
    let bare = &whole[..comment.unwrap_or(whole.len())];
    bare.trim().to_string()
}

/// Splits a command setting into argv without a shell: whitespace separates words, single or
/// double quotes group them, and a backslash escapes white space, a quote or a backslash (before
/// anything else it stays, as in a Windows path).
///
/// Input: `/opt/reset.sh "two words" x`. Output: `["/opt/reset.sh", "two words", "x"]`.
pub fn split_command(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, c) if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            (None, '"') | (None, '\'') => {
                quote = Some(c);
                started = true;
            }
            (Some(q), c) if c == q => quote = None,
            (_, '\\') => {
                let special = |n: &char| n.is_whitespace() || ['"', '\'', '\\'].contains(n);
                cur.push(chars.next_if(special).unwrap_or('\\'));
                started = true;
            }
            (_, c) => {
                cur.push(c);
                started = true;
            }
        }
    }
    if started {
        words.push(cur);
    }
    words
}

/// Looks up values: environment first, then the file, then the default.
struct Lookup<'a> {
    file: &'a BTreeMap<String, String>,
    env: &'a dyn Fn(&str) -> Option<String>,
    table: Vec<(&'static str, String, Source)>,
    errors: Vec<String>,
}

impl Lookup<'_> {
    /// The effective text value of `key` (recording its source for `status`). An empty value of a
    /// setting that has a default means the default, as in the original scripts.
    fn text(&mut self, key: &'static str) -> String {
        let def = SETTINGS.iter().find(|d| d.key == key).map(|d| d.default).unwrap_or("");
        let (value, source) = match ((self.env)(key), self.file.get(key)) {
            (Some(v), _) => (v, Source::Env),
            (None, Some(v)) => (v.clone(), Source::File),
            (None, None) => (def.to_string(), Source::Default),
        };
        let (value, source) =
            if value.is_empty() { (def.to_string(), Source::Default) } else { (value, source) };
        self.table.push((key, value.clone(), source));
        value
    }

    /// The value of `key` parsed as a number; records an error naming the key when it is not.
    fn num<T: std::str::FromStr + Default>(&mut self, key: &'static str) -> T {
        let raw = self.text(key);
        match raw.trim().parse::<T>() {
            Ok(v) => v,
            Err(_) => {
                self.errors.push(format!("{key}={raw:?} is not a number"));
                T::default()
            }
        }
    }

    /// The value of `key` as seconds; records an error when it is not a finite number.
    fn secs(&mut self, key: &'static str) -> f64 {
        let v: f64 = self.num(key);
        if !v.is_finite() {
            self.errors.push(format!("{key}={v} is not a number of seconds"));
        }
        v
    }

    /// The value of `key` as a path, or `fallback` when empty.
    fn path(&mut self, key: &'static str, fallback: PathBuf) -> PathBuf {
        let raw = self.text(key);
        if raw.is_empty() { fallback } else { PathBuf::from(raw) }
    }

    /// The value of `key` as a command argv, or `None` when empty.
    fn command(&mut self, key: &'static str) -> Option<Vec<String>> {
        let words = split_command(&self.text(key));
        if words.is_empty() { None } else { Some(words) }
    }
}

impl Settings {
    /// Loads settings from the defaults, the config file and the environment.
    ///
    /// Inputs: an explicit config path (`--config`), or `None` for `WIFI_GUARD_CONF` / the OS
    /// default; and an environment lookup (the real one is `std::env::var`). Output: the
    /// settings, or an error naming every bad value. A missing default file is fine; a missing
    /// file that was asked for by name is an error.
    pub fn load(
        explicit: Option<&Path>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Settings, ConfigError> {
        let def_conf = default_paths().0;
        let named = explicit.map(Path::to_path_buf).or_else(|| env("WIFI_GUARD_CONF").map(PathBuf::from));
        let path = named.clone().unwrap_or(def_conf);
        let (file, used) = match std::fs::read_to_string(&path) {
            Ok(text) => (parse_file(&text), Some(path.clone())),
            Err(e) if named.is_some() => {
                return Err(ConfigError(format!("cannot read the config file {}: {e}", path.display())));
            }
            Err(_) => (BTreeMap::new(), None),
        };
        Settings::from_sources(&file, used, env)
    }

    /// Builds settings from an already-read file map and an environment lookup.
    ///
    /// Inputs: file key/values, the file path they came from, the environment. Output: the
    /// settings, or an error naming every bad value.
    pub fn from_sources(
        file: &BTreeMap<String, String>,
        used: Option<PathBuf>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Settings, ConfigError> {
        let (_, def_log, def_db, def_state, def_pid) = default_paths();
        let mut l = Lookup { file, env, table: Vec::new(), errors: Vec::new() };

        let iface = Some(l.text("WIFI_IF")).filter(|s| !s.is_empty());
        let log = {
            let raw = l.text("WIFI_GUARD_LOG");
            if raw.is_empty() { def_log.display().to_string() } else { raw }
        };
        let log_max = l.num("WIFI_GUARD_LOGMAX");
        let db = l.path("WIFI_GUARD_DB", def_db);
        let state = l.path("WIFI_GUARD_STATE", def_state);
        let pid = l.path("WIFI_GUARD_PID", def_pid);
        let ping_raw = l.text("WIFI_GUARD_PING");
        let ping = ping_raw.parse::<Ipv4Addr>().unwrap_or_else(|_| {
            l.errors.push(format!("WIFI_GUARD_PING={ping_raw:?} is not an IPv4 address"));
            Ipv4Addr::new(1, 1, 1, 1)
        });
        let tcp_port = l.num("WIFI_GUARD_TCPPORT");
        let bonus5 = l.num("WIFI_GUARD_BONUS5");
        let floor = l.num("WIFI_GUARD_FLOOR");
        let hyst = l.num("WIFI_GUARD_HYST");
        let good = l.num("WIFI_GUARD_GOOD");
        let scanwait = l.secs("WIFI_GUARD_SCANWAIT");
        let clean = l.num("WIFI_GUARD_CLEAN");
        let notup = l.num("WIFI_GUARD_NOTUP");
        let look = l.secs("WIFI_GUARD_LOOK");
        let look1 = l.secs("WIFI_GUARD_LOOK1");
        let busy = l.num("WIFI_GUARD_BUSY");
        let speedn = l.num("WIFI_GUARD_SPEEDN");
        let speedtest = l.command("WIFI_GUARD_SPEEDTEST");
        let reset_raw = l.text("WIFI_GUARD_RESET");
        let reset = match reset_raw.as_str() {
            "adapter" => ResetMode::Adapter,
            "driver" => ResetMode::Driver,
            "off" => ResetMode::Off,
            other => {
                l.errors.push(format!("WIFI_GUARD_RESET={other:?} must be adapter, driver or off"));
                ResetMode::Adapter
            }
        };
        let drvreset = l.command("WIFI_GUARD_DRVRESET");
        let afterreset = l.command("WIFI_GUARD_AFTERRESET");
        let drvpat = Some(l.text("WIFI_GUARD_DRVPAT")).filter(|s| !s.is_empty());
        if let Some(p) = &drvpat {
            // regex::Regex::new: validates the pattern now rather than at the first card check.
            if regex::Regex::new(p).is_err() {
                l.errors.push(format!("WIFI_GUARD_DRVPAT={p:?} is not a valid pattern"));
            }
        }
        let drvgap = l.num("WIFI_GUARD_DRVGAP");
        let drvpause = l.num("WIFI_GUARD_DRVPAUSE");
        let backend = l.text("WIFI_GUARD_BACKEND");
        if !["auto", "wpa", "nm", "iwd"].contains(&backend.as_str()) {
            l.errors.push(format!("WIFI_GUARD_BACKEND={backend:?} must be auto, wpa, nm or iwd"));
        }
        let home_names: Vec<String> =
            l.text("WIFI_HOME_NAMES").split('|').map(str::to_string).filter(|s| !s.is_empty()).collect();
        if home_names.len() == 1 {
            l.errors.push("WIFI_HOME_NAMES needs at least two names separated by |".to_string());
        }
        let home_check = l.secs("WIFI_HOME_CHECK");
        let home_down = l.secs("WIFI_HOME_DOWN");
        let home_every = l.secs("WIFI_HOME_EVERY");
        let home_hyst = l.num("WIFI_HOME_HYST");
        let home_off = l.secs("WIFI_HOME_OFF");
        let home_switch = l.command("WIFI_HOME_SWITCH");

        if !l.errors.is_empty() {
            return Err(ConfigError(format!("invalid settings: {}", l.errors.join("; "))));
        }
        Ok(Settings {
            iface,
            log,
            log_max,
            db,
            state,
            pid,
            ping,
            tcp_port,
            bonus5,
            floor,
            hyst,
            good,
            scanwait,
            clean,
            notup,
            look,
            look1,
            busy,
            speedn,
            speedtest,
            reset,
            drvreset,
            afterreset,
            drvpat,
            drvgap,
            drvpause,
            backend,
            home_names,
            home_check,
            home_down,
            home_every,
            home_hyst,
            home_off,
            home_switch,
            file: used,
            table: l.table,
        })
    }

    /// Settings from defaults only (tests start from these and change fields).
    pub fn defaults() -> Settings {
        Settings::from_sources(&BTreeMap::new(), None, &|_| None).expect("built-in defaults are valid")
    }

    /// Every configured external command (for the trust check before running as root).
    pub fn commands(&self) -> Vec<&Vec<String>> {
        [&self.speedtest, &self.drvreset, &self.afterreset, &self.home_switch].into_iter().flatten().collect()
    }
}

/// Checks that a file the root service trusts can only be changed by root: owned by root and
/// not writable by group or others (Unix). Missing files are fine.
///
/// Input: a path. Output: `Err` naming the path and the problem.
#[cfg(unix)]
pub fn check_trusted(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = std::fs::metadata(path) else { return Ok(()) };
    if meta.uid() != 0 {
        return Err(format!("{} is not owned by root", path.display()));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(format!("{} can be changed by users other than root", path.display()));
    }
    Ok(())
}

/// On Windows the install step sets an Administrators-only ACL; nothing to check per file here.
#[cfg(not(unix))]
pub fn check_trusted(_path: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
    }

    fn with_file(text: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Settings, ConfigError> {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("n.conf");
        std::fs::write(&p, text).unwrap();
        Settings::load(Some(&p), env)
    }

    mod loading {
        use super::*;

        #[test]
        fn it_prefers_the_environment_over_the_file() {
            let s = with_file("WIFI_GUARD_HYST=6\n", &env_of(&[("WIFI_GUARD_HYST", "9")])).unwrap();
            assert_eq!(s.hyst, 9);
        }

        #[test]
        fn it_reads_export_and_quotes_and_comments() {
            let s = with_file("export WIFI_IF=\"wlp2s0\" # card\n", &env_of(&[])).unwrap();
            assert_eq!(s.iface.as_deref(), Some("wlp2s0"));
        }

        #[test]
        fn it_names_a_bad_value() {
            let e = with_file("WIFI_GUARD_FLOOR=abc\n", &env_of(&[])).unwrap_err();
            assert!(e.0.contains("WIFI_GUARD_FLOOR=\"abc\""));
        }

        #[test]
        fn it_ignores_unknown_keys_and_shell_lines() {
            let s = with_file("OTHER_TOOL=/run/other\nif true; then\nUNRELATED=1\n", &env_of(&[])).unwrap();
            assert_eq!(s.hyst, 8);
        }

        #[test]
        fn it_keeps_the_original_defaults() {
            let s = Settings::defaults();
            assert_eq!((s.bonus5, s.floor, s.hyst, s.good, s.clean, s.notup), (10, -84, 8, -65, 300, 90));
            assert_eq!((s.drvgap, s.drvpause, s.busy, s.speedn), (600, 3600, 6144, 3));
            assert_eq!((s.look, s.look1), (600.0, 3600.0));
            assert_eq!(s.ping, Ipv4Addr::new(1, 1, 1, 1));
            assert!(s.home_names.is_empty());
        }

        #[test]
        fn it_takes_the_default_for_an_empty_value() {
            let s = with_file("WIFI_GUARD_HYST=\nWIFI_GUARD_RESET=\n", &env_of(&[("WIFI_GUARD_PING", "")]));
            let s = s.unwrap();
            assert_eq!((s.hyst, s.reset, s.ping), (8, ResetMode::Adapter, Ipv4Addr::new(1, 1, 1, 1)));
        }

        #[test]
        fn it_drops_a_comment_after_an_empty_value() {
            let s = with_file("WIFI_IF= # detected\nWIFI_GUARD_HYST=6\t# dB\n", &env_of(&[])).unwrap();
            assert_eq!((s.iface, s.hyst), (None, 6));
        }

        #[test]
        fn it_refuses_seconds_that_are_not_finite() {
            for bad in ["nan", "inf"] {
                let file = BTreeMap::from([("WIFI_GUARD_SCANWAIT".to_string(), bad.to_string())]);
                assert!(Settings::from_sources(&file, None, &|_| None).is_err(), "{bad}");
            }
        }

        #[test]
        fn it_refuses_a_missing_named_file() {
            let e = Settings::load(Some(Path::new("/no/such/netwatcher.conf")), &env_of(&[])).unwrap_err();
            assert!(e.0.contains("cannot read"));
        }

        #[test]
        fn it_rejects_a_one_name_group() {
            let e = with_file("WIFI_HOME_NAMES=onlyone\n", &env_of(&[])).unwrap_err();
            assert!(e.0.contains("WIFI_HOME_NAMES"));
        }
    }

    mod commands {
        use super::*;

        #[test]
        fn it_splits_into_argv_without_a_shell() {
            assert_eq!(split_command("/opt/reset.sh --hard"), vec!["/opt/reset.sh", "--hard"]);
            assert_eq!(split_command("x 'two words' \"a b\""), vec!["x", "two words", "a b"]);
            assert_eq!(split_command("a\\ b ''"), vec!["a b", ""]);
            assert!(split_command("   ").is_empty());
        }

        #[test]
        fn it_keeps_the_backslashes_of_a_windows_path() {
            assert_eq!(split_command(r"C:\tools\reset.exe /q"), vec![r"C:\tools\reset.exe", "/q"]);
        }
    }

    #[cfg(unix)]
    mod trust {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        #[test]
        fn it_refuses_a_group_writable_file_when_not_root_owned() {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("c");
            std::fs::write(&p, "").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o664)).unwrap();
            assert!(check_trusted(&p).is_err());
        }

        #[test]
        fn it_accepts_a_missing_file() {
            assert!(check_trusted(Path::new("/no/such/file")).is_ok());
        }
    }
}
