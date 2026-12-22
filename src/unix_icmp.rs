//! ICMP echo and TCP reachability from Unix sockets, optionally bound to one interface.
//!
//! Shared by the Linux and macOS layers, so the diagnosis never depends on which `ping` program
//! is installed. Echoes use an unprivileged datagram ICMP socket where the system allows one and
//! a raw socket (root) otherwise. Binding to the interface (`SO_BINDTODEVICE` on Linux,
//! `IP_BOUND_IF` on macOS) keeps a working Ethernet cable or VPN from answering for the Wi-Fi.

use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, SockAddr, Socket, Type};

/// ICMP message type of an echo request.
const ECHO_REQUEST: u8 = 8;
/// ICMP message type of an echo reply.
const ECHO_REPLY: u8 = 0;
/// Bytes of data after the ICMP header, the same as every `ping` program sends.
const PAYLOAD: usize = 56;

/// One echo to `target` (through `iface` when given). Output: answered within `timeout` s.
pub fn ping(iface: Option<&str>, target: Ipv4Addr, timeout: f64) -> bool {
    ping_burst(iface, target, 1, 0.0, timeout) > 0
}

/// `count` echoes `interval` s apart, then waits `wait` s after the last. Output: answers.
///
/// Returns early once every echo is answered. An echo that cannot be sent (no route, link down)
/// counts as unanswered, as with `ping`.
pub fn ping_burst(iface: Option<&str>, target: Ipv4Addr, count: u32, interval: f64, wait: f64) -> u32 {
    let echo = match EchoSocket::open(iface) {
        Ok(s) => s,
        Err(e) => {
            report_open_error(iface, &e);
            return 0;
        }
    };
    // Sequence numbers are 16 bits wide; a longer burst could not tell its answers apart.
    let count = count.min(u32::from(u16::MAX)) as u16;
    let mut answered = vec![false; usize::from(count)];
    let mut next_send = Instant::now();
    for seq in 0..count {
        let sent = echo.send(target, seq);
        // A single echo that found no route cannot be answered, so there is nothing to wait for.
        if count == 1 && sent.is_err_and(|e| is_unreachable(&e)) {
            return 0;
        }
        let last = seq + 1 == count;
        next_send += seconds(interval);
        let deadline = if last { Instant::now() + seconds(wait) } else { next_send };
        echo.collect(target, deadline, last, &mut answered);
    }
    answered.iter().filter(|a| **a).count() as u32
}

/// A TCP connect to `target:port` (through `iface` when given) within `timeout` s.
///
/// Output: true when the connection was established. The connection is closed right away.
pub fn tcp_check(iface: Option<&str>, target: Ipv4Addr, port: u16, timeout: f64) -> bool {
    let connect = || -> io::Result<()> {
        let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
        if let Some(name) = iface {
            bind_to_interface(&sock, name)?;
        }
        // Socket::connect_timeout: a blocking connect with a limit; a limit of zero is an error.
        let limit = seconds(timeout).max(Duration::from_millis(1));
        sock.connect_timeout(&SockAddr::from(SocketAddrV4::new(target, port)), limit)
    };
    // Every failure (refused, unreachable, timed out, interface gone) means "not reachable".
    connect().is_ok()
}

/// An open ICMP socket with the identifier its echoes carry.
struct EchoSocket {
    sock: UdpSocket,
    id: u16,
    /// True when replies must carry `id`. Linux replaces the identifier of datagram ICMP
    /// sockets by one of its own and only delivers matching replies, so there it is not checked.
    check_id: bool,
}

