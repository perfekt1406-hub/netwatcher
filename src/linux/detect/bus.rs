//! The D-Bus seam of the Linux Wi-Fi stacks: one blocking `call` with a time limit, replies as a
//! small self-describing value (`Val`), and the real system bus behind it (`SystemBus`).
//!
//! The stacks (`wpa_dbus`, `iwd`, `connman`) only see the `Bus` trait, so the tests answer with
//! canned values. The real bus addresses a service by its current owner, never by its well-known
//! name: a call to an owner can never make the bus start a stopped Wi-Fi daemon.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use zbus::{Connection, ObjectPath, Structure, Variant};

/// Longest wait for one reply. Calls that finish later (iwd's `Connect`) go on in the daemon.
const CALL_LIMIT: Duration = Duration::from_secs(5);
/// Pause before a silent bus is tried again.
const STUCK_PAUSE: Duration = Duration::from_secs(60);
/// The bus's own service, object and interface name.
const DBUS: &str = "org.freedesktop.DBus";
/// The standard interface for reading and writing properties.
const PROPS: &str = "org.freedesktop.DBus.Properties";

/// A D-Bus value without its wire types: variants are unwrapped, object paths are strings,
/// structs and arrays are lists, dictionaries keep their order.
#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    /// A boolean.
    Bool(bool),
    /// Any integer type.
    Int(i64),
    /// A string, object path or signature.
    Str(String),
    /// An array or a struct.
    List(Vec<Val>),
    /// A dictionary with string or object path keys.
    Map(Vec<(String, Val)>),
    /// A type no Wi-Fi stack uses here (floats, file descriptors).
    Other,
}

impl Val {
    /// The text, when this is a string or an object path.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Val::Str(s) => Some(s),
            _ => None,
        }
    }

    /// The number, when this is an integer.
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Val::Int(n) => Some(*n),
            _ => None,
        }
    }

    /// The truth value, when this is a boolean.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Val::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// The items of an array or struct (empty for anything else).
    pub fn items(&self) -> &[Val] {
        match self {
            Val::List(l) => l,
            _ => &[],
        }
    }

    /// The entries of a dictionary (empty for anything else).
    pub fn entries(&self) -> &[(String, Val)] {
        match self {
            Val::Map(m) => m,
            _ => &[],
        }
    }

    /// The dictionary entry named `key`.
    pub fn get(&self, key: &str) -> Option<&Val> {
        self.entries().iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// The text of dictionary entry `key`.
    pub fn text(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(Val::as_str)
    }

    /// The number in dictionary entry `key`.
    pub fn int(&self, key: &str) -> Option<i64> {
        self.get(key).and_then(Val::as_int)
    }

    /// A byte array (`ay`) as bytes; `None` when an item is not a byte.
    pub fn bytes(&self) -> Option<Vec<u8>> {
        match self {
            Val::List(l) => l.iter().map(|v| v.as_int().and_then(|n| u8::try_from(n).ok())).collect(),
            _ => None,
        }
    }
}

/// The value given to a property write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetVal {
    /// A boolean property.
    Bool(bool),
    /// A dictionary of strings (`a{sv}`).
    Strings(Vec<(String, String)>),
}

/// The argument shapes the Wi-Fi stacks need.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Args {
    /// No arguments.
    None,
    /// One string.
    Str(String),
    /// One object path.
    Path(String),
    /// One byte array.
    Bytes(Vec<u8>),
    /// Two strings (interface and property name).
    Two(String, String),
    /// Interface, property name and new value.
    Set(String, String, SetVal),
    /// Property name and new value (ConnMan's own `SetProperty`).
    Prop(String, SetVal),
    /// A dictionary of strings (`a{sv}`).
    Strings(Vec<(String, String)>),
}

/// What kind of failure a call met, as far as the stacks care.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusFault {
    /// No reply within the time limit (the daemon may still be working on it).
    Timeout,
    /// The bus or the service does not allow it (not root).
    Denied,
    /// The service is not running, or there is no bus.
    NoService,
    /// The service answered with an error.
    Refused,
}

/// A failed call: its kind, the D-Bus error name and the message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BusError {
    /// The kind of failure.
    pub fault: BusFault,
    /// The error name (`net.connman.iwd.Busy`), or empty.
    pub name: String,
    /// The human-readable message.
    pub message: String,
}

