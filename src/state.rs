//! Small persistent state that must survive a restart: the card-reset ladder (so a restart does
//! not erase the 1 h pause after a level 2 reset), the reset-in-progress marker (so a reset cut
//! off halfway is finished at the next start), and the last network speed-checked with its pick.
//!
//! Stored as `key value` lines. Wall-clock times are clamped on read, so a clock that boots in the
//! past cannot stretch the pause or block resets.

use std::path::{Path, PathBuf};

use crate::db::write_atomic;

/// Persistent state, held in memory and written through to its file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    path: Option<PathBuf>,
    /// Level of the last card reset (0 = none since the internet last came back).
    pub drv_lvl: u8,
    /// Wall-clock time of the last card reset (0 = never).
    pub drv_last: i64,
    /// No card resets before this wall-clock time.
    pub drv_quiet: i64,
    /// Set while a reset runs: what to undo if the watcher is stopped halfway (e.g. `adapter`).
    pub reset_marker: Option<String>,
    /// Network name of the last speed check.
    pub sp_net: Option<String>,
    /// The radio the last speed check picked.
    pub sp_win: Option<String>,
}

impl State {
    /// Loads state from `path` (missing = empty) and clamps stored times to `now`.
    ///
    /// Inputs: file, wall-clock now, the configured pause after level 2. Output: the state.
    pub fn open(path: &Path, now: i64, drvpause: i64) -> State {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let mut st = State { path: Some(path.to_path_buf()), ..State::default() };
        for line in text.lines() {
            let Some((k, v)) = line.split_once(' ') else { continue };
            let raw = v;
            let v = v.trim();
            match k {
                "drv_lvl" => st.drv_lvl = v.parse().unwrap_or(0),
                "drv_last" => st.drv_last = v.parse().unwrap_or(0),
                "drv_quiet" => st.drv_quiet = v.parse().unwrap_or(0),
                "reset_marker" if !v.is_empty() => st.reset_marker = Some(v.to_string()),
                "sp_net" if !raw.is_empty() => st.sp_net = Some(unescape(raw)),
                "sp_win" if !v.is_empty() => st.sp_win = Some(v.to_string()),
                _ => {}
            }
        }
        st.clamp(now, drvpause);
        st
    }

    /// State that only lives in memory (tests).
    pub fn memory() -> State {
        State::default()
    }

    /// Keeps stored times sane after a clock jump: the pause can be at most `drvpause` ahead and
    /// a last reset "in the future" counts as long ago.
    pub fn clamp(&mut self, now: i64, drvpause: i64) {
        self.drv_quiet = self.drv_quiet.min(now + drvpause);
        if self.drv_last > now {
            self.drv_last = 0;
        }
    }

    /// Writes the state through a temp file; errors go to stderr.
    pub fn save(&self) {
        let Some(path) = &self.path else { return };
        let text = format!(
            "drv_lvl {}\ndrv_last {}\ndrv_quiet {}\nreset_marker {}\nsp_net {}\nsp_win {}\n",
            self.drv_lvl,
            self.drv_last,
            self.drv_quiet,
            self.reset_marker.as_deref().unwrap_or(""),
            escape(self.sp_net.as_deref().unwrap_or("")),
            self.sp_win.as_deref().unwrap_or(""),
        );
        if let Err(e) = write_atomic(path, &text) {
            eprintln!("netwatcher: cannot write {}: {e}", path.display());
        }
    }
}

/// Makes a network name safe for one line of the state file (a name may hold any character).
///
/// Input: the name. Output: the name with backslashes and line breaks escaped.
fn escape(name: &str) -> String {
    name.replace('\\', "\\\\").replace('\n', "\\n").replace('\r', "\\r")
}

/// Undoes `escape`. Input: the text from the file. Output: the network name.
fn unescape(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        out.push(match c {
            '\\' => match chars.next() {
                Some('n') => '\n',
                Some('r') => '\r',
                other => other.unwrap_or('\\'),
            },
            c => c,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    mod state {
        use super::*;

        #[test]
        fn it_round_trips_through_its_file() {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("state");
            let mut st = State::open(&p, NOW, 3600);
            st.drv_lvl = 1;
            st.drv_last = NOW - 5;
            st.reset_marker = Some("adapter".into());
            st.sp_net = Some("Lab Net".into());
            st.save();
            let back = State::open(&p, NOW, 3600);
            assert_eq!(back.drv_lvl, 1);
            assert_eq!(back.reset_marker.as_deref(), Some("adapter"));
            assert_eq!(back.sp_net.as_deref(), Some("Lab Net"));
        }

        #[test]
        fn it_keeps_any_network_name() {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("state");
            for name in [" Lab Net ", "lab\nreset_marker adapter", "lab\\n\r"] {
                let mut st = State::open(&p, NOW, 3600);
                st.sp_net = Some(name.into());
                st.save();
                let back = State::open(&p, NOW, 3600);
                assert_eq!((back.sp_net.as_deref(), back.reset_marker), (Some(name), None));
            }
        }

        #[test]
        fn it_clamps_times_from_a_clock_that_was_wrong() {
            let mut st = State { drv_quiet: NOW + 10 * 86400, drv_last: NOW + 99, ..State::default() };
            st.clamp(NOW, 3600);
            assert_eq!(st.drv_quiet, NOW + 3600);
            assert_eq!(st.drv_last, 0);
        }
    }
}