impl EchoSocket {
    /// Opens a datagram ICMP socket, or a raw one when that is not allowed, bound to `iface`.
    ///
    /// Output: the socket, or the error of the raw attempt (or of binding).
    fn open(iface: Option<&str>) -> io::Result<EchoSocket> {
        let (sock, raw) = match Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::ICMPV4)) {
            Ok(s) => (s, false),
            // Linux limits datagram ICMP to the groups in net.ipv4.ping_group_range, which may
            // leave out even root's; a raw socket only needs root.
            Err(_) => (Socket::new(Domain::IPV4, Type::RAW, Some(Protocol::ICMPV4))?, true),
        };
        if let Some(name) = iface {
            bind_to_interface(&sock, name)?;
        }
        // UdpSocket is only a typed handle here: its send_to/recv_from are plain sendto/recvfrom
        // calls and work on an ICMP socket, without the uninitialized buffers of socket2.
        Ok(EchoSocket { sock: sock.into(), id: next_id(), check_id: raw || !cfg!(target_os = "linux") })
    }

    /// Sends echo request number `seq` to `target`.
    fn send(&self, target: Ipv4Addr, seq: u16) -> io::Result<()> {
        // ICMP has no ports; 0 is what the kernel expects in the address.
        self.sock.send_to(&echo_request(self.id, seq), SocketAddrV4::new(target, 0)).map(|_| ())
    }

    /// Receives replies from `target` until `deadline`, ticking them off in `answered`.
    ///
    /// Input `stop_when_done`: return as soon as everything is answered.
    fn collect(&self, target: Ipv4Addr, deadline: Instant, stop_when_done: bool, answered: &mut [bool]) {
        let mut buf = [0u8; 1500];
        loop {
            if stop_when_done && answered.iter().all(|a| *a) {
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            // A read timeout below a millisecond could round to zero, which means "forever".
            let slice = left.max(Duration::from_millis(1));
            let got = self.sock.set_read_timeout(Some(slice)).and_then(|()| self.sock.recv_from(&mut buf));
            let (len, from) = match got {
                Ok(v) => v,
                Err(e) if is_timeout(&e) => continue,
                Err(_) => {
                    // Link down, or a queued network error: it costs this echo its answer. The
                    // short pause keeps an error that persists from spinning until the deadline.
                    std::thread::sleep(left.min(Duration::from_millis(10)));
                    continue;
                }
            };
            if from.ip() != SocketAddr::from((target, 0)).ip() {
                continue;
            }
            let Some((id, seq)) = parse_reply(&buf[..len]) else { continue };
            if self.check_id && id != self.id {
                continue;
            }
            if let Some(slot) = answered.get_mut(usize::from(seq)) {
                *slot = true;
            }
        }
    }
}

/// Binds `sock` so its traffic only uses interface `name`.
#[cfg(target_os = "linux")]
fn bind_to_interface(sock: &Socket, name: &str) -> io::Result<()> {
    // Socket::bind_device: SO_BINDTODEVICE; needs no privilege since Linux 5.7.
    sock.bind_device(Some(name.as_bytes()))
}

/// Binds `sock` so its traffic only uses interface `name`.
#[cfg(target_os = "macos")]
fn bind_to_interface(sock: &Socket, name: &str) -> io::Result<()> {
    let c_name = std::ffi::CString::new(name).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    // SAFETY: c_name is a valid NUL-terminated string that outlives the call; if_nametoindex
    // only reads it and returns 0 (with errno set) when there is no such interface.
    let index = unsafe { libc::if_nametoindex(c_name.as_ptr()) };
    let Some(index) = std::num::NonZeroU32::new(index) else {
        return Err(io::Error::last_os_error());
    };
    // Socket::bind_device_by_index_v4: IP_BOUND_IF; needs no privilege.
    sock.bind_device_by_index_v4(Some(index))
}

/// Binding is only implemented for the supported Unix systems.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn bind_to_interface(_sock: &Socket, _name: &str) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// An echo identifier that differs between processes and between calls, so a late reply to an
/// earlier ping is not taken for an answer to this one.
fn next_id() -> u16 {
    static CALLS: AtomicU16 = AtomicU16::new(0);
    (std::process::id() as u16).wrapping_add(CALLS.fetch_add(1, Ordering::Relaxed))
}

/// Builds an ICMP echo request with identifier `id` and sequence number `seq`.
fn echo_request(id: u16, seq: u16) -> [u8; 8 + PAYLOAD] {
    let mut packet = [0u8; 8 + PAYLOAD];
    packet[0] = ECHO_REQUEST;
    packet[4..6].copy_from_slice(&id.to_be_bytes());
    packet[6..8].copy_from_slice(&seq.to_be_bytes());
    for (i, byte) in packet[8..].iter_mut().enumerate() {
        *byte = i as u8;
    }
    let sum = checksum(&packet);
    packet[2..4].copy_from_slice(&sum.to_be_bytes());
    packet
}

/// The Internet checksum (RFC 1071) of `data`, whose own checksum field must be zero.
fn checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    for pair in data.chunks(2) {
        sum += u32::from(u16::from_be_bytes([pair[0], pair.get(1).copied().unwrap_or(0)]));
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Reads a received packet: (identifier, sequence number) when it is an echo reply.
///
/// Raw sockets, and datagram ICMP sockets on macOS, deliver the IPv4 header too. It is told
/// apart by its first byte: 0x4N for IPv4, while an echo reply starts with 0.
fn parse_reply(packet: &[u8]) -> Option<(u16, u16)> {
    let first = *packet.first()?;
    let icmp = if first >> 4 == 4 { packet.get(usize::from(first & 0x0f) * 4..)? } else { packet };
    if icmp.len() < 8 || icmp[0] != ECHO_REPLY || icmp[1] != 0 {
        return None;
    }
    Some((u16::from_be_bytes([icmp[4], icmp[5]]), u16::from_be_bytes([icmp[6], icmp[7]])))
}

/// `secs` as a duration; negative or absurd values become zero.
fn seconds(secs: f64) -> Duration {
    Duration::try_from_secs_f64(secs).unwrap_or(Duration::ZERO)
}

/// True for the errors that only mean "nothing arrived yet".
fn is_timeout(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted)
}

