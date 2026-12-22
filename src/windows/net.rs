//! `Net` on Windows: probes sent from the Wi-Fi interface's own address, plus its gateway and
//! byte counters from IP Helper. Windows sends a packet out of the interface that owns the
//! source address, so binding the address binds the interface.
//!
//! Also holds the interface-table readers the other Windows modules share.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use socket2::{Domain, Protocol, Socket, Type};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::NetworkManagement::IpHelper::{
    ConvertInterfaceGuidToLuid, FreeMibTable, GetIfEntry2, GetIfTable2, GetIpForwardTable2,
    GetUnicastIpAddressTable, ICMP_ECHO_REPLY, IF_TYPE_IEEE80211, IP_SUCCESS, IcmpCloseHandle,
    IcmpCreateFile, IcmpSendEcho2Ex, MIB_IF_ROW2, MIB_IF_TABLE2, MIB_IPFORWARD_ROW2, MIB_IPFORWARD_TABLE2,
    MIB_UNICASTIPADDRESS_ROW, MIB_UNICASTIPADDRESS_TABLE,
};
use windows::Win32::NetworkManagement::Ndis::{IfOperStatusUp, MediaConnectStateDisconnected, NET_LUID_LH};
use windows::Win32::Networking::WinSock::{AF_INET, IpDadStatePreferred, SOCKADDR_INET};
use windows::core::GUID;

use super::{Iface, copy_entries};
use crate::platform::Net;
use crate::windows_util::{ipv4_from_net, ipv4_to_net, millis, wide_text};

/// Bit of `InterfaceAndOperStatusFlags`: backed by hardware.
const FLAG_HARDWARE: u8 = 1;
/// Bit of `InterfaceAndOperStatusFlags`: a filter layered on another interface.
const FLAG_FILTER: u8 = 2;
/// Payload of every echo.
const PAYLOAD: [u8; 32] = *b"netwatcher echo request payload.";

/// A table allocated by IP Helper, freed once when dropped.
struct MibTable<T>(*mut T);

impl<T> Drop for MibTable<T> {
    /// Gives the table back to IP Helper.
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from an IP Helper table call and is freed only here.
            unsafe { FreeMibTable(self.0.cast()) };
        }
    }
}

/// Every network interface Windows knows. Output: empty when the table cannot be read.
pub(super) fn interface_rows() -> Vec<MIB_IF_ROW2> {
    let mut table = MibTable::<MIB_IF_TABLE2>(std::ptr::null_mut());
    // SAFETY: GetIfTable2 stores a newly allocated table in the pointer it is given.
    let code = unsafe { GetIfTable2(&mut table.0) };
    if code.is_err() || table.0.is_null() {
        return Vec::new();
    }
    // SAFETY: on success the table holds NumEntries rows after its header.
    unsafe { copy_entries((&raw const (*table.0).Table).cast(), (*table.0).NumEntries) }
}

/// The current row of one interface. Input: its LUID. Output: `None` when it does not exist.
pub(super) fn interface_row(luid: u64) -> Option<MIB_IF_ROW2> {
    let mut row = MIB_IF_ROW2 { InterfaceLuid: NET_LUID_LH { Value: luid }, ..Default::default() };
    // SAFETY: GetIfEntry2 looks the row up by its LUID and fills in the rest of our struct.
    let code = unsafe { GetIfEntry2(&mut row) };
    code.is_ok().then_some(row)
}

/// The interface identity held in a table row.
pub(super) fn iface_of(row: &MIB_IF_ROW2) -> Iface {
    Iface { guid: row.InterfaceGuid, luid: luid_value(&row.InterfaceLuid), alias: wide_text(&row.Alias) }
}

/// The LUID of an interface GUID. Output: `None` when Windows does not know the GUID.
pub(super) fn luid_of(guid: &GUID) -> Option<u64> {
    let mut luid = NET_LUID_LH::default();
    // SAFETY: both pointers refer to live local values.
    let code = unsafe { ConvertInterfaceGuidToLuid(guid, &mut luid) };
    code.is_ok().then(|| luid_value(&luid))
}

/// True for a real Wi-Fi adapter (not a filter or a virtual Wi-Fi Direct one).
pub(super) fn is_wifi_hardware(row: &MIB_IF_ROW2) -> bool {
    row.Type == IF_TYPE_IEEE80211 && is_hardware(row)
}

/// True for an interface backed by hardware and not a filter on top of one.
fn is_hardware(row: &MIB_IF_ROW2) -> bool {
    row.InterfaceAndOperStatusFlags._bitfield & (FLAG_HARDWARE | FLAG_FILTER) == FLAG_HARDWARE
}

