//! The failed-radio DB: one line per radio, `bssid fails until why`, the same format the
//! original watcher kept.
//!
//! Each failure leaves a radio alone longer (600 / 2400 / 9600 / 38400 / 86400 s). Ten clean
//! minutes on a radio erase its record. The file is rewritten atomically. Two rules keep stale
//! wall-clock times from doing harm:
//! - an "until" more than a day ahead (the clock was set back) counts as now + 1 day, without
//!   rewriting the file, so the record is intact once the clock is right again;
//! - records whose "until" passed more than 7 days ago are dropped, so the file cannot grow forever.

use std::path::{Path, PathBuf};

/// Seconds a radio is left alone after its 1st, 2nd, 3rd, 4th and later failures.
pub const BACKOFF: [i64; 5] = [600, 2400, 9600, 38400, 86400];
/// The longest backoff; no "until" can legitimately be further ahead than this.
pub const MAX_BACKOFF: i64 = 86400;
/// Records whose time passed this long ago are pruned.
pub const PRUNE_AFTER: i64 = 7 * 86400;

/// One radio's record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Hardware address, as text.
    pub bssid: String,
    /// Failures so far.
    pub fails: u32,
    /// Wall-clock time until which the radio is left alone.
    pub until: i64,
    /// Why it failed last (one word: `no-connection`, `bad-link`, `drops`).
    pub why: String,
}

/// The failed-radio DB, held in memory and written through to its file.
pub struct FailedRadios {
    path: Option<PathBuf>,
    entries: Vec<Entry>,
}

impl FailedRadios {
    /// Opens the DB at `path` (a missing file is an empty DB) and prunes old records.
    ///
    /// Inputs: the file path, the current wall-clock time. Output: the DB.
    pub fn open(path: &Path, now: i64) -> FailedRadios {
        // fs::read_to_string: the whole file; a missing or unreadable file counts as empty.
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let mut db = FailedRadios { path: Some(path.to_path_buf()), entries: parse(&text) };
        let before = db.entries.len();
        db.entries.retain(|e| e.until >= now - PRUNE_AFTER);
        if db.entries.len() != before {
            db.save();
        }
        db
    }

    /// A DB that only lives in memory (for `status` without root, and tests).
    pub fn memory() -> FailedRadios {
        FailedRadios { path: None, entries: Vec::new() }
    }

    /// Failures recorded for `bssid` (0 when none).
    pub fn fails(&self, bssid: &str) -> u32 {
        self.entries.iter().find(|e| e.bssid == bssid).map(|e| e.fails).unwrap_or(0)
    }

    /// Time until which `bssid` is left alone, clamped to at most `now` + one day (0 when none).
    pub fn until(&self, bssid: &str, now: i64) -> i64 {
        self.entries.iter().find(|e| e.bssid == bssid).map(|e| e.until.min(now + MAX_BACKOFF)).unwrap_or(0)
    }

    /// True while `bssid` is being left alone.
    pub fn left_alone(&self, bssid: &str, now: i64) -> bool {
        self.fails(bssid) > 0 && now < self.until(bssid, now)
    }

    /// Records a failure of `bssid` for reason `why`.
    ///
    /// Inputs: radio, one-word reason, wall-clock now. Output: (failure count, seconds left alone).
    pub fn fail(&mut self, bssid: &str, why: &str, now: i64) -> (u32, i64) {
        let fails = self.fails(bssid) + 1;
        let secs = BACKOFF[(fails as usize - 1).min(BACKOFF.len() - 1)];
        self.put(Entry { bssid: bssid.to_string(), fails, until: now + secs, why: why.to_string() });
        (fails, secs)
    }

    /// Erases the record of `bssid`. Output: true when there was one.
    pub fn forget(&mut self, bssid: &str) -> bool {
        if self.fails(bssid) == 0 {
            return false;
        }
        self.entries.retain(|e| e.bssid != bssid);
        self.save();
        true
    }

    /// Replaces the record of `entry.bssid`, moving it to the end (newest last), and saves.
    pub fn put(&mut self, entry: Entry) {
        self.entries.retain(|e| e.bssid != entry.bssid);
        if entry.fails > 0 {
            self.entries.push(entry);
        }
        self.save();
    }

    /// Radios with failures, newest first, except `here`; radios in `heard` come first.
    ///
    /// Inputs: the radio in use, radios heard under the current network name, the cap.
    /// Output: up to `cap` BSSIDs for the keep-off list.
    pub fn keep_off_candidates(&self, here: Option<&str>, heard: &[String], cap: usize) -> Vec<String> {
        let failed: Vec<&Entry> =
            self.entries.iter().rev().filter(|e| e.fails > 0 && Some(e.bssid.as_str()) != here).collect();
        let (mut first, rest): (Vec<&Entry>, Vec<&Entry>) =
            failed.into_iter().partition(|e| heard.iter().any(|h| h == &e.bssid));
        first.extend(rest);
        first.into_iter().take(cap).map(|e| e.bssid.clone()).collect()
    }

