//! The `netwatcher` command line: parses the arguments and runs `run`, `install`, `uninstall`,
//! `status`, `diagnose`, `version` and `help`.
//!
//! `run` is the watcher itself. It holds a file lock so only one instance runs, waits for a
//! Wi-Fi interface and stack to appear, and hands them to the engine. `status` and `diagnose`
//! only look: they never write state, take the lock or change the Wi-Fi, and work without root.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{Read, Seek, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::clock::{Clock, SystemClock, stamp, wall_now};
use crate::config::{ConfigError, EXIT_CONFIG, Settings, check_trusted, default_paths};
use crate::db::FailedRadios;
use crate::engine::{Engine, Parts};
use crate::logger::{Logger, Sink, escape};
use crate::platform::{self, Devices};
use crate::state::State;
use crate::types::Link;
use crate::{command, service, speedtest};

/// Exit code for a command line that makes no sense (sysexits `EX_USAGE`).
const EXIT_USAGE: i32 = 64;
/// Exit code of `diagnose` when there is no connected Wi-Fi to test.
const EXIT_NO_WIFI: i32 = 3;
/// Seconds between tries while no interface or stack is available.
const RETRY_SECS: f64 = 10.0;
/// Longest wait for a stopped watcher to end before a purge.
const END_LIMIT: Duration = Duration::from_secs(20);

/// What `help` prints.
const HELP: &str = "\
netwatcher: keeps this computer on the Wi-Fi access point that actually works

Usage: netwatcher [--config PATH] COMMAND

Commands:
  run                  watch the Wi-Fi until stopped (needs root or administrator)
  install              copy the program, then install and start the boot service (needs root)
  uninstall [--purge]  remove the service; --purge also removes logs and state (needs root)
  status               show the Wi-Fi stack, features, settings and failed radios
  diagnose [--speed]   test the router and the internet once; --speed adds a speed test
  version              show the version
  help                 show this text

Options:
  --config PATH        read settings from PATH instead of the default file

Exit codes: 0 success, 1 failure, 64 wrong usage, 78 bad settings. diagnose: 0 the link works,
1 the radio is bad, 2 the router answers but the internet does not, 3 no connected Wi-Fi.
";

/// A command with its own options.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Run,
    Install,
    Uninstall {
        purge: bool,
    },
    Status,
    Diagnose {
        speed: bool,
    },
    Version,
    Help,
    /// Started by the Windows service manager; not listed in the help.
    #[cfg(windows)]
    Service,
}

/// A parsed command line.
#[derive(Debug, PartialEq, Eq)]
struct Invocation {
    config: Option<PathBuf>,
    command: Command,
}

/// Runs the command line.
///
/// Input: the arguments without the program name. Output: the exit code.
pub fn main(args: impl Iterator<Item = OsString>) -> i32 {
    let inv = match parse(args) {
        Ok(inv) => inv,
        Err(e) => {
            eprintln!("netwatcher: {e}\nTry `netwatcher help`.");
            return EXIT_USAGE;
        }
    };
    let config = inv.config.as_deref();
    match inv.command {
        Command::Run => run(config),
        Command::Install => install(config),
        Command::Uninstall { purge } => uninstall(config, purge),
        Command::Status => status(config),
        Command::Diagnose { speed } => diagnose(config, speed),
        Command::Version => {
            let (arch, os) = (std::env::consts::ARCH, std::env::consts::OS);
            emit(&format!("netwatcher {} ({arch}-{os})\n", env!("CARGO_PKG_VERSION")));
            0
        }
        Command::Help => {
            emit(HELP);
            0
        }
        // windows::service::dispatch: runs the watcher under the service manager until stopped.
        #[cfg(windows)]
        Command::Service => crate::windows::service::dispatch(),
    }
}