/// The LUID as a number.
fn luid_value(luid: &NET_LUID_LH) -> u64 {
    // SAFETY: both views of the union are plain 64-bit data, valid for any bits.
    unsafe { luid.Value }
}

/// The IPv4 address inside a socket address. Output: `None` for another family or 0.0.0.0.
fn ipv4_of(addr: &SOCKADDR_INET) -> Option<Ipv4Addr> {
    // SAFETY: the family field overlaps in every view; the IPv4 view is read only for AF_INET.
    let value = unsafe {
        if addr.si_family != AF_INET {
            return None;
        }
        addr.Ipv4.sin_addr.S_un.S_addr
    };
    let addr = ipv4_from_net(value);
    (!addr.is_unspecified()).then_some(addr)
}

/// The usable IPv4 address of an interface; a self-assigned one (169.254) only as a last resort.
fn source_address(luid: u64) -> Option<Ipv4Addr> {
    let mut table = MibTable::<MIB_UNICASTIPADDRESS_TABLE>(std::ptr::null_mut());
    // SAFETY: the call stores a newly allocated table in the pointer it is given.
    let code = unsafe { GetUnicastIpAddressTable(AF_INET, &mut table.0) };
    if code.is_err() || table.0.is_null() {
        return None;
    }
    // SAFETY: on success the table holds NumEntries rows after its header.
    let rows: Vec<MIB_UNICASTIPADDRESS_ROW> =
        unsafe { copy_entries((&raw const (*table.0).Table).cast(), (*table.0).NumEntries) };
    rows.iter()
        .filter(|r| luid_value(&r.InterfaceLuid) == luid && r.DadState == IpDadStatePreferred)
        .filter_map(|r| ipv4_of(&r.Address))
        .min_by_key(|a| a.is_link_local())
}

/// The next hop of an interface's best default route.
fn default_gateway(luid: u64) -> Option<Ipv4Addr> {
    let mut table = MibTable::<MIB_IPFORWARD_TABLE2>(std::ptr::null_mut());
    // SAFETY: the call stores a newly allocated table in the pointer it is given.
    let code = unsafe { GetIpForwardTable2(AF_INET, &mut table.0) };
    if code.is_err() || table.0.is_null() {
        return None;
    }
    // SAFETY: on success the table holds NumEntries rows after its header.
    let rows: Vec<MIB_IPFORWARD_ROW2> =
        unsafe { copy_entries((&raw const (*table.0).Table).cast(), (*table.0).NumEntries) };
    rows.iter()
        .filter(|r| luid_value(&r.InterfaceLuid) == luid && r.DestinationPrefix.PrefixLength == 0)
        .filter_map(|r| ipv4_of(&r.NextHop).map(|hop| (r.Metric, hop)))
        .min_by_key(|(metric, _)| *metric)
        .map(|(_, hop)| hop)
}

/// An open ICMP handle, closed once when dropped.
struct IcmpHandle(HANDLE);

impl Drop for IcmpHandle {
    /// Closes the handle.
    fn drop(&mut self) {
        // SAFETY: the handle came from IcmpCreateFile and is closed only here.
        if let Err(e) = unsafe { IcmpCloseHandle(self.0) } {
            eprintln!("netwatcher: closing an ICMP handle: {e}");
        }
    }
}

/// Sends one echo and waits for its answer.
///
/// Inputs: source address (unspecified = whatever the default route uses), target, time limit in
/// seconds. Output: true when the target itself answered in time.
fn echo(source: Ipv4Addr, target: Ipv4Addr, timeout: f64) -> bool {
    // SAFETY: takes no arguments; needs no administrator rights.
    let Ok(handle) = (unsafe { IcmpCreateFile() }).map(IcmpHandle) else { return false };
    // Room for one reply, its data and the status block; u64 items keep it aligned.
    let mut reply = [0u64; 32];
    // SAFETY: payload and reply buffers outlive this synchronous call (no event, no callback),
    // and the sizes passed are their real sizes.
    let count = unsafe {
        IcmpSendEcho2Ex(
            handle.0,
            None,
            None,
            None,
            ipv4_to_net(source),
            ipv4_to_net(target),
            PAYLOAD.as_ptr().cast(),
            PAYLOAD.len() as u16,
            None,
            reply.as_mut_ptr().cast(),
            size_of_val(&reply) as u32,
            millis(timeout),
        )
    };
    if count == 0 {
        return false;
    }
    // SAFETY: a non-zero count means the buffer starts with a filled ICMP_ECHO_REPLY.
    let first = unsafe { reply.as_ptr().cast::<ICMP_ECHO_REPLY>().read() };
    // "Unreachable" messages from routers on the way also arrive as replies.
    first.Status == IP_SUCCESS && first.Address == ipv4_to_net(target)
}

