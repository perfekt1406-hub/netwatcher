//! Running external programs safely: always a direct argv (never a shell), a minimal and
//! predictable environment (`LC_ALL=C`, a fixed `PATH` on Unix), a time limit, and both output
//! streams collected. Used for `nmcli`, `netsh`, `route`, `curl` and the user's own hooks.

use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

/// Longest wait for the end of the output once the program itself has ended. A background process
/// it started may hold the pipes open for as long as it lives.
const PIPE_GRACE: Duration = Duration::from_secs(1);
/// Longest time a program may still run once the watcher was asked to stop. Service managers kill
/// the watcher when stopping takes too long, and then its own cleanup never happens.
const STOP_GRACE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
/// Most bytes kept of each output stream.
const MAX_OUTPUT: usize = 4 << 20;

/// The running watcher's stop flag, if there is one.
static STOP: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

/// Sets the flag that cuts programs short once it is true; `None` when no watcher runs.
pub fn stop_on(flag: Option<Arc<AtomicBool>>) {
    *STOP.lock().unwrap_or_else(PoisonError::into_inner) = flag;
}

/// True once the watcher was asked to stop.
fn stopping() -> bool {
    let flag = STOP.lock().unwrap_or_else(PoisonError::into_inner);
    flag.as_ref().is_some_and(|f| f.load(Ordering::SeqCst))
}

/// What a finished command produced.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Output {
    /// True when it exited with status 0 within the time limit.
    pub ok: bool,
    /// Standard output.
    pub stdout: String,
    /// Standard error.
    pub stderr: String,
}

impl Output {
    /// Standard output and standard error joined, trimmed (for log sentences).
    pub fn text(&self) -> String {
        let mut all = self.stdout.trim().to_string();
        let err = self.stderr.trim();
        if !err.is_empty() {
            if !all.is_empty() {
                all.push('\n');
            }
            all.push_str(err);
        }
        all
    }
}

/// Runs `argv` followed by `extra` arguments, waiting at most `limit`.
///
/// Inputs: program and arguments (argv[0] is the program), extra arguments appended after them,
/// the time limit. Output: exit success and the collected output; a program that cannot be
/// started gives `ok = false` with the reason in `stderr`. A program still running at the limit
/// is killed together with its children (on Unix), as is one still running 10 s after the
/// watcher was asked to stop. Background processes of a program that ended by itself live on.
pub fn run(argv: &[String], extra: &[&str], limit: Duration) -> Output {
    let Some((prog, args)) = argv.split_first() else {
        return Output { ok: false, stdout: String::new(), stderr: "empty command".into() };
    };
    let mut cmd = Command::new(prog);
    cmd.args(args).args(extra).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    sanitize_env(&mut cmd);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // A process group of its own, so that `kill_all` reaches its children too.
        cmd.process_group(0);
    }
    // Command::spawn: starts the program without a shell; fails when it does not exist.
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Output { ok: false, stdout: String::new(), stderr: format!("{prog}: {e}") },
    };
    let out_reader = child.stdout.take().map(Reader::start);
    let err_reader = child.stderr.take().map(Reader::start);
    let mut deadline = Instant::now() + limit;
    let mut cut_short = false;
    let status = loop {
        if !cut_short && stopping() {
            cut_short = true;
            deadline = deadline.min(Instant::now() + STOP_GRACE);
        }
        // Child::try_wait: Some(status) once it exited, None while running.
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) | Err(_) => {
                kill_all(&mut child);
                break None;
            }
        }
    };
    let end = Instant::now() + PIPE_GRACE;
    let stdout = out_reader.map(|r| r.collect(end)).unwrap_or_default();
    let mut stderr = err_reader.map(|r| r.collect(end)).unwrap_or_default();
    if status.is_none() && cut_short {
        stderr.push_str(&format!("{prog}: ended because the watcher is stopping"));
    } else if status.is_none() {
        stderr.push_str(&format!("{prog}: no answer within {} s", limit.as_secs()));
    }
    Output { ok: status.map(|s| s.success()).unwrap_or(false), stdout, stderr }
}

/// Convenience: runs a program given as `&str` words.
pub fn run_words(words: &[&str], limit: Duration) -> Output {
    let argv: Vec<String> = words.iter().map(|s| s.to_string()).collect();
    run(&argv, &[], limit)
}