/// Parses the arguments.
///
/// Output: the command and the global `--config`, or a sentence naming the bad argument.
fn parse(args: impl Iterator<Item = OsString>) -> Result<Invocation, String> {
    let (mut config, mut command, mut purge, mut speed) = (None, None, false, false);
    let mut args = args;
    while let Some(arg) = args.next() {
        let word = arg.to_string_lossy();
        if word == "--config" {
            let path = args.next().ok_or("--config needs a path")?;
            config = Some(PathBuf::from(path));
            continue;
        }
        if let Some(path) = word.strip_prefix("--config=") {
            config = Some(PathBuf::from(path));
            continue;
        }
        let named = match word.as_ref() {
            "--purge" => {
                purge = true;
                continue;
            }
            "--speed" => {
                speed = true;
                continue;
            }
            "run" => Command::Run,
            "install" => Command::Install,
            "uninstall" => Command::Uninstall { purge: false },
            "status" => Command::Status,
            "diagnose" => Command::Diagnose { speed: false },
            "version" | "--version" | "-V" => Command::Version,
            "help" | "--help" | "-h" => Command::Help,
            #[cfg(windows)]
            "service" => Command::Service,
            other => return Err(format!("unknown argument {other:?}")),
        };
        if command.is_some() {
            return Err(format!("one command at a time: {word:?} is extra"));
        }
        command = Some(named);
    }
    let command = match command.ok_or("no command given")? {
        Command::Uninstall { .. } => Command::Uninstall { purge: std::mem::take(&mut purge) },
        Command::Diagnose { .. } => Command::Diagnose { speed: std::mem::take(&mut speed) },
        other => other,
    };
    // Each option was taken above by the one command it belongs to.
    if purge {
        return Err("--purge only goes with uninstall".to_string());
    }
    if speed {
        return Err("--speed only goes with diagnose".to_string());
    }
    Ok(Invocation { config, command })
}

/// Prints to standard output. A closed pipe (`netwatcher status | head`) is not an error.
fn emit(text: &str) {
    let _ = std::io::stdout().write_all(text.as_bytes());
}

/// Reads one environment variable (the settings' environment lookup).
fn env(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// Reports a settings problem. Output: the exit code for it.
fn config_error(e: &ConfigError) -> i32 {
    eprintln!("netwatcher: {e}");
    EXIT_CONFIG
}

// ---- run ----

/// `netwatcher run`: runs the watcher in the foreground until Ctrl-C or a termination signal.
fn run(config: Option<&Path>) -> i32 {
    if let Err(code) = need_privilege("run") {
        return code;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    // ctrlc::set_handler: calls the closure on Ctrl-C, SIGTERM and SIGHUP.
    if let Err(e) = ctrlc::set_handler(move || flag.store(true, Ordering::SeqCst)) {
        eprintln!("netwatcher: cannot listen for stop signals: {e}");
        return 1;
    }
    run_watcher(config, stop)
}

/// Loads settings and runs the watcher until `stop` is set. Shared by `netwatcher run` and the
/// Windows service.
///
/// Inputs: an explicit config file, the stop flag. Output: exit code (0 stopped as asked, 78 bad
/// or untrusted settings, 1 anything else, such as another instance running).
pub fn run_watcher(config: Option<&Path>, stop: Arc<AtomicBool>) -> i32 {
    let cfg = match load_trusted(config, &env) {
        Ok(c) => c,
        Err(e) => {
            if cfg!(windows) {
                // A Windows service has no visible stderr, and the log setting itself may be bad.
                let sink = Sink::File { path: default_paths().1, max: 1 << 20 };
                Logger::new(sink).log(wall_now(), &format!("not started: {e}"));
            }
            return config_error(&e);
        }
    };
    if let Err(e) = make_folders(&cfg) {
        eprintln!("netwatcher: {e}");
        return 1;
    }
    // Held until this function returns; dropping it lets the next instance start.
    let _lock = match InstanceLock::take(&cfg.pid) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("netwatcher: {e}");
            return 1;
        }
    };
    let sink = match cfg.log.as_str() {
        "-" => Sink::Stdout,
        path => Sink::File { path: PathBuf::from(path), max: cfg.log_max },
    };
    let log = Logger::new(sink);
    // Waiting has its own clock: a sleep of the machine during it means nothing to the engine.
    let waiting = SystemClock::new(stop.clone());
    let mut open = || {
        platform::open(&cfg).or_else(|reason| {
            // platform::finish_cut_off_reset: a reset a killed watcher left halfway may be why.
            let Some(done) = platform::finish_cut_off_reset(&cfg) else { return Err(reason) };
            log.log(waiting.wall(), &format!("finishing an interrupted reset: {done}"));
            platform::open(&cfg)
        })
    };
    let Some(devices) = wait_for_devices(&mut open, &waiting, &log) else { return 0 };

    let flag = stop.clone();
    let clock = SystemClock::new(stop);
    let now = clock.wall();
    let parts = Parts {
        speed: speedtest::open(&devices.iface, &cfg),
        wifi: devices.wifi,
        net: devices.net,
        card: devices.card,
        clock: Box::new(clock),
        log,
        db: FailedRadios::open(&cfg.db, now),
        state: State::open(&cfg.state, now, cfg.drvpause),
    };
    // command::stop_on: programs still running when the flag is set are ended after 10 s.
    command::stop_on(Some(flag));
    // Engine::run: returns once the stop flag is set, after clearing its keep-off lists.
    Engine::new(cfg, parts).run();
    command::stop_on(None);
    0
}

