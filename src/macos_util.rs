//! Pure helpers of the macOS backend (`crate::macos`) that need no Apple API.
//!
//! They live outside the `cfg(target_os = "macos")` module so their tests run on every OS:
//! channel numbers to MHz, the 32-bit traffic counter, `route -n get` output, hidden network
//! names, scan errors, interface names, and what to do while waiting for a rejoin.

use std::net::Ipv4Addr;
use std::time::Duration;

/// How long macOS gets to rejoin by itself after a disassociate before the radio is power-cycled.
pub const REJOIN_LIMIT: Duration = Duration::from_secs(20);

/// The frequency band of a Wi-Fi channel. Channel numbers repeat between bands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Band {
    /// 2.4 GHz.
    Ghz2,
    /// 5 GHz.
    Ghz5,
    /// 6 GHz.
    Ghz6,
}

/// Converts a channel number to its center frequency.
///
/// Inputs: the band and the channel number. Output: MHz, or 0 when the number is not a channel
/// of that band.
pub fn channel_mhz(band: Band, channel: i64) -> u32 {
    let mhz = match (band, channel) {
        (Band::Ghz2, 1..=13) => 2407 + 5 * channel,
        (Band::Ghz2, 14) => 2484,
        (Band::Ghz5, 182..=196) => 4000 + 5 * channel, // the Japanese 4.9 GHz channels
        (Band::Ghz5, 7..=177) => 5000 + 5 * channel,
        (Band::Ghz6, 2) => 5935, // the one channel off the 6 GHz grid (operating class 136)
        (Band::Ghz6, 1..=233) => 5950 + 5 * channel,
        _ => 0,
    };
    u32::try_from(mhz).unwrap_or(0)
}

/// Bytes counted between two readings of a 32-bit counter that wraps at 4 GiB.
///
/// Inputs: the earlier and the later reading. Output: the difference across at most one wrap,
/// or 0 when it is 2 GiB or more: Wi-Fi cannot send that between two samples, so the counter
/// was reset instead.
pub fn counter_step(before: u32, now: u32) -> u64 {
    let step = now.wrapping_sub(before);
    if step > i32::MAX as u32 { 0 } else { u64::from(step) }
}

/// A 64-bit running total built from readings of a 32-bit counter.
#[derive(Clone, Copy, Debug, Default)]
pub struct ByteCounter {
    last: Option<u32>,
    total: u64,
}

impl ByteCounter {
    /// Adds one reading. Input: the raw counter. Output: the running total (it starts at the
    /// first reading).
    pub fn update(&mut self, raw: u32) -> u64 {
        self.total += match self.last {
            Some(last) => counter_step(last, raw),
            None => u64::from(raw),
        };
        self.last = Some(raw);
        self.total
    }
}

/// Reads the IPv4 gateway from the output of `route -n get`.
///
/// Inputs: the command's standard output and the interface the route must use. Output: the
/// gateway, or `None` when there is no route, it uses another interface, or its gateway is not
/// an IPv4 address (`link#5`).
pub fn parse_route_gateway(text: &str, iface: &str) -> Option<Ipv4Addr> {
    if route_field(text, "interface")? != iface {
        return None;
    }
    route_field(text, "gateway")?.parse().ok()
}

/// One `key: value` field of `route -n get` output. Inputs: the output and the key. Output: the
/// trimmed value.
fn route_field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().filter_map(|l| l.split_once(':')).find(|(k, _)| k.trim() == key).map(|(_, v)| v.trim())
}

/// Drops the placeholders macOS may give instead of a name or address it hides.
///
/// Input: the text from the OS, if any. Output: the text, or `None` when it is hidden.
pub fn visible(text: Option<String>) -> Option<String> {
    text.filter(|t| !t.is_empty() && t != "<redacted>")
}

/// Tells a scan error that says nothing about the card from one where the card refused.
///
/// Inputs: the error's domain and code. Output: true for "busy", "try again" and "not permitted".
pub fn scan_error_is_harmless(domain: &str, code: i64) -> bool {
    // CoreWLAN's own codes: -3930 is kCWOperationNotPermittedErr.
    if code == -3930 {
        return true;
    }
    // errno values as macOS numbers them: EPERM 1, EACCES 13, EBUSY 16, EAGAIN 35, EALREADY 37.
    // In CoreWLAN's own domain small codes mean other things (1 is an EAPOL error).
    let errno_domain = domain == "NSPOSIXErrorDomain" || domain.contains("apple80211");
    errno_domain && matches!(code, 1 | 13 | 16 | 35 | 37)
}

/// True when `name` can be a physical network interface other than the Wi-Fi one.
///
/// Inputs: an interface name and the Wi-Fi interface's name. Output: true only for other `enN`
/// names, which leaves out loopback (`lo0`), tunnels (`utun`, `ipsec`, `ppp`, `gif`, `stf`),
/// bridges, `awdl`, `llw`, `ap` and virtual machine interfaces.
pub fn is_other_physical_name(name: &str, wifi: &str) -> bool {
    if name == wifi {
        return false;
    }
    name.strip_prefix("en").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// What to do about a disassociate that is waiting for macOS to rejoin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejoin {
    /// Nothing more to do: connected again, or the user switched the Wi-Fi off.
    Done,
    /// Keep waiting.
    Wait,
    /// The wait is over: turn the radio off and on.
    PowerCycle,
}