/// Kills `child` and, on Unix, everything in its process group, then collects its exit status.
fn kill_all(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(group) = libc::pid_t::try_from(child.id()) {
        // SAFETY: kill only takes numbers. The child leads the group named by its pid, and that
        // pid cannot belong to anything else before the wait below.
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Reads one output stream on its own thread, so that a full pipe never blocks the program.
struct Reader {
    /// What was read so far; `None` once nobody wants it any more.
    text: Arc<Mutex<Option<Vec<u8>>>>,
    /// Gets a message, or is closed, at the end of the stream.
    ended: mpsc::Receiver<()>,
}

impl Reader {
    /// Starts reading `stream`.
    fn start<R: Read + Send + 'static>(mut stream: R) -> Reader {
        let text = Arc::new(Mutex::new(Some(Vec::new())));
        let (end, ended) = mpsc::channel();
        let shared = text.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                let n = match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                // Past the cap, or once abandoned, the output is still read but thrown away.
                if let Some(kept) = shared.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
                    kept.extend_from_slice(&buf[..n.min(MAX_OUTPUT - kept.len())]);
                }
            }
            // Fails only when `collect` has already given up waiting.
            let _ = end.send(());
        });
        Reader { text, ended }
    }

    /// The text read by the end of the stream, or by `until` if that comes first.
    fn collect(self, until: Instant) -> String {
        // Both outcomes are fine: the stream ended, or its holder keeps it open.
        let _ = self.ended.recv_timeout(until.saturating_duration_since(Instant::now()));
        let text = self.text.lock().unwrap_or_else(PoisonError::into_inner).take();
        String::from_utf8_lossy(&text.unwrap_or_default()).into_owned()
    }
}

/// The fixed program search path. The `/usr/local` folders are left out where someone other than
/// root can change them (Homebrew on a Mac, for one): root would run whatever is put there.
#[cfg(unix)]
fn search_path() -> String {
    let local =
        ["/usr/local/sbin", "/usr/local/bin"].into_iter().filter(|d| check_path(Path::new(d)).is_ok());
    local.chain(["/usr/sbin", "/usr/bin", "/sbin", "/bin"]).collect::<Vec<_>>().join(":")
}

/// Checks that only root decides what `path` leads to: every folder and link on the way, and the
/// file itself, must belong to root and not be writable by others. A shared folder with the
/// sticky bit (`/tmp`) is fine for what is already in it, but not for something still missing.
///
/// Input: a path (a relative one starts at the current folder). Output: `Err` naming the problem.
#[cfg(unix)]
pub fn check_path(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    /// As many links as Linux itself follows.
    const MAX_LINKS: u32 = 40;
    let full = std::path::absolute(path).map_err(|e| format!("cannot check {}: {e}", path.display()))?;
    // Parts still to visit, the next one last.
    let mut todo: Vec<_> = full.components().rev().map(|c| c.as_os_str().to_owned()).collect();
    let mut at = std::path::PathBuf::new();
    let (mut links, mut shared) = (0, false);
    while let Some(part) = todo.pop() {
        if part == ".." {
            at.pop();
            continue;
        }
        let next = at.join(&part);
        // symlink_metadata: the entry itself, not what a link points to.
        let meta = match std::fs::symlink_metadata(&next) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !shared => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!("{} does not exist and any user could create it", next.display()));
            }
            Err(e) => return Err(format!("cannot check {}: {e}", next.display())),
        };
        if meta.uid() != 0 {
            return Err(format!("{} is not owned by root", next.display()));
        }
        if meta.is_symlink() {
            links += 1;
            if links > MAX_LINKS {
                return Err(format!("{} leads through too many links", path.display()));
            }
            let target =
                std::fs::read_link(&next).map_err(|e| format!("cannot check {}: {e}", next.display()))?;
            // An absolute target starts with `/`, which `join` above lets replace `at`.
            todo.extend(target.components().rev().map(|c| c.as_os_str().to_owned()));
            continue;
        }
        let writable = meta.mode() & 0o022 != 0;
        shared = writable && meta.is_dir() && meta.mode() & 0o1000 != 0;
        if writable && !shared {
            return Err(format!("{} can be changed by users other than root", next.display()));
        }
        at = next;
    }
    Ok(())
}

