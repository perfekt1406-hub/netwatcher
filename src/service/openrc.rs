//! The OpenRC service: generates the init script and names the commands that switch it on and off.

use std::path::{Path, PathBuf};

use super::{Definition, MARKER, ServiceFile, sh_quote, words};

/// Where the init script is written.
const SCRIPT: &str = "/etc/init.d/netwatcher";

/// The OpenRC service for the binary `exe` with an optional config file.
///
/// Output: the init script and the `rc-*` calls (nothing is written or run here).
pub fn definition(exe: &Path, config: Option<&Path>) -> Definition {
    Definition {
        files: vec![ServiceFile { path: PathBuf::from(SCRIPT), text: script(exe, config), mode: 0o755 }],
        start: vec![
            words(&["rc-update", "add", "netwatcher", "default"]),
            words(&["rc-service", "netwatcher", "start"]),
        ],
        stop: vec![
            words(&["rc-service", "netwatcher", "stop"]),
            words(&["rc-update", "del", "netwatcher", "default"]),
        ],
        ..Definition::default()
    }
}

/// The init script's text.
///
/// supervise-daemon restarts the watcher after a crash. It cannot single out exit status 78 (bad
/// config), so quick repeated failures make it give up instead. Without `retry` it stops waiting
/// 5 s after asking the watcher to stop, which can leave it running.
fn script(exe: &Path, config: Option<&Path>) -> String {
    let config = config.map(|c| format!("--config {} ", sh_quote(&c.display().to_string())));
    // OpenRC evaluates command_args as shell text once more, hence the second quoting.
    let args = sh_quote(&format!("{}run", config.unwrap_or_default()));
    format!(
        "#!/sbin/openrc-run
# {MARKER}

description=\"Keeps the Wi-Fi on an access point that works\"
supervisor=supervise-daemon
command={exe}
command_args={args}
respawn_delay=5
respawn_max=5
respawn_period=60
retry='TERM/45/KILL/5'
umask=0022

depend() {{
\tafter wpa_supplicant NetworkManager iwd
}}

start_pre() {{
\tcheckpath --directory --mode 0700 --owner root:root /run/netwatcher
}}
",
        exe = sh_quote(&exe.display().to_string()),
    )
}

#[cfg(test)]
mod tests {
    use super::super::tests::assert_golden;
    use super::*;

    mod init_script {
        use super::*;

        #[test]
        fn it_matches_the_golden_file() {
            let def = definition(Path::new("/usr/local/bin/netwatcher"), None);
            assert_golden(&def.files[0].text, include_str!("../../tests/fixtures/service/openrc"), "openrc");
        }

        #[test]
        fn it_waits_for_the_cleanup_when_stopping() {
            assert!(script(Path::new("/b/n"), None).contains("\nretry='TERM/45/KILL/5'\n"));
        }

        #[test]
        fn it_quotes_the_config_path_twice() {
            let text = script(Path::new("/b/n"), Some(Path::new("/etc/a b")));
            assert!(text.contains(r"command_args='--config '\''/etc/a b'\'' run'"));
        }
    }
}
