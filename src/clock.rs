//! Time for the engine: wall clock, monotonic clock and sleeping.
//!
//! The engine never reads the system time directly. It asks a `Clock`, so the simulation
//! tests can run hours of virtual time in milliseconds, and so sleep/resume and wall-clock
//! jumps are detected in one place: `sleep` notices when the wall clock moved much more than
//! the time slept (a laptop that slept, or a clock set right after booting with a reset clock).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Seconds the wall clock may move beyond the time slept before it counts as a jump.
pub const JUMP_SLACK: f64 = 60.0;

/// The engine's view of time.
pub trait Clock {
    /// Wall-clock time in whole seconds since the Unix epoch (for the log and stored times).
    fn wall(&self) -> i64;
    /// Monotonic seconds since an arbitrary start (for intervals inside one run).
    fn mono(&self) -> f64;
    /// Sleeps for `secs` seconds, returning early when a stop was asked for.
    fn sleep(&self, secs: f64);
    /// True once a stop was asked for (service stop, Ctrl-C).
    fn stopping(&self) -> bool;
    /// True (once) when the wall clock moved over 60 s more (or less) than the time that passed,
    /// in a sleep or between two calls: the machine slept, or the clock was set. Reading it clears it.
    fn take_jump(&self) -> bool;
}

/// The real clock: system time, `Instant`, and a shared stop flag.
pub struct SystemClock {
    start: Instant,
    stop: Arc<AtomicBool>,
    jumped: AtomicBool,
    /// Wall clock minus monotonic clock at the last `take_jump`, in seconds.
    offset: AtomicI64,
}

impl SystemClock {
    /// Creates a clock that stops sleeping early once `stop` is set.
    ///
    /// Input: the stop flag shared with the signal / service-stop handler.
    pub fn new(stop: Arc<AtomicBool>) -> SystemClock {
        SystemClock {
            start: Instant::now(),
            stop,
            jumped: AtomicBool::new(false),
            offset: AtomicI64::new(wall_now()),
        }
    }
}

/// Wall-clock seconds since the Unix epoch (0 if the clock is before 1970).
pub fn wall_now() -> i64 {
    // SystemTime::now(): the OS wall clock; duration_since fails only before 1970.
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

impl Clock for SystemClock {
    fn wall(&self) -> i64 {
        wall_now()
    }

    fn mono(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    /// Sleeps in 200 ms slices so a stop is noticed within 0.2 s; compares wall-clock progress
    /// with the slept time to detect sleep/resume and clock jumps.
    fn sleep(&self, secs: f64) {
        let wall_before = wall_now();
        let end = Instant::now() + Duration::from_secs_f64(secs.max(0.0));
        while !self.stopping() {
            let now = Instant::now();
            if now >= end {
                break;
            }
            std::thread::sleep((end - now).min(Duration::from_millis(200)));
        }
        let moved = (wall_now() - wall_before) as f64;
        if (moved - secs).abs() > JUMP_SLACK {
            self.jumped.store(true, Ordering::SeqCst);
        }
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Also compares the two clocks since the last call: on Linux and macOS the monotonic clock
    /// stands still while the machine sleeps, so a sleep during a ping or a command shows here.
    fn take_jump(&self) -> bool {
        let offset = self.wall() - self.mono() as i64;
        let moved = (offset - self.offset.swap(offset, Ordering::SeqCst)) as f64;
        self.jumped.swap(false, Ordering::SeqCst) || moved.abs() > JUMP_SLACK
    }
}

/// Formats a wall-clock time as local `HH:MM` (for "left alone until" sentences).
pub fn hhmm(wall: i64) -> String {
    use chrono::{Local, TimeZone};
    // Local.timestamp_opt: converts epoch seconds to local time; None for invalid input.
    match Local.timestamp_opt(wall, 0).single() {
        Some(t) => t.format("%H:%M").to_string(),
        None => "later".to_string(),
    }
}

/// Formats a wall-clock time as the log prefix `YYYY-MM-DD HH:MM:SS` in local time.
pub fn stamp(wall: i64) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_opt(wall, 0).single() {
        Some(t) => t.format("%F %T").to_string(),
        None => "1970-01-01 00:00:00".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod system_clock {
        use super::*;

        #[test]
        fn it_returns_early_when_stopped() {
            let stop = Arc::new(AtomicBool::new(true));
            let clock = SystemClock::new(stop);
            let t = Instant::now();
            clock.sleep(5.0);
            assert!(t.elapsed() < Duration::from_millis(500));
        }

        #[test]
        fn it_notices_a_jump_between_two_sleeps() {
            // The clock's start moved: the wall clock and the monotonic clock no longer agree,
            // as when the machine slept during a ping.
            let mut clock = SystemClock::new(Arc::new(AtomicBool::new(false)));
            assert!(!clock.take_jump());
            clock.start -= Duration::from_secs(120);
            assert!(clock.take_jump());
            assert!(!clock.take_jump());
        }

        #[test]
        fn it_does_not_flag_a_normal_sleep_as_a_jump() {
            let clock = SystemClock::new(Arc::new(AtomicBool::new(false)));
            clock.sleep(0.05);
            assert!(!clock.take_jump());
        }
    }

    mod formatting {
        use super::*;

        #[test]
        fn it_makes_a_twenty_character_log_prefix() {
            assert_eq!(format!("{} ", stamp(1_800_000_000)).len(), 20);
        }
    }
}