/// Tries to open the Wi-Fi every 10 s until it works, logging the first failure only.
///
/// Inputs: the opener, the clock, the log. Output: the devices, or `None` when asked to stop.
fn wait_for_devices(
    open: &mut dyn FnMut() -> Result<Devices, String>,
    clock: &dyn Clock,
    log: &Logger,
) -> Option<Devices> {
    let mut logged = false;
    while !clock.stopping() {
        let reason = match open() {
            Ok(d) => return Some(d),
            Err(reason) => reason,
        };
        if !logged {
            log.log(
                clock.wall(),
                &format!("no Wi-Fi to watch yet ({reason}): trying again every {RETRY_SECS} s"),
            );
            logged = true;
        }
        clock.sleep(RETRY_SECS);
    }
    None
}

/// Loads the settings and, when running as root, checks that only root can change the config
/// file and the hook programs it names.
///
/// Inputs: an explicit config file, the environment. Output: the settings, or what is wrong.
fn load_trusted(
    config: Option<&Path>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Settings, ConfigError> {
    let cfg = Settings::load(config, env)?;
    if is_privileged() {
        untrusted(&cfg).map_or(Ok(()), |e| Err(ConfigError(format!("refusing to run as root: {e}"))))?;
    }
    Ok(cfg)
}

/// Looks for something the root service relies on that users other than root could change: the
/// config file, the hooks, and the folders of the state files (what the state file says about a
/// cut-off reset is written to `/sys`).
///
/// Input: the settings. Output: the first problem found.
fn untrusted(cfg: &Settings) -> Option<String> {
    let file = cfg.file.as_deref().and_then(untrusted_path);
    let folders = [&cfg.db, &cfg.state].into_iter().filter_map(|p| p.parent());
    file.or_else(|| cfg.commands().into_iter().find_map(|argv| untrusted_hook(argv)))
        .or_else(|| folders.into_iter().find_map(untrusted_folder))
}

/// Checks one hook. A bare program name is found through the fixed system `PATH`, so only a
/// program given as a path is checked, and every file among the arguments (`sh /path/script`).
///
/// Input: the hook's argv. Output: the first problem found.
fn untrusted_hook(argv: &[String]) -> Option<String> {
    let (program, args) = argv.split_first()?;
    let program = Path::new(program);
    if program.components().count() > 1 {
        if cfg!(unix) && !program.is_absolute() {
            return Some(format!("{} must be an absolute path", program.display()));
        }
        if let Some(e) = untrusted_path(program) {
            return Some(e);
        }
    }
    args.iter().map(Path::new).filter(|a| a.is_file()).find_map(untrusted_path)
}

/// Checks one path. Output: the path and the problem on the way to it, if any.
fn untrusted_path(path: &Path) -> Option<String> {
    // command::check_path: Ok when root alone controls every step of the path.
    command::check_path(path).err().map(|e| format!("{}: {e}", path.display()))
}

/// Checks a folder the watcher keeps state in. Even a sticky shared one (`/tmp`) is refused,
/// because others could create the files first. Output: the problem, if any.
fn untrusted_folder(dir: &Path) -> Option<String> {
    // check_trusted: owned by root and not writable by group or others; missing folders pass.
    command::check_path(dir).and_then(|()| check_trusted(dir)).err()
}

/// Creates the folders the watcher writes to, readable by their owner only. Existing folders
/// are left as they are (the log usually goes to the shared `/var/log`).
fn make_folders(cfg: &Settings) -> Result<(), String> {
    let mut folders: Vec<&Path> = [&cfg.db, &cfg.state, &cfg.pid].iter().filter_map(|p| p.parent()).collect();
    if cfg.log != "-" {
        folders.extend(Path::new(&cfg.log).parent());
    }
    if cfg!(target_os = "linux") && is_privileged() {
        folders.push(Path::new(service::RUNTIME_DIR));
    }
    for dir in folders.into_iter().filter(|d| !d.as_os_str().is_empty()) {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    Ok(())
}

// ---- single instance ----

/// The lock that keeps a second watcher from starting: the pid file, locked by the OS for as
/// long as this process lives, so a crash never leaves a stale lock behind.
struct InstanceLock {
    file: File,
}

impl InstanceLock {
    /// Locks the pid file and writes this process's id into it.
    ///
    /// Input: the pid file. Output: the lock, or a sentence (`already running (pid N)`).
    fn take(path: &Path) -> Result<InstanceLock, String> {
        let fail = |e: std::io::Error| format!("cannot use the pid file {}: {e}", path.display());
        let Some(mut file) = open_locked(path).map_err(fail)? else {
            let pid = read_pid(path).map_or("unknown".to_string(), |p| p.to_string());
            return Err(format!("already running (pid {pid})"));
        };
        file.set_len(0).map_err(fail)?;
        writeln!(file, "{}", std::process::id()).map_err(fail)?;
        Ok(InstanceLock { file })
    }
}

impl Drop for InstanceLock {
    /// Empties the pid file. It is not deleted: another instance may already have it open, and
    /// would then hold a lock on a file nobody else can find.
    fn drop(&mut self) {
        if let Err(e) = self.file.set_len(0).and_then(|()| self.file.rewind()) {
            eprintln!("netwatcher: cannot clear the pid file: {e}");
        }
    }
}

/// Opens and locks the pid file. Output: the file, or `None` when another process holds it.
#[cfg(unix)]
fn open_locked(path: &Path) -> std::io::Result<Option<File>> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let mut opts = File::options();
    // O_NOFOLLOW: a link planted at this path is refused rather than followed.
    opts.read(true).write(true).create(true).truncate(false).mode(0o600).custom_flags(libc::O_NOFOLLOW);
    let file = opts.open(path)?;
    // SAFETY: flock only takes a descriptor, which `file` keeps open during the call. The lock
    // lasts until the descriptor closes; child processes do not inherit it (close-on-exec).
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let e = std::io::Error::last_os_error();
    if e.kind() == std::io::ErrorKind::WouldBlock { Ok(None) } else { Err(e) }
}

/// Opens the pid file so that others may read but not write it, which locks it on Windows.
/// Output: the file, or `None` when another process holds it.
#[cfg(windows)]
fn open_locked(path: &Path) -> std::io::Result<Option<File>> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let mut opts = File::options();
    opts.read(true).write(true).create(true).truncate(false).share_mode(FILE_SHARE_READ);
    match opts.open(path) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Reads the process id in the pid file, if there is one and it is readable.
fn read_pid(path: &Path) -> Option<u32> {
    let mut text = String::new();
    File::open(path).ok()?.read_to_string(&mut text).ok()?;
    text.trim().parse().ok()
}

// ---- install and uninstall ----

/// `netwatcher install`: checks the settings the service will read, then installs it.
fn install(config: Option<&Path>) -> i32 {
    if let Err(code) = need_privilege("install") {
        return code;
    }
    // The service does not run in this folder, so it needs the absolute path.
    let config = match config.map(Path::canonicalize).transpose() {
        Ok(c) => c,
        Err(e) => return config_error(&ConfigError(format!("cannot read the config file: {e}"))),
    };
    // The service will not see this shell's environment either, so it is left out here.
    let cfg = match load_trusted(config.as_deref(), &|_| None) {
        Ok(c) => c,
        Err(e) => return config_error(&e),
    };
    // service::install: copies the program and registers the service; returns its steps.
    let code = report(service::install(config.as_deref()));
    if code == 0 {
        emit(&wifi_report(&cfg));
    }
    code
}

/// `netwatcher uninstall`: removes the service and, with `purge`, its logs and state.
fn uninstall(config: Option<&Path>, purge: bool) -> i32 {
    if let Err(code) = need_privilege("uninstall") {
        return code;
    }
    // Read first: with bad settings nothing should be half removed.
    // Trusted too: these settings name the files that root is about to delete.
    let cfg = match purge.then(|| load_trusted(config, &|_| None)).transpose() {
        Ok(c) => c,
        Err(e) => return config_error(&e),
    };
    let code = report(service::uninstall());
    let Some(cfg) = cfg else { return code };
    if !watcher_ended(&cfg.pid, END_LIMIT) {
        eprintln!("netwatcher: a watcher is still running: its logs and state were not removed");
        return 1;
    }
    // Logs and state can be purged even when the service itself was already gone.
    code.max(report(service::purge(&cfg)))
}

/// Waits until no watcher holds the pid file. Deleting it earlier would let a second one start.
///
/// Inputs: the pid file, the longest wait. Output: false when one still runs after that.
fn watcher_ended(pid: &Path, limit: Duration) -> bool {
    let end = Instant::now() + limit;
    while pid.exists() && matches!(open_locked(pid), Ok(None)) {
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    true
}

/// Prints the steps taken, or the error. Output: exit code 0 or 1.
fn report(result: Result<Vec<String>, String>) -> i32 {
    match result {
        Ok(lines) => {
            emit(&lines.iter().map(|l| format!("{l}\n")).collect::<String>());
            0
        }
        Err(e) => {
            eprintln!("netwatcher: {e}");
            1
        }
    }
}

// ---- status ----

/// `netwatcher status`: prints the Wi-Fi stack, features, settings and failed radios.
fn status(config: Option<&Path>) -> i32 {
    let cfg = match Settings::load(config, &env) {
        Ok(c) => c,
        Err(e) => return config_error(&e),
    };
    let mut out = format!("netwatcher {}\n", env!("CARGO_PKG_VERSION"));
    out.push_str(&instance_report(&cfg.pid));
    out.push_str(&wifi_report(&cfg));
    out.push_str(&settings_report(&cfg));
    out.push_str(&radios_report(&cfg.db));
    emit(&out);
    0
}

/// Says whether a watcher runs, from the pid file alone (the lock itself is never touched).
fn instance_report(path: &Path) -> String {
    match File::open(path) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return "Watcher: unknown (the pid file is only readable by root)\n".to_string();
        }
        _ => {}
    }
    match read_pid(path).filter(|pid| process_exists(*pid)) {
        Some(pid) => format!("Watcher: running (pid {pid})\n"),
        None => "Watcher: not running\n".to_string(),
    }
}