/// Decides the next step after a disassociate.
///
/// Inputs: connected now, radio switched on, time since the disassociate. Output: the step.
pub fn rejoin_step(connected: bool, power_on: bool, waited: Duration) -> Rejoin {
    if connected || !power_on {
        return Rejoin::Done;
    }
    if waited < REJOIN_LIMIT { Rejoin::Wait } else { Rejoin::PowerCycle }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod channels {
        use super::*;

        #[test]
        fn it_converts_2_4_ghz() {
            assert_eq!(channel_mhz(Band::Ghz2, 1), 2412);
            assert_eq!(channel_mhz(Band::Ghz2, 13), 2472);
            assert_eq!(channel_mhz(Band::Ghz2, 14), 2484);
        }

        #[test]
        fn it_converts_5_ghz() {
            assert_eq!(channel_mhz(Band::Ghz5, 36), 5180);
            assert_eq!(channel_mhz(Band::Ghz5, 165), 5825);
            assert_eq!(channel_mhz(Band::Ghz5, 184), 4920);
        }

        #[test]
        fn it_converts_6_ghz() {
            assert_eq!(channel_mhz(Band::Ghz6, 1), 5955);
            assert_eq!(channel_mhz(Band::Ghz6, 2), 5935);
            assert_eq!(channel_mhz(Band::Ghz6, 37), 6135);
            assert_eq!(channel_mhz(Band::Ghz6, 233), 7115);
        }

        #[test]
        fn it_gives_zero_for_numbers_outside_the_band() {
            assert_eq!(channel_mhz(Band::Ghz2, 36), 0);
            assert_eq!(channel_mhz(Band::Ghz5, 0), 0);
            assert_eq!(channel_mhz(Band::Ghz6, -1), 0);
        }
    }

    mod counter {
        use super::*;

        #[test]
        fn it_subtracts_and_survives_a_wrap() {
            assert_eq!(counter_step(100, 350), 250);
            assert_eq!(counter_step(u32::MAX - 9, 10), 20);
        }

        #[test]
        fn it_treats_an_impossible_step_as_a_reset() {
            assert_eq!(counter_step(1_000_000, 0), 0);
        }

        #[test]
        fn it_keeps_a_growing_total_across_a_wrap() {
            let mut c = ByteCounter::default();
            assert_eq!(c.update(u32::MAX), u64::from(u32::MAX));
            assert_eq!(c.update(4), u64::from(u32::MAX) + 5);
        }
    }

    mod route {
        use super::*;

        const OUT: &str = "   route to: default\ndestination: default\n       mask: default\n    \
            gateway: 192.0.2.1\n  interface: en0\n      flags: <UP,GATEWAY,DONE,STATIC,PRCLONING>\n";

        #[test]
        fn it_reads_the_gateway() {
            assert_eq!(parse_route_gateway(OUT, "en0"), Some(Ipv4Addr::new(192, 0, 2, 1)));
        }

        #[test]
        fn it_ignores_a_route_of_another_interface() {
            assert_eq!(parse_route_gateway(OUT, "en1"), None);
        }

        #[test]
        fn it_gives_none_without_an_ipv4_gateway() {
            assert_eq!(parse_route_gateway("gateway: link#5\ninterface: en0\n", "en0"), None);
            assert_eq!(parse_route_gateway("", "en0"), None);
        }
    }

    mod redaction {
        use super::*;

        #[test]
        fn it_hides_placeholders_and_keeps_names() {
            assert_eq!(visible(None), None);
            assert_eq!(visible(Some(String::new())), None);
            assert_eq!(visible(Some("<redacted>".into())), None);
            assert_eq!(visible(Some("Cafe".into())), Some("Cafe".to_string()));
        }
    }

    mod scan_errors {
        use super::*;

        #[test]
        fn it_does_not_blame_the_card_for_busy_or_permission() {
            assert!(scan_error_is_harmless("NSPOSIXErrorDomain", 16));
            assert!(scan_error_is_harmless("com.apple.wifi.apple80211API.error", 16));
            assert!(scan_error_is_harmless("com.apple.coreWLAN.error", -3930));
        }

        #[test]
        fn it_reports_other_errors_as_refusals() {
            assert!(!scan_error_is_harmless("NSPOSIXErrorDomain", 5));
            assert!(!scan_error_is_harmless("com.apple.coreWLAN.error", 1));
            assert!(!scan_error_is_harmless("com.apple.coreWLAN.error", -3905));
        }
    }

    mod interfaces {
        use super::*;

        #[test]
        fn it_accepts_only_other_en_interfaces() {
            assert!(is_other_physical_name("en5", "en0"));
            for name in ["en0", "en", "lo0", "utun3", "ipsec0", "bridge0", "awdl0", "llw0", "ap1", "vmenet0"]
            {
                assert!(!is_other_physical_name(name, "en0"), "{name}");
            }
        }
    }

    mod rejoin {
        use super::*;

        #[test]
        fn it_waits_then_power_cycles() {
            assert_eq!(rejoin_step(false, true, Duration::from_secs(19)), Rejoin::Wait);
            assert_eq!(rejoin_step(false, true, Duration::from_secs(20)), Rejoin::PowerCycle);
        }

        #[test]
        fn it_stops_when_connected_or_switched_off() {
            assert_eq!(rejoin_step(true, true, Duration::from_secs(60)), Rejoin::Done);
            assert_eq!(rejoin_step(false, false, Duration::from_secs(60)), Rejoin::Done);
        }
    }
}
