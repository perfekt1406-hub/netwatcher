//! Card errors in the Linux kernel log (`klog_errs` of the original watcher).
//!
//! Reads `/dev/kmsg` directly, so no `dmesg` program is needed. Its timestamps and
//! `CLOCK_MONOTONIC` both stand still while the machine sleeps, so "the last 5 minutes" is judged
//! on one clock; the time since boot (`/proc/uptime`) would run ahead after every suspend.

use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;

use regex::{Regex, RegexBuilder};

/// Longest error text handed to the log, in characters.
const MAX_TEXT: usize = 120;
/// Larger than any single record the kernel returns; a smaller buffer would fail with EINVAL.
const RECORD_SIZE: usize = 16 * 1024;

/// One kernel message.
#[derive(Debug, PartialEq)]
struct Record<'a> {
    /// Seconds on the kernel log's clock.
    time: f64,
    /// The message, without the device details that follow it.
    text: &'a str,
}

/// The pattern that marks a line as a card error.
///
/// Inputs: the `WIFI_GUARD_DRVPAT` setting, which wins, and the card's driver. Output: the
/// pattern (ignoring case), or `None` without a setting and a driver to build it from.
///
/// rtw89 keeps the original's field-tested pattern. For other drivers only the crash phrases
/// count: plain "failed to" and "error" appear in routine lines of some of them.
pub fn pattern(setting: Option<&str>, driver: Option<&str>) -> Option<Regex> {
    let text = match (setting, driver) {
        (Some(p), _) => p.to_string(),
        (None, Some(d)) if d.starts_with("rtw89") => {
            "rtw89.*(firmware failed|fw crash|failed to|timed out|timeout|hardware restart|ser catches|error)"
                .to_string()
        }
        (None, Some(d)) => format!(
            "{}.*(firmware failed|fw crash|firmware crash|microcode sw error|hardware restart|timed out|timeout|ser catches)",
            regex::escape(d)
        ),
        (None, None) => return None,
    };
    match RegexBuilder::new(&text).case_insensitive(true).build() {
        Ok(re) => Some(re),
        Err(e) => {
            // The settings are checked at start, so this only happens for an oversized pattern.
            eprintln!("netwatcher: the kernel-log pattern cannot be used: {e}");
            None
        }
    }
}

/// Parses a record: `priority,sequence,microseconds,flags[,...];text`, then detail lines.
fn parse(raw: &str) -> Option<Record<'_>> {
    let (head, body) = raw.split_once(';')?;
    let micros: u64 = head.split(',').nth(2)?.parse().ok()?;
    Some(Record { time: micros as f64 / 1e6, text: body.lines().next().unwrap_or("") })
}

/// Counts the errors among `records`.
///
/// Inputs: raw records, oldest first; the pattern; the earliest time that counts. Output: how
/// many match, and the text of the last one, shortened.
fn count<S: AsRef<str>>(records: impl IntoIterator<Item = S>, pattern: &Regex, from: f64) -> (u32, String) {
    let mut found = (0, String::new());
    for raw in records {
        let Some(record) = parse(raw.as_ref()) else { continue };
        if record.time >= from && pattern.is_match(record.text) {
            found = (found.0 + 1, record.text.chars().take(MAX_TEXT).collect());
        }
    }
    found
}

/// Reads every record in the kernel's buffer, oldest first.
///
/// Output: the records, or the error (without root usually "Operation not permitted").
fn read_all() -> io::Result<Vec<String>> {
    // O_NONBLOCK: at the end of the buffer read() fails with EAGAIN instead of waiting for the
    // next message. A fresh open starts at the oldest record still held.
    let mut dev = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open("/dev/kmsg")?;
    let mut records = Vec::new();
    let mut buf = vec![0u8; RECORD_SIZE];
    loop {
        // Each read returns exactly one record.
        match dev.read(&mut buf) {
            Ok(0) => return Ok(records),
            Ok(n) => records.push(String::from_utf8_lossy(&buf[..n]).into_owned()),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(records),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            // EPIPE: records were overwritten while reading; the next read continues after them.
            Err(e) if e.raw_os_error() == Some(libc::EPIPE) => {}
            Err(e) => return Err(e),
        }
    }
}

