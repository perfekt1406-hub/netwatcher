//! Pure helpers of the Windows platform: unit conversions, text decoding, the reset marker and
//! the reading of WLAN error codes.
//!
//! Nothing here calls Windows, so the module is built on every OS and its tests run everywhere;
//! `crate::windows` is the only user.

use std::net::Ipv4Addr;
use std::time::Duration;

use crate::types::{LinkState, ScanOutcome};

/// Win32 `ERROR_ACCESS_DENIED`: also what WLAN calls return without location consent.
pub const ACCESS_DENIED: u32 = 5;
/// Win32 `ERROR_INVALID_HANDLE`: the WLAN handle is dead (its service restarted).
pub const INVALID_HANDLE: u32 = 6;
/// Win32 `ERROR_BUSY`.
pub const BUSY: u32 = 170;
/// Win32 `ERROR_SERVICE_NOT_ACTIVE`: the WLAN service is not running.
pub const SERVICE_NOT_ACTIVE: u32 = 1062;
/// RPC errors seen when the WLAN service stops or restarts under an open handle:
/// server unavailable, call failed, call failed and did not execute.
const RPC_GONE: [u32; 3] = [1722, 1726, 1727];
/// `ERROR_NDIS_DOT11_MEDIA_IN_USE`: the radio is taken by another operation.
const DOT11_MEDIA_IN_USE: u32 = 0x8034_2001;
/// `ERROR_NDIS_DOT11_POWER_STATE_INVALID`: the radio is switched off.
const DOT11_POWER_STATE_INVALID: u32 = 0x8034_2002;
/// 2001-01-01 as a FILETIME; a smaller BSS timestamp is not a wall-clock time.
const FILETIME_2001: u64 = 126_227_808_000_000_000;
/// How long a requested connection may take before it is asked for again.
pub const JOIN_WAIT: Duration = Duration::from_secs(40);
/// The longest pause between repeated requests.
const JOIN_WAIT_MAX: Duration = Duration::from_secs(640);
/// For this long after a request, "connected" may still mean the old connection.
const JOIN_SETTLE: Duration = Duration::from_secs(5);
/// Seconds between the FILETIME epoch (1601) and the Unix epoch (1970).
const FILETIME_UNIX_GAP: u64 = 11_644_473_600;

/// Converts the WLAN signal quality to dBm.
///
/// Input: quality in percent (more than 100 counts as 100). Output: `q/2 - 100`.
pub fn quality_to_dbm(quality: u32) -> i32 {
    (quality.min(100) / 2) as i32 - 100
}

/// Converts a center frequency from kHz (as the BSS list gives it) to MHz.
pub fn khz_to_mhz(khz: u32) -> u32 {
    khz / 1000
}

/// Shows a network name: names are raw bytes, so bytes that are not UTF-8 are replaced.
///
/// Inputs: the name's fixed buffer and its stated length (clipped to the buffer). Output: text.
pub fn ssid_text(buffer: &[u8], len: u32) -> String {
    let len = (len as usize).min(buffer.len());
    String::from_utf8_lossy(&buffer[..len]).into_owned()
}

/// Decodes a fixed UTF-16 buffer up to its first NUL (or its end).
pub fn wide_text(buffer: &[u16]) -> String {
    let len = buffer.iter().position(|c| *c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..len])
}