impl fmt::Display for BusError {
    /// Writes the message, or the error name when there is no message.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.message.is_empty() { &self.name } else { &self.message })
    }
}

/// Result of a call.
pub type BusResult<T> = Result<T, BusError>;

/// Blocking access to the system bus.
pub trait Bus {
    /// Calls `iface.method` on object `path` of service `dest`. Output: the reply's values.
    fn call(&self, dest: &str, path: &str, iface: &str, method: &str, args: &Args) -> BusResult<Vec<Val>>;

    /// True when service `name` is running (never starts it).
    fn has_owner(&self, name: &str) -> bool;

    /// All properties of `iface` on object `path`, as a `Val::Map`.
    fn get_all(&self, dest: &str, path: &str, iface: &str) -> BusResult<Val> {
        let reply = self.call(dest, path, PROPS, "GetAll", &Args::Str(iface.to_string()))?;
        Ok(reply.into_iter().next().unwrap_or(Val::Map(Vec::new())))
    }

    /// One property of `iface` on object `path`.
    fn get(&self, dest: &str, path: &str, iface: &str, prop: &str) -> BusResult<Val> {
        let reply = self.call(dest, path, PROPS, "Get", &Args::Two(iface.to_string(), prop.to_string()))?;
        Ok(reply.into_iter().next().unwrap_or(Val::Other))
    }

    /// Writes property `prop` of `iface` on object `path`.
    fn set(&self, dest: &str, path: &str, iface: &str, prop: &str, value: SetVal) -> BusResult<()> {
        self.call(dest, path, PROPS, "Set", &Args::Set(iface.to_string(), prop.to_string(), value))?;
        Ok(())
    }

    /// Every object of service `dest` with its interfaces and properties, as a `Val::Map`.
    fn managed_objects(&self, dest: &str) -> BusResult<Val> {
        let reply =
            self.call(dest, "/", "org.freedesktop.DBus.ObjectManager", "GetManagedObjects", &Args::None)?;
        Ok(reply.into_iter().next().unwrap_or(Val::Map(Vec::new())))
    }
}

/// The real system bus. Connects on first use and again after the bus went away.
#[derive(Default)]
pub struct SystemBus {
    conn: RefCell<Option<Connection>>,
    /// Well-known name -> current owner (`:1.8`).
    owners: RefCell<HashMap<String, String>>,
    /// Set when the bus took a connection but never greeted it: no new try before this time.
    stuck_until: Cell<Option<Instant>>,
}

/// A failure to reach the bus itself.
fn no_bus(why: &str) -> BusError {
    BusError { fault: BusFault::NoService, name: String::new(), message: format!("no system D-Bus: {why}") }
}

/// Connects to the system bus, waiting at most `CALL_LIMIT`.
///
/// zbus's `method_timeout` does not cover the greeting, so a bus that accepts connections and
/// then stays silent would block the watcher for good. The greeting runs on its own thread,
/// which is left behind when it takes too long.
fn connect_in_time() -> BusResult<Connection> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        // conn::Builder::system: honors DBUS_SYSTEM_BUS_ADDRESS (the lab's private bus);
        // method_timeout makes every later call fail with TimedOut instead of waiting forever.
        let built = zbus::block_on(zbus::conn::Builder::system().method_timeout(CALL_LIMIT).build());
        // The receiver is gone when this took too long: the connection is then dropped here.
        let _ = tx.send(built);
    });
    match rx.recv_timeout(CALL_LIMIT) {
        Ok(built) => built.map_err(|e| no_bus(&e.to_string())),
        Err(_) => Err(BusError { fault: BusFault::Timeout, ..no_bus("no answer") }),
    }
}

impl SystemBus {
    /// A bus that is not connected yet.
    pub fn new() -> SystemBus {
        SystemBus::default()
    }

    /// The open connection, made when missing or closed.
    fn connection(&self) -> BusResult<Connection> {
        if let Some(c) = self.conn.borrow().as_ref().filter(|c| !c.is_closed()) {
            return Ok(c.clone());
        }
        self.owners.borrow_mut().clear();
        if self.stuck_until.get().is_some_and(|t| Instant::now() < t) {
            return Err(no_bus("no answer lately"));
        }
        let conn = connect_in_time().inspect_err(|e| {
            if e.fault == BusFault::Timeout {
                self.stuck_until.set(Some(Instant::now() + STUCK_PAUSE));
            }
        })?;
        *self.conn.borrow_mut() = Some(conn.clone());
        Ok(conn)
    }