    /// All records (for `status`).
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Writes the DB through a temp file and a rename, mode 0600; errors go to stderr.
    fn save(&self) {
        let Some(path) = &self.path else { return };
        let text: String =
            self.entries.iter().map(|e| format!("{} {} {} {}\n", e.bssid, e.fails, e.until, e.why)).collect();
        if let Err(e) = write_atomic(path, &text) {
            eprintln!("netwatcher: cannot write {}: {e}", path.display());
        }
    }
}

/// Parses DB text; malformed lines are skipped.
fn parse(text: &str) -> Vec<Entry> {
    text.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 3 {
                return None;
            }
            Some(Entry {
                bssid: f[0].to_ascii_lowercase(),
                fails: f[1].parse().ok()?,
                until: f[2].parse().ok()?,
                why: f.get(3).unwrap_or(&"-").to_string(),
            })
        })
        .filter(|e| e.fails > 0)
        .collect()
}

/// Writes `text` to `path` atomically (temp file in the same folder, then rename), mode 0600.
///
/// Inputs: destination and contents. Output: I/O errors.
pub fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        // fs::create_dir_all: makes the state folder on first use.
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".new");
    let tmp = PathBuf::from(tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    {
        use std::io::Write;
        let mut f = opts.open(&tmp)?;
        f.write_all(text.as_bytes())?;
    }
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn db_in(dir: &tempfile::TempDir, text: &str) -> FailedRadios {
        let p = dir.path().join("radios");
        std::fs::write(&p, text).unwrap();
        FailedRadios::open(&p, NOW)
    }

    mod failures {
        use super::*;

        #[test]
        fn it_backs_off_600_2400_9600_38400_86400() {
            let mut db = FailedRadios::memory();
            let secs: Vec<i64> = (0..6).map(|_| db.fail("02:00:00:00:02:00", "bad-link", NOW).1).collect();
            assert_eq!(secs, vec![600, 2400, 9600, 38400, 86400, 86400]);
            assert_eq!(db.fails("02:00:00:00:02:00"), 6);
        }

        #[test]
        fn it_forgets_only_what_it_has() {
            let mut db = FailedRadios::memory();
            assert!(!db.forget("02:00:00:00:01:00"));
            db.fail("02:00:00:00:01:00", "drops", NOW);
            assert!(db.forget("02:00:00:00:01:00"));
            assert_eq!(db.fails("02:00:00:00:01:00"), 0);
        }
    }

    mod file {
        use super::*;

        #[test]
        fn it_reads_the_original_format_and_writes_it_back() {
            let dir = tempfile::tempdir().unwrap();
            let mut db = db_in(&dir, &format!("02:00:00:00:02:00 3 {} no-connection\n", NOW + 10));
            assert_eq!(db.fails("02:00:00:00:02:00"), 3);
            db.fail("02:00:00:00:02:00", "no-connection", NOW);
            let text = std::fs::read_to_string(dir.path().join("radios")).unwrap();
            assert_eq!(text, format!("02:00:00:00:02:00 4 {} no-connection\n", NOW + 38400));
        }

        #[test]
        fn it_prunes_records_older_than_a_week() {
            let dir = tempfile::tempdir().unwrap();
            let db = db_in(&dir, &format!("02:00:00:00:02:00 2 {} bad-link\n", NOW - 8 * 86400));
            assert!(db.entries().is_empty());
        }

        #[test]
        fn it_clamps_a_far_future_until_without_rewriting() {
            let dir = tempfile::tempdir().unwrap();
            let far = NOW + 365 * 86400;
            let db = db_in(&dir, &format!("02:00:00:00:02:00 5 {far} bad-link\n"));
            assert_eq!(db.until("02:00:00:00:02:00", NOW), NOW + 86400);
            let text = std::fs::read_to_string(dir.path().join("radios")).unwrap();
            assert!(text.contains(&far.to_string()));
        }
    }

    mod keep_off {
        use super::*;

        #[test]
        fn it_lists_heard_radios_first_newest_first_without_the_one_in_use() {
            let mut db = FailedRadios::memory();
            for b in ["aa:00:00:00:00:01", "aa:00:00:00:00:02", "aa:00:00:00:00:03", "aa:00:00:00:00:04"] {
                db.fail(b, "bad-link", NOW);
            }
            let heard = vec!["aa:00:00:00:00:01".to_string()];
            let got = db.keep_off_candidates(Some("aa:00:00:00:00:04"), &heard, 2);
            assert_eq!(got, vec!["aa:00:00:00:00:01", "aa:00:00:00:00:03"]);
        }
    }
}