/// Encodes text as UTF-16 with a closing NUL, for Windows calls.
pub fn wide_z(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// An IPv4 address as the network-order integer the IP Helper calls use.
pub fn ipv4_to_net(addr: Ipv4Addr) -> u32 {
    u32::from_ne_bytes(addr.octets())
}

/// The inverse of `ipv4_to_net`.
pub fn ipv4_from_net(value: u32) -> Ipv4Addr {
    Ipv4Addr::from(value.to_ne_bytes())
}

/// Seconds as whole milliseconds, at least 1 (0 would mean "do not wait").
pub fn millis(seconds: f64) -> u32 {
    (seconds * 1000.0).clamp(1.0, f64::from(u32::MAX)) as u32
}

/// True when a WLAN call failed because the handle no longer reaches the service.
pub fn handle_is_stale(code: u32) -> bool {
    code == INVALID_HANDLE || code == SERVICE_NOT_ACTIVE || RPC_GONE.contains(&code)
}

/// Reads the result of `WlanScan`.
///
/// Inputs: its return code and a function giving the system's text for a code. Output: started;
/// busy for anything that says nothing about the card (busy radio, radio off, no location
/// consent, service gone); otherwise refused, which the engine counts as a card fault.
pub fn scan_outcome(code: u32, describe: impl Fn(u32) -> String) -> ScanOutcome {
    if code == 0 {
        return ScanOutcome::Started;
    }
    let harmless = matches!(code, ACCESS_DENIED | BUSY | DOT11_MEDIA_IN_USE | DOT11_POWER_STATE_INVALID);
    if harmless || handle_is_stale(code) {
        return ScanOutcome::Busy;
    }
    ScanOutcome::Refused(describe(code))
}

/// Converts time since the Unix epoch to a FILETIME (100 ns steps since 1601).
pub fn filetime(since_unix_epoch: Duration) -> u64 {
    let seconds = since_unix_epoch.as_secs() + FILETIME_UNIX_GAP;
    seconds * 10_000_000 + u64::from(since_unix_epoch.subsec_nanos() / 100)
}

/// Counts radios heard since a scan started.
///
/// Inputs: the host timestamp of each BSS entry, and the FILETIME when the scan started. Output:
/// entries at least that new. Drivers that do not stamp entries with the wall clock cannot tell
/// old from new, so then every entry counts (never a false "hears nothing").
pub fn heard_count(stamps: &[u64], mark: u64) -> usize {
    if stamps.iter().all(|s| *s < FILETIME_2001) {
        return stamps.len();
    }
    stamps.iter().filter(|s| **s >= mark).count()
}

/// The registry key that names the device behind a network interface.
///
/// Input: the interface GUID as a number. Output: the key below `HKEY_LOCAL_MACHINE`. The first
/// GUID in it is the fixed device class of network adapters.
pub fn connection_key(guid: u128) -> String {
    let hex = format!("{guid:032X}");
    format!(
        "SYSTEM\\CurrentControlSet\\Control\\Network\\{{4D36E972-E325-11CE-BFC1-08002BE10318}}\\{{{}-{}-{}-{}-{}}}\\Connection",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// What to do about a connection the watcher asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Join {
    /// Nothing more to do: connected, or the Wi-Fi was switched off or removed.
    Done,
    /// Keep waiting.
    Wait,
    /// Ask again.
    Again,
}

/// Decides the next step after asking for a connection.
///
/// Inputs: the link state, the time since the last request, and the pause before the next one.
/// Output: the step.
pub fn join_step(state: LinkState, waited: Duration, pause: Duration) -> Join {
    match state {
        LinkState::Connected if waited < JOIN_SETTLE => Join::Wait,
        LinkState::Disconnected if waited < pause => Join::Wait,
        LinkState::Disconnected => Join::Again,
        _ => Join::Done,
    }
}

/// The pause after one more request, so a network out of reach is asked for ever more rarely.
pub fn next_pause(pause: Duration) -> Duration {
    (pause * 2).min(JOIN_WAIT_MAX)
}

/// Writes the marker stored while an adapter is switched off.
///
/// Inputs: the interface GUID as a number and its alias. Output: `adapter <guid hex> <alias>`.
pub fn encode_marker(guid: u128, alias: &str) -> String {
    format!("adapter {guid:032x} {alias}")
}

/// Reads a marker written by `encode_marker`. Output: (GUID, alias), or `None` when malformed.
pub fn decode_marker(marker: &str) -> Option<(u128, String)> {
    let rest = marker.strip_prefix("adapter ")?;
    let (guid, alias) = rest.split_once(' ')?;
    if alias.is_empty() {
        return None;
    }
    Some((u128::from_str_radix(guid, 16).ok()?, alias.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    mod units {
        use super::*;

        #[test]
        fn it_converts_quality_to_dbm() {
            assert_eq!(quality_to_dbm(0), -100);
            assert_eq!(quality_to_dbm(70), -65);
            assert_eq!(quality_to_dbm(100), -50);
            assert_eq!(quality_to_dbm(250), -50);
        }

        #[test]
        fn it_converts_khz_to_mhz() {
            assert_eq!(khz_to_mhz(2_412_000), 2412);
            assert_eq!(khz_to_mhz(5_180_000), 5180);
        }

        #[test]
        fn it_never_asks_for_a_zero_timeout() {
            assert_eq!(millis(2.0), 2000);
            assert_eq!(millis(0.0), 1);
            assert_eq!(millis(-1.0), 1);
        }

        #[test]
        fn it_keeps_ipv4_octets_in_memory_order() {
            let addr = Ipv4Addr::new(192, 0, 2, 1);
            assert_eq!(ipv4_to_net(addr).to_ne_bytes(), [192, 0, 2, 1]);
            assert_eq!(ipv4_from_net(ipv4_to_net(addr)), addr);
        }
    }

    mod text {
        use super::*;

        #[test]
        fn it_reads_only_the_stated_ssid_length() {
            assert_eq!(ssid_text(b"Lab Net\0\0\0", 7), "Lab Net");
            assert_eq!(ssid_text(b"abc", 99), "abc");
        }

        #[test]
        fn it_shows_an_ssid_that_is_not_utf8() {
            assert_eq!(ssid_text(&[b'a', 0xff, b'b'], 3), "a\u{fffd}b");
        }

        #[test]
        fn it_round_trips_wide_text() {
            assert_eq!(wide_text(&wide_z("Wi-Fi é")), "Wi-Fi é");
            assert_eq!(wide_text(&[65, 66]), "AB");
        }
    }

    mod scan_results {
        use super::*;

        #[test]
        fn it_never_blames_the_card_for_missing_consent_or_a_busy_radio() {
            for code in [ACCESS_DENIED, BUSY, DOT11_MEDIA_IN_USE, DOT11_POWER_STATE_INVALID, 1722] {
                assert_eq!(scan_outcome(code, |_| String::new()), ScanOutcome::Busy);
            }
        }

        #[test]
        fn it_reports_other_errors_as_refused() {
            assert_eq!(scan_outcome(0, |_| String::new()), ScanOutcome::Started);
            let refused = scan_outcome(31, |c| format!("error {c}"));
            assert_eq!(refused, ScanOutcome::Refused("error 31".into()));
        }
    }

    mod heard_since_a_scan {
        use super::*;

        #[test]
        fn it_counts_only_entries_newer_than_the_mark() {
            let mark = filetime(Duration::from_secs(1_800_000_000));
            assert_eq!(heard_count(&[mark - 1, mark, mark + 1], mark), 2);
            assert_eq!(heard_count(&[mark - 1], mark), 0);
            assert_eq!(heard_count(&[], mark), 0);
        }

        #[test]
        fn it_counts_everything_when_the_driver_has_no_wall_clock_stamps() {
            let mark = filetime(Duration::from_secs(1_800_000_000));
            assert_eq!(heard_count(&[0, 12345], mark), 2);
        }

        #[test]
        fn it_converts_the_unix_epoch() {
            assert_eq!(filetime(Duration::ZERO), 116_444_736_000_000_000);
        }
    }

    mod joining {
        use super::*;

        #[test]
        fn it_asks_again_only_after_the_pause() {
            let short = JOIN_WAIT - Duration::from_secs(1);
            assert_eq!(join_step(LinkState::Disconnected, short, JOIN_WAIT), Join::Wait);
            assert_eq!(join_step(LinkState::Disconnected, JOIN_WAIT, JOIN_WAIT), Join::Again);
        }

        #[test]
        fn it_does_not_take_the_old_connection_for_the_new_one() {
            assert_eq!(join_step(LinkState::Connected, Duration::ZERO, JOIN_WAIT), Join::Wait);
            assert_eq!(join_step(LinkState::Connected, JOIN_SETTLE, JOIN_WAIT), Join::Done);
        }

        #[test]
        fn it_gives_up_when_the_wifi_is_switched_off_or_gone() {
            for state in [LinkState::RadioOff, LinkState::NoInterface] {
                assert_eq!(join_step(state, JOIN_WAIT, JOIN_WAIT), Join::Done);
            }
        }

        #[test]
        fn it_asks_ever_more_rarely_up_to_a_limit() {
            assert_eq!(next_pause(JOIN_WAIT), JOIN_WAIT * 2);
            assert_eq!(next_pause(JOIN_WAIT_MAX), JOIN_WAIT_MAX);
        }
    }

    mod registry {
        use super::*;

        #[test]
        fn it_writes_the_guid_the_way_windows_does() {
            let key = connection_key(0x0123_4567_89ab_cdef_0011_2233_4455_6677);
            assert!(key.ends_with("\\{01234567-89AB-CDEF-0011-223344556677}\\Connection"), "{key}");
        }
    }

    mod marker {
        use super::*;

        #[test]
        fn it_round_trips_an_alias_with_spaces() {
            let marker = encode_marker(0xab, "Wi-Fi 2");
            assert_eq!(decode_marker(&marker), Some((0xab, "Wi-Fi 2".to_string())));
        }

        #[test]
        fn it_rejects_other_markers() {
            assert_eq!(decode_marker("adapter"), None);
            assert_eq!(decode_marker("adapter zz Wi-Fi"), None);
            assert_eq!(decode_marker("driver 1 x"), None);
        }
    }
}