/// On Windows the install step sets an Administrators-only ACL; nothing to check per path here.
#[cfg(not(unix))]
pub fn check_path(_path: &Path) -> Result<(), String> {
    Ok(())
}

/// Gives the child a predictable environment: C locale (so tools print untranslated words) and,
/// on Unix, only a fixed system `PATH` plus the D-Bus address when one is set (the lab uses a
/// private bus).
fn sanitize_env(cmd: &mut Command) {
    #[cfg(unix)]
    {
        let bus = std::env::var("DBUS_SYSTEM_BUS_ADDRESS").ok();
        cmd.env_clear();
        cmd.env("PATH", search_path());
        if let Some(b) = bus {
            cmd.env("DBUS_SYSTEM_BUS_ADDRESS", b);
        }
    }
    cmd.env("LC_ALL", "C");
    cmd.env("LANG", "C");
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    mod running {
        use super::*;

        #[test]
        fn it_collects_output_without_a_shell() {
            let out = run_words(&["sh", "-c", "echo a; echo b >&2"], Duration::from_secs(5));
            assert!(out.ok);
            assert_eq!(out.text(), "a\nb");
        }

        #[test]
        fn it_passes_arguments_literally() {
            let argv = vec!["printf".to_string(), "%s".to_string()];
            let out = run(&argv, &["$(rm -rf /); `x`"], Duration::from_secs(5));
            assert_eq!(out.stdout, "$(rm -rf /); `x`");
        }

        #[test]
        fn it_kills_a_program_past_its_limit() {
            let t = Instant::now();
            let out = run_words(&["sleep", "10"], Duration::from_millis(300));
            assert!(!out.ok);
            assert!(t.elapsed() < Duration::from_secs(3));
        }

        #[test]
        fn it_returns_although_a_background_child_holds_the_output() {
            let t = Instant::now();
            let out = run_words(&["sh", "-c", "echo started; sleep 8 &"], Duration::from_secs(5));
            assert!(out.ok);
            assert_eq!(out.stdout, "started\n");
            assert!(t.elapsed() < Duration::from_secs(4));
        }

        #[test]
        fn it_kills_the_children_of_a_program_past_its_limit() {
            let dir = tempfile::tempdir().unwrap();
            let late = dir.path().join("late");
            let script = format!("(sleep 1; touch '{}') & wait", late.display());
            let t = Instant::now();
            assert!(!run_words(&["sh", "-c", &script], Duration::from_millis(200)).ok);
            assert!(t.elapsed() < Duration::from_millis(900));
            std::thread::sleep(Duration::from_millis(1500));
            assert!(!late.exists());
        }

        #[test]
        fn it_ends_soon_after_the_watcher_is_asked_to_stop() {
            let t = Instant::now();
            stop_on(Some(Arc::new(AtomicBool::new(true))));
            let out = run_words(&["sleep", "30"], Duration::from_secs(20));
            stop_on(None);
            assert!(!out.ok);
            assert!(t.elapsed() < Duration::from_secs(5));
        }

        #[test]
        fn it_reports_a_missing_program() {
            let out = run_words(&["/no/such/program"], Duration::from_secs(1));
            assert!(!out.ok && !out.stderr.is_empty());
        }
    }

    mod trust {
        use super::*;

        #[test]
        fn it_accepts_what_only_root_can_change() {
            assert_eq!(check_path(Path::new("/bin/sh")), Ok(()));
            assert_eq!(check_path(Path::new("/etc/no-such-file")), Ok(()));
        }

        #[test]
        fn it_refuses_a_missing_file_in_a_shared_folder() {
            assert!(check_path(Path::new("/tmp/netwatcher-no-such-file")).is_err());
        }

        #[test]
        fn it_follows_links_to_where_they_lead() {
            let dir = tempfile::tempdir().unwrap();
            let link = dir.path().join("link");
            std::os::unix::fs::symlink("/etc", &link).unwrap();
            // The target is fine, but the owner of the link can point it elsewhere.
            assert!(check_path(&link).is_err());
        }
    }
}