/// Connects to `target:port` from `source`. Output: true when connected within `timeout` s.
fn connect_from(source: Ipv4Addr, target: Ipv4Addr, port: u16, timeout: f64) -> std::io::Result<()> {
    // Socket::new, bind and connect_timeout: a TCP socket tied to the source address, any port.
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    socket.bind(&SocketAddr::from((source, 0)).into())?;
    let limit = Duration::from_millis(u64::from(millis(timeout)));
    socket.connect_timeout(&SocketAddr::from((target, port)).into(), limit)
}

/// Probes and counters of one Wi-Fi interface.
pub(super) struct WindowsNet {
    iface: Iface,
}

impl WindowsNet {
    /// Builds the probes for `iface`.
    pub(super) fn new(iface: Iface) -> WindowsNet {
        WindowsNet { iface }
    }
}

impl Net for WindowsNet {
    /// One echo from the Wi-Fi address; false when the interface has no address.
    fn ping(&mut self, target: Ipv4Addr, timeout: f64) -> bool {
        source_address(self.iface.luid).is_some_and(|source| echo(source, target, timeout))
    }

    /// `count` echoes, each on its own thread because the call blocks. Every echo may be answered
    /// until `wait` s after the last one was sent.
    fn ping_burst(&mut self, target: Ipv4Addr, count: u32, interval: f64, wait: f64) -> u32 {
        let Some(source) = source_address(self.iface.luid) else { return 0 };
        std::thread::scope(|scope| {
            let mut probes = Vec::new();
            for i in 0..count {
                let left = f64::from(count - 1 - i) * interval;
                probes.push(scope.spawn(move || echo(source, target, left + wait)));
                if i + 1 < count {
                    std::thread::sleep(Duration::from_secs_f64(interval.max(0.0)));
                }
            }
            probes.into_iter().filter_map(|p| p.join().ok()).filter(|answered| *answered).count() as u32
        })
    }

    /// A TCP connect from the Wi-Fi address.
    fn tcp_check(&mut self, target: Ipv4Addr, port: u16, timeout: f64) -> bool {
        source_address(self.iface.luid)
            .is_some_and(|source| connect_from(source, target, port, timeout).is_ok())
    }

    /// One echo with no source address, so Windows routes it (through a VPN when one is up).
    fn ping_default_route(&mut self, target: Ipv4Addr, timeout: f64) -> bool {
        echo(Ipv4Addr::UNSPECIFIED, target, timeout)
    }

    /// True when another hardware interface is up with a link.
    fn other_physical_up(&mut self) -> bool {
        interface_rows().iter().any(|r| {
            is_hardware(r)
                && luid_value(&r.InterfaceLuid) != self.iface.luid
                && r.OperStatus == IfOperStatusUp
                && r.MediaConnectState != MediaConnectStateDisconnected
        })
    }

    /// The next hop of the Wi-Fi interface's default route.
    fn gateway(&mut self) -> Option<Ipv4Addr> {
        default_gateway(self.iface.luid)
    }

    /// Bytes sent on the interface.
    fn tx_bytes(&mut self) -> Option<u64> {
        interface_row(self.iface.luid).map(|row| row.OutOctets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod interface_table {
        use super::*;

        #[test]
        fn it_finds_each_listed_interface_again_by_luid() {
            let rows = interface_rows();
            assert!(!rows.is_empty());
            for row in &rows {
                let iface = iface_of(row);
                let again = interface_row(iface.luid).expect("a listed interface has a row");
                assert_eq!(again.InterfaceIndex, row.InterfaceIndex);
            }
        }

        #[test]
        fn it_has_nothing_for_an_unknown_interface() {
            assert!(interface_row(u64::MAX).is_none());
            assert!(source_address(u64::MAX).is_none());
            assert!(default_gateway(u64::MAX).is_none());
        }
    }

    mod probes {
        use super::*;

        #[test]
        fn it_connects_from_a_chosen_source_address() {
            let server = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = server.local_addr().unwrap().port();
            assert!(connect_from(Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST, port, 2.0).is_ok());
            drop(server);
            assert!(connect_from(Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST, port, 0.5).is_err());
        }

        #[test]
        fn it_gets_an_echo_from_the_loopback_address() {
            assert!(echo(Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST, 2.0));
        }
    }
}