    /// The unique name that owns `name` now; `known` allows the remembered one.
    fn owner(&self, conn: &Connection, name: &str, known: bool) -> BusResult<String> {
        if known && let Some(o) = self.owners.borrow().get(name) {
            return Ok(o.clone());
        }
        self.owners.borrow_mut().remove(name);
        let reply = send(conn, DBUS, "/org/freedesktop/DBus", DBUS, "GetNameOwner", &Args::Str(name.into()))?;
        let Some(owner) = reply.first().and_then(Val::as_str) else {
            return Err(BusError {
                fault: BusFault::NoService,
                name: String::new(),
                message: format!("{name} is not running"),
            });
        };
        self.owners.borrow_mut().insert(name.to_string(), owner.to_string());
        Ok(owner.to_string())
    }
}

impl Bus for SystemBus {
    /// Calls a method and gives the values of its reply.
    fn call(&self, dest: &str, path: &str, iface: &str, method: &str, args: &Args) -> BusResult<Vec<Val>> {
        let conn = self.connection()?;
        let owner = self.owner(&conn, dest, true)?;
        let first = send(&conn, &owner, path, iface, method, args);
        if !matches!(&first, Err(e) if e.fault == BusFault::NoService) {
            return first;
        }
        // The daemon restarted and has a new unique name: look it up again, once.
        let owner = self.owner(&conn, dest, false)?;
        send(&conn, &owner, path, iface, method, args)
    }

    /// True when service `name` is running.
    fn has_owner(&self, name: &str) -> bool {
        self.connection().and_then(|c| self.owner(&c, name, false)).is_ok()
    }
}

/// Sends one method call and waits for its reply (at most `CALL_LIMIT`).
///
/// Inputs: connection, bus name, object path, interface, method, arguments. Output: the values.
fn send(
    conn: &Connection,
    dest: &str,
    path: &str,
    iface: &str,
    method: &str,
    args: &Args,
) -> BusResult<Vec<Val>> {
    // Connection::call_method: the wire signature comes from the type of the body argument.
    let reply = zbus::block_on(async {
        let to = Some(dest);
        let on = Some(iface);
        match args {
            Args::None => conn.call_method(to, path, on, method, &()).await,
            Args::Str(s) => conn.call_method(to, path, on, method, &s.as_str()).await,
            Args::Path(p) => conn.call_method(to, path, on, method, &ObjectPath::try_from(p.as_str())?).await,
            Args::Bytes(b) => conn.call_method(to, path, on, method, &b.as_slice()).await,
            Args::Two(a, b) => conn.call_method(to, path, on, method, &(a.as_str(), b.as_str())).await,
            Args::Set(i, p, v) => {
                conn.call_method(to, path, on, method, &(i.as_str(), p.as_str(), set_variant(v))).await
            }
            Args::Prop(p, v) => conn.call_method(to, path, on, method, &(p.as_str(), set_variant(v))).await,
            Args::Strings(m) => conn.call_method(to, path, on, method, &string_map(m)).await,
        }
    })
    .map_err(|e| bus_error(&e))?;
    let body = reply.body();
    if body.is_empty() {
        return Ok(Vec::new());
    }
    // Body::deserialize to a Structure: every reply argument becomes one field.
    let fields: Structure<'_> = body.deserialize().map_err(|e| bus_error(&e))?;
    Ok(fields.fields().iter().map(to_val).collect())
}

/// A dictionary of strings in the `a{sv}` shape.
fn string_map(pairs: &[(String, String)]) -> HashMap<&str, Variant<'_>> {
    pairs.iter().map(|(k, v)| (k.as_str(), Variant::from(v.as_str()))).collect()
}

/// The variant to write for a property value.
fn set_variant(value: &SetVal) -> Variant<'_> {
    match value {
        SetVal::Bool(b) => Variant::from(*b),
        SetVal::Strings(m) => Variant::from(string_map(m)),
    }
}

