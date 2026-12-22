//! Test doubles for the Linux Wi-Fi stacks: a bus, an `nmcli` and a wpa_supplicant control port
//! that answer with canned replies and remember what they were asked.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::rc::Rc;

use super::bus::{Args, Bus, BusError, BusFault, BusResult, SetVal, Val};
use super::nm::Nmcli;
use super::wpa_socket::CtrlPort;
use crate::command::Output;

/// Canned replies by key; the last reply of a key is repeated.
struct Script<T> {
    replies: RefCell<HashMap<String, VecDeque<T>>>,
    asked: RefCell<Vec<String>>,
}

impl<T: Clone> Script<T> {
    /// An empty script.
    fn new() -> Script<T> {
        Script { replies: RefCell::new(HashMap::new()), asked: RefCell::new(Vec::new()) }
    }

    /// Adds a reply for `key`, after the ones already there.
    fn add(&self, key: &str, reply: T) {
        self.replies.borrow_mut().entry(key.to_string()).or_default().push_back(reply);
    }

    /// Replaces all replies for `key`.
    fn put(&self, key: &str, reply: T) {
        self.replies.borrow_mut().insert(key.to_string(), VecDeque::from([reply]));
    }

    /// Records the question and gives the next reply.
    fn answer(&self, key: &str) -> Option<T> {
        self.asked.borrow_mut().push(key.to_string());
        let mut all = self.replies.borrow_mut();
        let queue = all.get_mut(key)?;
        if queue.len() > 1 { queue.pop_front() } else { queue.front().cloned() }
    }
}

/// A scripted bus. Keys: `PATH METHOD ARGS`, see `key`.
pub struct FakeBus {
    script: Script<BusResult<Vec<Val>>>,
    owners: RefCell<BTreeSet<String>>,
}

impl FakeBus {
    /// A bus where nothing runs.
    pub fn new() -> Rc<FakeBus> {
        Rc::new(FakeBus { script: Script::new(), owners: RefCell::new(BTreeSet::new()) })
    }

    /// Makes service `name` present.
    pub fn own(&self, name: &str) {
        self.owners.borrow_mut().insert(name.to_string());
    }

    /// Adds a one-value reply.
    pub fn on(&self, key: &str, reply: Val) {
        self.script.add(key, Ok(vec![reply]));
    }

    /// Replaces the replies of `key` by a one-value reply.
    pub fn put(&self, key: &str, reply: Val) {
        self.script.put(key, Ok(vec![reply]));
    }

    /// Makes `key` succeed without values.
    pub fn accept(&self, key: &str) {
        self.script.put(key, Ok(Vec::new()));
    }

    /// Makes `key` fail.
    pub fn fail(&self, key: &str, fault: BusFault, name: &str) {
        self.script.put(key, Err(BusError { fault, name: name.into(), message: name.into() }));
    }

    /// Makes `key` fail once and succeed without values from then on.
    pub fn fail_once(&self, key: &str, fault: BusFault, name: &str) {
        self.fail(key, fault, name);
        self.script.add(key, Ok(Vec::new()));
    }

    /// Every call so far, as keys.
    pub fn asked(&self) -> Vec<String> {
        self.script.asked.borrow().clone()
    }
}

/// The key of a call: `PATH METHOD ARGS` with arguments in a short readable form.
fn key(path: &str, method: &str, args: &Args) -> String {
    let pairs =
        |m: &[(String, String)]| m.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(",");
    let value = |v: &SetVal| match v {
        SetVal::Bool(b) => b.to_string(),
        SetVal::Strings(m) => format!("{{{}}}", pairs(m)),
    };
    let text = match args {
        Args::None => String::new(),
        Args::Str(s) | Args::Path(s) => s.clone(),
        Args::Bytes(b) => b.iter().map(|x| format!("{x:02x}")).collect(),
        Args::Two(a, b) => format!("{a}.{b}"),
        Args::Set(i, p, v) => format!("{i}.{p}={}", value(v)),
        Args::Prop(p, v) => format!("{p}={}", value(v)),
        Args::Strings(m) => pairs(m),
    };
    format!("{path} {method} {text}").trim_end().to_string()
}

impl Bus for FakeBus {
    /// Calls a method and gives the values of its reply.
    fn call(&self, dest: &str, path: &str, _iface: &str, method: &str, args: &Args) -> BusResult<Vec<Val>> {
        let k = key(path, method, args);
        self.script.answer(&k).unwrap_or_else(|| {
            Err(BusError {
                fault: BusFault::Refused,
                name: String::new(),
                message: format!("{dest}: no {k}"),
            })
        })
    }

    /// True when service `name` is running.
    fn has_owner(&self, name: &str) -> bool {
        self.owners.borrow().contains(name)
    }
}

/// A scripted `nmcli`. Keys are the arguments joined by spaces.
pub struct FakeNmcli {
    script: Script<Output>,
}

impl FakeNmcli {
    /// An `nmcli` that fails every command.
    pub fn new() -> Rc<FakeNmcli> {
        Rc::new(FakeNmcli { script: Script::new() })
    }

    /// Makes `args` succeed with `stdout` (replacing an earlier reply).
    pub fn put(&self, args: &str, stdout: &str) {
        self.script.put(args, Output { ok: true, stdout: stdout.into(), stderr: String::new() });
    }

    /// Makes `args` fail with `stderr`.
    pub fn fail(&self, args: &str, stderr: &str) {
        self.script.put(args, Output { ok: false, stdout: String::new(), stderr: stderr.into() });
    }

    /// Every command so far.
    pub fn asked(&self) -> Vec<String> {
        self.script.asked.borrow().clone()
    }
}

impl Nmcli for FakeNmcli {
    /// Runs `nmcli` with `args`.
    fn run(&self, args: &[&str]) -> Output {
        self.script.answer(&args.join(" ")).unwrap_or_default()
    }
}

/// A scripted control socket, shared so a test can change replies while a stack owns it.
#[derive(Clone)]
pub struct FakePort {
    script: Rc<Script<String>>,
}

impl FakePort {
    /// A port that answers `PONG` to `PING` and nothing else.
    pub fn new() -> FakePort {
        let port = FakePort { script: Rc::new(Script::new()) };
        port.put("PING", "PONG\n");
        port
    }

    /// Sets the reply to `cmd`.
    pub fn put(&self, cmd: &str, reply: &str) {
        self.script.put(cmd, reply.to_string());
    }

    /// Adds a reply to `cmd` after the ones already there.
    pub fn then(&self, cmd: &str, reply: &str) {
        self.script.add(cmd, reply.to_string());
    }

    /// Every command so far.
    pub fn asked(&self) -> Vec<String> {
        self.script.asked.borrow().clone()
    }
}

impl CtrlPort for FakePort {
    /// Sends `cmd` and gives the reply; `None` when none came.
    fn request(&mut self, cmd: &str) -> Option<String> {
        self.script.answer(cmd)
    }
}

/// A `Val::Map` from literal entries.
pub fn map(entries: &[(&str, Val)]) -> Val {
    Val::Map(entries.iter().map(|(k, v)| (k.to_string(), v.clone())).collect())
}

/// A `Val::Str`.
pub fn text(s: &str) -> Val {
    Val::Str(s.to_string())
}

/// A byte array value.
pub fn bytes(b: &[u8]) -> Val {
    Val::List(b.iter().map(|x| Val::Int(i64::from(*x))).collect())
}