/// True when process `pid` exists.
#[cfg(unix)]
fn process_exists(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else { return false };
    // SAFETY: kill with signal 0 sends nothing; it only checks that the process exists. EPERM
    // means it exists but belongs to someone else.
    pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

/// On Windows the pid file is taken at its word: it is emptied whenever the watcher ends cleanly.
#[cfg(windows)]
fn process_exists(_pid: u32) -> bool {
    true
}

/// Describes the interface, the stack, the link and which features are off and why.
fn wifi_report(cfg: &Settings) -> String {
    // platform::open: finds the Wi-Fi interface and its stack, or says what is missing.
    let mut devices = match platform::open(cfg) {
        Ok(d) => d,
        Err(e) => return format!("Wi-Fi: not available ({})\n", escape(&e)),
    };
    let link = devices.wifi.link();
    let features = devices.wifi.caps().off_sentence().unwrap_or_else(|| "all features on".to_string());
    format!(
        "Wi-Fi interface: {}\nWi-Fi stack: {}\nLink: {}\nFeatures: {}\n",
        devices.iface,
        devices.wifi.name(),
        describe_link(&link, devices.wifi.signal()),
        escape(&features),
    )
}

/// One line about the link: its state and, when visible, network, radio and signal.
fn describe_link(link: &Link, signal: Option<i32>) -> String {
    if !link.connected() {
        return format!("{:?}", link.state);
    }
    let name = link.ssid.as_deref().map_or("(name hidden)".to_string(), |s| format!("'{}'", escape(s)));
    let radio = link.bssid.as_ref().map_or("(radio hidden)".to_string(), |b| b.to_string());
    let signal = signal.map_or(String::new(), |s| format!(", {s} dBm"));
    format!("connected to {name}, radio {radio}{signal}")
}

/// Lists every setting with its value and where that came from.
fn settings_report(cfg: &Settings) -> String {
    let default_file = default_paths().0;
    let mut out = match &cfg.file {
        Some(f) => format!("\nSettings (file: {}):\n", f.display()),
        // An unreadable default file loads like a missing one; say so rather than mislead.
        None if default_file.exists() => {
            format!("\nSettings ({} is not readable without root):\n", default_file.display())
        }
        None => format!("\nSettings (no file; {} is optional):\n", default_file.display()),
    };
    for (key, value, source) in &cfg.table {
        // These defaults depend on the OS, so the table holds an empty text for them.
        let value = match *key {
            "WIFI_GUARD_LOG" => cfg.log.clone(),
            "WIFI_GUARD_DB" => cfg.db.display().to_string(),
            "WIFI_GUARD_STATE" => cfg.state.display().to_string(),
            "WIFI_GUARD_PID" => cfg.pid.display().to_string(),
            _ => value.clone(),
        };
        // Writing to a String cannot fail.
        let _ = writeln!(out, "  {key}={} [{source}]", escape(&value));
    }
    out
}

/// Lists the failed radios.
///
/// The file is read here rather than through `FailedRadios::open`, which prunes old records and
/// writes the file back; `status` must not write.
fn radios_report(path: &Path) -> String {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return format!("\nFailed radios: cannot read {} ({e})\n", path.display()),
    };
    let lines: String = text.lines().filter_map(describe_radio).collect();
    if lines.is_empty() {
        return "\nFailed radios: none\n".to_string();
    }
    format!("\nFailed radios:\n{lines}")
}