/// Converts a wire value to a `Val`.
fn to_val(v: &Variant<'_>) -> Val {
    match v {
        Variant::U8(n) => Val::Int((*n).into()),
        Variant::Bool(b) => Val::Bool(*b),
        Variant::I16(n) => Val::Int((*n).into()),
        Variant::U16(n) => Val::Int((*n).into()),
        Variant::I32(n) => Val::Int((*n).into()),
        Variant::U32(n) => Val::Int((*n).into()),
        Variant::I64(n) => Val::Int(*n),
        Variant::U64(n) => i64::try_from(*n).map_or(Val::Other, Val::Int),
        Variant::Str(s) => Val::Str(s.as_str().to_string()),
        Variant::Signature(s) => Val::Str(s.to_string()),
        Variant::ObjectPath(p) => Val::Str(p.as_str().to_string()),
        Variant::Variant(inner) => to_val(inner),
        Variant::Array(a) => Val::List(a.inner().iter().map(to_val).collect()),
        Variant::Structure(s) => Val::List(s.fields().iter().map(to_val).collect()),
        Variant::Dict(d) => Val::Map(
            d.iter()
                .filter_map(|(k, v)| to_val(k).as_str().map(|key| (key.to_string(), to_val(v))))
                .collect(),
        ),
        _ => Val::Other,
    }
}

/// Sorts a zbus error into the kinds the stacks act on.
fn bus_error(e: &zbus::Error) -> BusError {
    // DBusError::name / description: the wire name and text of a standard error reply.
    use zbus::DBusError;
    let (name, message) = match e {
        zbus::Error::InputOutput(io) if io.kind() == std::io::ErrorKind::TimedOut => {
            return BusError {
                fault: BusFault::Timeout,
                name: String::new(),
                message: format!("no answer within {} s", CALL_LIMIT.as_secs()),
            };
        }
        zbus::Error::InputOutput(io) => {
            return BusError {
                fault: BusFault::NoService,
                name: String::new(),
                message: format!("D-Bus connection: {io}"),
            };
        }
        zbus::Error::FDO(f) => (f.name().to_string(), f.description().unwrap_or_default().to_string()),
        zbus::Error::MethodError(n, m, _) => (n.to_string(), m.clone().unwrap_or_default()),
        other => (String::new(), other.to_string()),
    };
    BusError { fault: fault_of(&name), name, message }
}

/// The kind of failure behind D-Bus error `name`.
fn fault_of(name: &str) -> BusFault {
    match name.strip_prefix("org.freedesktop.DBus.Error.") {
        Some("AccessDenied" | "AuthFailed") => BusFault::Denied,
        Some("ServiceUnknown" | "NameHasNoOwner" | "Disconnected") => BusFault::NoService,
        Some("NoReply" | "Timeout" | "TimedOut") => BusFault::Timeout,
        _ => BusFault::Refused,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod values {
        use super::*;

        #[test]
        fn it_unwraps_variants_and_keeps_bytes() {
            let v = Variant::Variant(Box::new(Variant::from(vec![2u8, 0, 255])));
            assert_eq!(to_val(&v).bytes(), Some(vec![2, 0, 255]));
        }

        #[test]
        fn it_reads_string_dictionaries() {
            let pairs = vec![("Type".to_string(), "active".to_string())];
            let v = to_val(&Variant::from(string_map(&pairs)));
            assert_eq!(v.text("Type"), Some("active"));
            assert_eq!(v.get("Other"), None);
        }

        #[test]
        fn it_refuses_bytes_from_other_lists() {
            assert_eq!(Val::List(vec![Val::Int(300)]).bytes(), None);
            assert_eq!(Val::Str("x".into()).bytes(), None);
        }
    }

    mod faults {
        use super::*;

        #[test]
        fn it_sorts_error_names() {
            assert_eq!(fault_of("org.freedesktop.DBus.Error.AccessDenied"), BusFault::Denied);
            assert_eq!(fault_of("org.freedesktop.DBus.Error.ServiceUnknown"), BusFault::NoService);
            assert_eq!(fault_of("net.connman.iwd.Busy"), BusFault::Refused);
        }

        #[test]
        fn it_sees_a_timeout() {
            let e = zbus::Error::from(std::io::Error::from(std::io::ErrorKind::TimedOut));
            assert_eq!(bus_error(&e).fault, BusFault::Timeout);
        }
    }
}
