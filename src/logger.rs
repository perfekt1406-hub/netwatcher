//! The watcher's log: one plain sentence per line, prefixed `YYYY-MM-DD HH:MM:SS `, exactly as
//! the original shell watcher wrote it, so existing log readers and tests keep working.
//!
//! Lines go to a file (rotated to `<file>.1` past a size cap), to stdout (`-`), or to memory
//! (simulation tests). Every line is escaped for control characters first, so a network name
//! with a newline in it cannot forge extra log lines.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::clock::stamp;
#[cfg(unix)]
use crate::command::check_path;

/// Where log lines go.
#[derive(Clone)]
pub enum Sink {
    /// Append to a file, rotating to `<path>.1` once it is larger than `max` bytes.
    File { path: PathBuf, max: u64 },
    /// Print to standard output.
    Stdout,
    /// Keep in memory (tests read them back).
    Memory(Arc<Mutex<Vec<String>>>),
}

/// The log writer.
#[derive(Clone)]
pub struct Logger {
    sink: Sink,
    prefix: &'static str,
}

impl Logger {
    /// Creates a logger for `sink`.
    pub fn new(sink: Sink) -> Logger {
        Logger { sink, prefix: "" }
    }

    /// A logger whose lines start with `home: ` after the timestamp (name-group lines, as the
    /// original home script wrote them into the same file).
    pub fn home(&self) -> Logger {
        Logger { sink: self.sink.clone(), prefix: "home: " }
    }

    /// Writes one line stamped with the wall-clock time `wall`.
    ///
    /// Inputs: wall-clock seconds and the sentence. A failure to write is reported on stderr
    /// (a watcher that cannot log must still keep the Wi-Fi working).
    pub fn log(&self, wall: i64, msg: &str) {
        let line = format!("{} {}{}", stamp(wall), self.prefix, escape(msg));
        match &self.sink {
            // Not println: it panics when the other end is gone, and that would end the watcher.
            Sink::Stdout => drop(writeln!(std::io::stdout(), "{line}")),
            Sink::Memory(lines) => lines.lock().map(|mut v| v.push(line)).unwrap_or(()),
            Sink::File { path, max } => {
                if let Err(e) = append(path, *max, &line) {
                    // Not eprintln, for the same reason (the same full disk may hold both).
                    let note = format!("netwatcher: cannot write the log {}: {e}", path.display());
                    let _ = writeln!(std::io::stderr(), "{note}\n{line}");
                }
            }
        }
    }
}

/// Appends `line` to the file at `path`, rotating first when it has grown past `max` bytes.
fn append(path: &PathBuf, max: u64, line: &str) -> std::io::Result<()> {
    // fs::metadata: size of the current log; missing file counts as empty.
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if max > 0 && size > max {
        let mut old = path.clone().into_os_string();
        old.push(".1");
        // fs::rename: replaces any older rotated file in one step.
        std::fs::rename(path, PathBuf::from(old))?;
    }
    let mut file = open_private(path)?;
    writeln!(file, "{line}")
}

/// Opens `path` for appending, creating it readable by its owner only (0600 on Unix).
///
/// A link at `path` is refused unless only root can change where it leads: log folders are often
/// writable by a group, and a planted link would make root write to any file.
pub fn open_private(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        // command::check_path: Ok when root alone controls every step of the path.
        if check_path(path).is_err() {
            opts.custom_flags(libc::O_NOFOLLOW);
        }
    }
    opts.open(path)
}

/// Escapes control characters (newlines, tabs, escape sequences) as `\n`, `\t` or `\xNN`.
///
/// Input: any text, often from the radio environment. Output: a single printable line.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    mod logger {
        use super::*;

        #[test]
        fn it_writes_the_twenty_character_prefix_then_the_sentence() {
            let lines = Arc::new(Mutex::new(Vec::new()));
            Logger::new(Sink::Memory(lines.clone())).log(1_800_000_000, "started");
            let got = lines.lock().unwrap()[0].clone();
            assert_eq!(&got[20..], "started");
        }

        #[test]
        fn it_prefixes_home_lines() {
            let lines = Arc::new(Mutex::new(Vec::new()));
            Logger::new(Sink::Memory(lines.clone())).home().log(0, "x");
            assert!(lines.lock().unwrap()[0].ends_with("home: x"));
        }

        #[test]
        fn it_escapes_a_forged_newline() {
            let lines = Arc::new(Mutex::new(Vec::new()));
            Logger::new(Sink::Memory(lines.clone())).log(0, "on 'Evil\n2026-01-01 00:00:00 now on x'");
            let v = lines.lock().unwrap();
            assert_eq!(v.len(), 1);
            assert!(v[0].contains("Evil\\n2026"));
        }

        #[cfg(unix)]
        #[test]
        fn it_does_not_write_through_a_planted_link() {
            let dir = tempfile::tempdir().unwrap();
            let (path, target) = (dir.path().join("w.log"), dir.path().join("target"));
            std::fs::write(&target, "").unwrap();
            std::os::unix::fs::symlink(&target, &path).unwrap();
            Logger::new(Sink::File { path, max: 0 }).log(0, "x");
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "");
        }

        /// Runs itself again in a process of its own, whose standard output it then breaks.
        #[cfg(target_os = "linux")]
        #[test]
        fn it_survives_a_broken_standard_output() {
            use std::os::fd::AsRawFd;
            if std::env::var_os("NETWATCHER_BREAK_STDOUT").is_none() {
                let mut again = std::process::Command::new(std::env::current_exe().unwrap());
                again.args(["--exact", "--nocapture"]);
                again.arg("logger::tests::logger::it_survives_a_broken_standard_output");
                let out = again.env("NETWATCHER_BREAK_STDOUT", "1").output().unwrap();
                assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
                return;
            }
            let full = OpenOptions::new().write(true).open("/dev/full").unwrap();
            // SAFETY: dup and dup2 only take descriptors; both are open here.
            let kept = unsafe { libc::dup(1) };
            unsafe { libc::dup2(full.as_raw_fd(), 1) };
            let result = std::panic::catch_unwind(|| Logger::new(Sink::Stdout).log(0, "x"));
            // SAFETY: as above; this puts the real standard output back for the test runner.
            unsafe { libc::dup2(kept, 1) };
            assert!(result.is_ok());
        }

        #[test]
        fn it_rotates_past_the_cap() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("w.log");
            let log = Logger::new(Sink::File { path: path.clone(), max: 10 });
            log.log(0, "first line that is long enough");
            log.log(0, "second");
            assert!(dir.path().join("w.log.1").exists());
            let now = std::fs::read_to_string(&path).unwrap();
            assert!(now.contains("second") && !now.contains("first"));
        }
    }
}