/// One failed radio as a line for `status`, from its record `bssid fails until why`.
fn describe_radio(record: &str) -> Option<String> {
    let words: Vec<&str> = record.split_whitespace().collect();
    let [bssid, fails, until, why] = words.as_slice() else { return None };
    // clock::stamp: formats epoch seconds as local date and time.
    let until = stamp(until.parse().ok()?);
    Some(format!(
        "  {}: failed {} times, last {}, left alone until {}\n",
        escape(bssid),
        escape(fails),
        escape(why),
        until.trim_end()
    ))
}

// ---- diagnose ----

/// `netwatcher diagnose`: one router and internet test and, with `speed`, a speed test.
///
/// Output: the verdict as the exit code (see `HELP`). The engine gets a memory-only database,
/// state and log, and is never started or stopped, so nothing is written or changed.
fn diagnose(config: Option<&Path>, speed: bool) -> i32 {
    let cfg = match load_trusted(config, &env) {
        Ok(c) => c,
        Err(e) => return config_error(&e),
    };
    let mut devices = match platform::open(&cfg) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("netwatcher: no Wi-Fi to test ({})", escape(&e));
            return EXIT_NO_WIFI;
        }
    };
    let link = devices.wifi.link();
    let signal = devices.wifi.signal();
    emit(&format!("{}: {}\n", devices.iface, describe_link(&link, signal)));
    if !link.connected() {
        return EXIT_NO_WIFI;
    }
    let notes = Arc::new(Mutex::new(Vec::new()));
    let mut tester = speedtest::open(&devices.iface, &cfg);
    let parts = Parts {
        speed: speedtest::open(&devices.iface, &cfg),
        wifi: devices.wifi,
        net: devices.net,
        card: devices.card,
        clock: Box::new(SystemClock::new(Arc::new(AtomicBool::new(false)))),
        log: Logger::new(Sink::Memory(notes.clone())),
        db: FailedRadios::memory(),
        state: State::memory(),
    };
    // Engine::diagnose_once: pings the router and the internet; returns (verdict, sentence).
    let (rc, sentence) = Engine::new(cfg, parts).diagnose_once();
    // The engine logs when the internet answers only by TCP or through a VPN.
    for note in notes.lock().map(|n| n.clone()).unwrap_or_default() {
        emit(&format!("{note}\n"));
    }
    emit(&format!("{sentence}\nVerdict {rc}: {}\n", verdict(rc)));
    if speed {
        emit(&if tester.available() {
            let (down, up) = tester.run();
            format!("Speed: {} KB/s down, {} KB/s up\n", down / 1000, up / 1000)
        } else {
            "Speed: not tested, curl was not found\n".to_string()
        });
    }
    i32::from(rc)
}