/// Seconds on `CLOCK_MONOTONIC`, the clock the kernel log's timestamps follow.
fn monotonic() -> f64 {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: now is a valid, writable timespec. The call cannot fail for this clock, and if it
    // did, now would stay 0 and every record would count as recent.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as f64 + now.tv_nsec as f64 / 1e9
}

/// Card errors in the kernel log during the last `window` s.
///
/// Output: how many lines match `pattern` and the last one, or the error of reading the log.
pub fn errors(pattern: &Regex, window: f64) -> io::Result<(u32, String)> {
    Ok(count(read_all()?, pattern, monotonic() - window))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Splits a fixture into records: a new one starts at each line that is not indented.
    fn records(text: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for line in text.lines() {
            match out.last_mut() {
                Some(last) if line.starts_with(' ') => last.push_str(&format!("\n{line}")),
                _ => out.push(line.to_string()),
            }
        }
        out
    }

    mod parsing {
        use super::*;

        #[test]
        fn it_reads_the_time_and_drops_the_details() {
            let r = parse("3,201,950000000,-;iwlwifi: broken; badly\n SUBSYSTEM=pci").unwrap();
            assert_eq!(r, Record { time: 950.0, text: "iwlwifi: broken; badly" });
        }

        #[test]
        fn it_rejects_garbage() {
            assert_eq!(parse("no semicolon"), None);
            assert_eq!(parse("a,b,c,d;text"), None);
        }
    }

    mod counting {
        use super::*;

        const IWLWIFI: &str = include_str!("../../tests/fixtures/linux/sys/kmsg_iwlwifi");
        const RTW: &str = include_str!("../../tests/fixtures/linux/sys/kmsg_rtw");

        #[test]
        fn it_counts_only_crashes_inside_the_window() {
            let p = pattern(None, Some("iwlwifi")).unwrap();
            let (n, last) = count(records(IWLWIFI), &p, 700.0);
            assert_eq!(n, 1);
            assert_eq!(last, "iwlwifi 0000:03:00.0: Microcode SW error detected. Restarting 0x2000000.");
            assert_eq!(count(records(IWLWIFI), &p, 0.0).0, 2);
        }

        #[test]
        fn it_ignores_routine_failures_of_other_drivers() {
            let p = pattern(None, Some("rtw_8822ce")).unwrap();
            assert_eq!(count(records(RTW), &p, 0.0), (0, String::new()));
        }

        #[test]
        fn it_keeps_the_wide_pattern_for_rtw89() {
            let p = pattern(None, Some("rtw89_8852ce")).unwrap();
            let (n, last) = count(records(RTW), &p, 0.0);
            assert_eq!(n, 2);
            assert!(last.ends_with("failed to leave lps state"));
        }

        #[test]
        fn it_shortens_a_long_line() {
            let p = pattern(Some("x"), None).unwrap();
            let long = format!("3,1,1000000,-;{}", "x".repeat(500));
            assert_eq!(count([long], &p, 0.0).1.len(), MAX_TEXT);
        }
    }

    mod patterns {
        use super::*;

        #[test]
        fn it_lets_the_setting_win_and_ignores_case() {
            let p = pattern(Some("my card.*Broken"), Some("iwlwifi")).unwrap();
            assert!(p.is_match("MY CARD is broken"));
            assert!(!p.is_match("iwlwifi: Microcode SW error"));
        }

        #[test]
        fn it_has_none_without_a_driver() {
            assert!(pattern(None, None).is_none());
        }
    }

    mod live {
        use super::*;

        #[test]
        fn it_reads_the_log_or_says_why_not() {
            // Allowed or not depends on the machine; neither may panic or hang.
            let p = pattern(Some("no line says this"), None).unwrap();
            match errors(&p, 300.0) {
                Ok(found) => assert_eq!(found.0, 0),
                Err(e) => assert!(e.raw_os_error().is_some()),
            }
        }
    }
}