/// True when sending failed because there is no way to the target at all.
fn is_unreachable(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NetworkUnreachable | io::ErrorKind::HostUnreachable | io::ErrorKind::NetworkDown
    )
}

/// Says once on stderr that pinging is impossible here, so a missing permission is not mistaken
/// for a dead network. A missing interface is normal (unplugged, being reset) and stays quiet.
fn report_open_error(iface: Option<&str>, e: &io::Error) {
    static TOLD: AtomicBool = AtomicBool::new(false);
    if matches!(e.raw_os_error(), Some(libc::ENODEV | libc::ENXIO)) || TOLD.swap(true, Ordering::Relaxed) {
        return;
    }
    eprintln!("netwatcher: cannot send pings through {}: {e}", iface.unwrap_or("the default route"));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The loopback interface of this OS.
    const LOOPBACK: &str = if cfg!(target_os = "macos") { "lo0" } else { "lo" };

    /// True when this machine lets the test open an ICMP socket; says so when it does not.
    fn icmp_allowed() -> bool {
        match EchoSocket::open(None) {
            Ok(_) => true,
            Err(e) => {
                eprintln!("skipped: no ICMP socket here ({e})");
                false
            }
        }
    }

    mod packets {
        use super::*;

        #[test]
        fn it_builds_a_request_whose_checksum_verifies() {
            // Summing a packet including its checksum gives zero when the checksum is right.
            assert_eq!(checksum(&echo_request(0x1234, 7)), 0);
        }

        #[test]
        fn it_reads_a_bare_reply() {
            let mut p = echo_request(0x1234, 7);
            p[0] = ECHO_REPLY;
            assert_eq!(parse_reply(&p), Some((0x1234, 7)));
        }

        #[test]
        fn it_skips_an_ip_header_with_options() {
            let mut p = vec![0u8; 24];
            p[0] = 0x46;
            let mut icmp = echo_request(9, 3);
            icmp[0] = ECHO_REPLY;
            p.extend_from_slice(&icmp);
            assert_eq!(parse_reply(&p), Some((9, 3)));
        }

        #[test]
        fn it_ignores_requests_and_short_packets() {
            assert_eq!(parse_reply(&echo_request(1, 1)), None);
            assert_eq!(parse_reply(&[]), None);
            assert_eq!(parse_reply(&[0x45, 0, 0]), None);
            assert_eq!(parse_reply(&[0, 0, 0, 0]), None);
        }
    }

    mod echoes {
        use super::*;

        #[test]
        fn it_gets_every_answer_of_a_burst_spaced_by_the_interval() {
            if !icmp_allowed() {
                return;
            }
            let start = Instant::now();
            assert_eq!(ping_burst(None, Ipv4Addr::LOCALHOST, 15, 0.02, 1.0), 15);
            let took = start.elapsed();
            assert!(took >= Duration::from_millis(280), "sent too fast: {took:?}");
            assert!(took < Duration::from_millis(1200), "waited although all had answered: {took:?}");
        }

        #[test]
        fn it_pings_through_a_named_interface() {
            if icmp_allowed() {
                assert!(ping(Some(LOOPBACK), Ipv4Addr::LOCALHOST, 1.0));
            }
        }

        #[test]
        fn it_gets_no_answer_through_a_missing_interface() {
            assert!(!ping(Some("nosuchif0"), Ipv4Addr::LOCALHOST, 0.2));
        }
    }

    mod tcp {
        use super::*;

        #[test]
        fn it_tells_an_open_port_from_a_closed_one() {
            let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            assert!(tcp_check(Some(LOOPBACK), Ipv4Addr::LOCALHOST, port, 1.0));
            drop(listener);
            assert!(!tcp_check(Some(LOOPBACK), Ipv4Addr::LOCALHOST, port, 1.0));
        }

        #[test]
        fn it_fails_through_a_missing_interface() {
            assert!(!tcp_check(Some("nosuchif0"), Ipv4Addr::LOCALHOST, 1, 0.2));
        }
    }
}