/// What a verdict of the router and internet test means.
fn verdict(rc: u8) -> &'static str {
    match rc {
        0 => "the link works",
        2 => "the router answers, the internet beyond it does not",
        _ => "the radio is bad",
    }
}

// ---- privileges ----

/// Checks for root or administrator rights. Output: the exit code when they are missing.
fn need_privilege(command: &str) -> Result<(), i32> {
    if is_privileged() {
        return Ok(());
    }
    let who = if cfg!(windows) { "an administrator" } else { "root (try sudo)" };
    eprintln!("netwatcher: `{command}` must be run as {who}");
    Err(1)
}

/// True when running as root.
#[cfg(unix)]
fn is_privileged() -> bool {
    // SAFETY: geteuid takes nothing, touches no memory and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// True when running with administrator rights (an elevated token; LocalSystem has one too).
#[cfg(windows)]
fn is_privileged() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let mut token = HANDLE::default();
    let mut elevation = TOKEN_ELEVATION::default();
    let size = size_of::<TOKEN_ELEVATION>() as u32;
    let mut written = 0u32;
    // SAFETY: every pointer refers to a live local of the size passed with it, and the token
    // is closed exactly once, after its last use.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let out = Some((&raw mut elevation).cast());
        let read = GetTokenInformation(token, TokenElevation, out, size, &mut written);
        let _ = CloseHandle(token);
        read.is_ok() && elevation.TokenIsElevated != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses a command line given as words.
    fn parsed(words: &[&str]) -> Result<Invocation, String> {
        parse(words.iter().map(OsString::from))
    }

    mod arguments {
        use super::*;

        #[test]
        fn it_takes_config_before_or_after_the_command() {
            let want = Invocation { config: Some("/x".into()), command: Command::Status };
            assert_eq!(parsed(&["--config", "/x", "status"]).unwrap(), want);
            assert_eq!(parsed(&["status", "--config=/x"]).unwrap(), want);
        }

        #[test]
        fn it_takes_each_commands_own_option() {
            assert_eq!(
                parsed(&["uninstall", "--purge"]).unwrap().command,
                Command::Uninstall { purge: true }
            );
            assert_eq!(parsed(&["--speed", "diagnose"]).unwrap().command, Command::Diagnose { speed: true });
        }

        #[test]
        fn it_refuses_what_makes_no_sense() {
            for bad in [&[][..], &["frob"], &["run", "status"], &["run", "--purge"], &["status", "--config"]]
            {
                assert!(parsed(bad).is_err(), "{bad:?}");
            }
        }

        #[cfg(not(windows))]
        #[test]
        fn it_hides_service_outside_windows() {
            assert!(parsed(&["service"]).is_err());
        }
    }

    mod single_instance {
        use super::*;

        #[test]
        fn it_names_the_running_pid() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("pid");
            let held = InstanceLock::take(&path).unwrap();
            let refused = InstanceLock::take(&path).err().unwrap();
            assert_eq!(refused, format!("already running (pid {})", std::process::id()));
            drop(held);
            assert!(InstanceLock::take(&path).is_ok());
        }

        #[test]
        fn it_notices_a_watcher_that_still_runs() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("pid");
            assert!(watcher_ended(&path, Duration::ZERO));
            let held = InstanceLock::take(&path).unwrap();
            assert!(!watcher_ended(&path, Duration::ZERO));
            drop(held);
            assert!(watcher_ended(&path, Duration::ZERO));
        }

        #[test]
        fn it_ignores_a_stale_pid() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("pid");
            std::fs::write(&path, "99999999\n").unwrap();
            let _held = InstanceLock::take(&path).unwrap();
            assert_eq!(read_pid(&path), Some(std::process::id()));
        }
    }

    mod waiting {
        use super::*;
        use std::cell::{Cell, RefCell};

        /// A clock whose sleeps return at once and that asks to stop after `left` of them.
        struct CountingClock {
            left: Cell<u32>,
            slept: RefCell<Vec<f64>>,
        }

        impl Clock for CountingClock {
            fn wall(&self) -> i64 {
                0
            }
            fn mono(&self) -> f64 {
                0.0
            }
            fn sleep(&self, secs: f64) {
                self.slept.borrow_mut().push(secs);
                self.left.set(self.left.get() - 1);
            }
            fn stopping(&self) -> bool {
                self.left.get() == 0
            }
            fn take_jump(&self) -> bool {
                false
            }
        }

        #[test]
        fn it_retries_every_ten_seconds_and_logs_once() {
            let clock = CountingClock { left: Cell::new(3), slept: RefCell::default() };
            let lines = Arc::new(Mutex::new(Vec::new()));
            let mut tries = 0;
            let mut open = || {
                tries += 1;
                Err(format!("reason {tries}"))
            };
            let got = wait_for_devices(&mut open, &clock, &Logger::new(Sink::Memory(lines.clone())));
            assert!(got.is_none());
            assert_eq!(tries, 3);
            assert_eq!(*clock.slept.borrow(), [10.0, 10.0, 10.0]);
            let lines = lines.lock().unwrap();
            assert_eq!(lines.len(), 1);
            assert!(lines[0].ends_with("no Wi-Fi to watch yet (reason 1): trying again every 10 s"));
        }
    }

    mod running {
        use super::*;

        /// Writes a config whose files all live in `dir`, plus `extra` lines. Output: its path.
        fn config_in(dir: &Path, extra: &str) -> PathBuf {
            let at = |name: &str| dir.join(name).display().to_string();
            let text = format!(
                "WIFI_GUARD_LOG='{}'\nWIFI_GUARD_DB='{}'\nWIFI_GUARD_STATE='{}'\nWIFI_GUARD_PID='{}'\n{extra}",
                at("log"),
                at("radios"),
                at("state"),
                at("pid")
            );
            let path = dir.join("conf");
            std::fs::write(&path, text).unwrap();
            path
        }

        #[test]
        fn it_exits_78_on_a_bad_setting() {
            let dir = tempfile::tempdir().unwrap();
            let conf = config_in(dir.path(), "WIFI_GUARD_FLOOR=abc\n");
            assert_eq!(run_watcher(Some(&conf), Arc::new(AtomicBool::new(true))), EXIT_CONFIG);
        }

        #[test]
        fn it_refuses_a_second_instance() {
            let dir = tempfile::tempdir().unwrap();
            let conf = config_in(dir.path(), "");
            let _held = InstanceLock::take(&dir.path().join("pid")).unwrap();
            // The stop flag is set, so the test ends at once even if the lock did not hold.
            assert_eq!(run_watcher(Some(&conf), Arc::new(AtomicBool::new(true))), 1);
        }

        #[test]
        fn it_stops_cleanly_while_waiting() {
            let dir = tempfile::tempdir().unwrap();
            let conf = config_in(dir.path(), "");
            assert_eq!(run_watcher(Some(&conf), Arc::new(AtomicBool::new(true))), 0);
        }
    }

    #[cfg(unix)]
    mod trust {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        #[test]
        fn it_names_a_hook_others_can_change() {
            let dir = tempfile::tempdir().unwrap();
            let hook = dir.path().join("reset.sh");
            std::fs::write(&hook, "").unwrap();
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o777)).unwrap();
            let mut cfg = Settings::defaults();
            cfg.drvreset = Some(vec![hook.display().to_string()]);
            assert!(untrusted(&cfg).unwrap().contains("reset.sh"));
        }

        /// What `untrusted` says about a reset command given as `argv`.
        fn verdict_on(argv: &[&str]) -> Option<String> {
            let mut cfg = Settings::defaults();
            cfg.drvreset = Some(argv.iter().map(|w| w.to_string()).collect());
            untrusted(&cfg)
        }

        #[test]
        fn it_refuses_a_relative_hook() {
            assert!(verdict_on(&["./no-such-hook"]).unwrap().contains("absolute"));
        }

        #[test]
        fn it_refuses_a_missing_hook_that_others_could_create() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
            assert!(verdict_on(&[&dir.path().join("later.sh").display().to_string()]).is_some());
        }

        #[test]
        fn it_checks_the_script_given_to_an_interpreter() {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("reset.sh");
            std::fs::write(&script, "").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o777)).unwrap();
            assert!(verdict_on(&["sh", &script.display().to_string()]).is_some());
        }

        #[test]
        fn it_refuses_a_state_folder_others_can_change() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
            let mut cfg = Settings::defaults();
            cfg.state = dir.path().join("state");
            assert!(untrusted(&cfg).is_some());
        }

        #[test]
        fn it_leaves_bare_program_names_to_the_fixed_path() {
            let mut cfg = Settings::defaults();
            cfg.drvreset = Some(vec!["true".into()]);
            assert_eq!(untrusted(&cfg), None);
        }
    }

    mod reports {
        use super::*;

        #[test]
        fn it_lists_failed_radios_without_touching_the_file() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("radios");
            // Old enough that FailedRadios::open would prune it and rewrite the file.
            let text = "02:00:00:00:00:01 2 1000 drops\n";
            std::fs::write(&path, text).unwrap();
            assert!(radios_report(&path).contains("02:00:00:00:00:01: failed 2 times, last drops"));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }

        #[test]
        fn it_shows_settings_with_their_source() {
            let out = settings_report(&Settings::defaults());
            assert!(out.contains("WIFI_GUARD_HYST=8 [default]"));
        }
    }
}
