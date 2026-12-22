//! The systemd service: generates the unit file and names the commands that switch it on and off.

use std::path::{Path, PathBuf};

use super::{Definition, MARKER, ServiceFile, words};

/// Where the unit is written.
const UNIT: &str = "/etc/systemd/system/netwatcher.service";

/// The systemd service for the binary `exe` with an optional config file.
///
/// Output: the unit file and the `systemctl` calls (nothing is written or run here).
pub fn definition(exe: &Path, config: Option<&Path>) -> Definition {
    Definition {
        files: vec![ServiceFile { path: PathBuf::from(UNIT), text: unit(exe, config), mode: 0o644 }],
        start: vec![
            words(&["systemctl", "daemon-reload"]),
            words(&["systemctl", "enable", "netwatcher.service"]),
            words(&["systemctl", "restart", "netwatcher.service"]),
        ],
        stop: vec![words(&["systemctl", "disable", "--now", "netwatcher.service"])],
        after_removal: vec![words(&["systemctl", "daemon-reload"])],
        ..Definition::default()
    }
}

/// The unit file's text.
///
/// Exit status 78 (bad config) is not restarted. The process keeps full root capabilities,
/// because driver resets and the user's hooks need them.
fn unit(exe: &Path, config: Option<&Path>) -> String {
    let config = config.map(|c| format!(" --config {}", quote(c))).unwrap_or_default();
    format!(
        "# {MARKER}\n\
[Unit]
Description=netwatcher: keeps the Wi-Fi on an access point that works
# Ordering only: started after, and so stopped before, whichever Wi-Fi stack is in use.
After=wpa_supplicant.service NetworkManager.service iwd.service
StartLimitIntervalSec=0

[Service]
ExecStart={exe}{config} run
Restart=on-failure
RestartSec=5
RestartPreventExitStatus=78
NoNewPrivileges=yes
ProtectHome=read-only
PrivateTmp=yes
UMask=0022
RuntimeDirectory=netwatcher
RuntimeDirectoryMode=0700
StateDirectory=netwatcher
StateDirectoryMode=0700

[Install]
WantedBy=multi-user.target
",
        exe = quote(exe),
    )
}

/// Quotes a path as one `ExecStart=` word: `\` and `"` are escaped, and `%` and `$` doubled so
/// that systemd expands neither.
fn quote(path: &Path) -> String {
    let text = path.display().to_string();
    let text = text.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%").replace('$', "$$");
    format!("\"{text}\"")
}

#[cfg(test)]
mod tests {
    use super::super::tests::assert_golden;
    use super::*;

    mod unit_file {
        use super::*;

        #[test]
        fn it_matches_the_golden_file() {
            let def = definition(Path::new("/usr/local/bin/netwatcher"), None);
            assert_golden(
                &def.files[0].text,
                include_str!("../../tests/fixtures/service/systemd.service"),
                "systemd.service",
            );
        }

        #[test]
        fn it_quotes_the_config_path() {
            let text = unit(Path::new("/b/n"), Some(Path::new("/etc/my 100%.conf")));
            assert!(text.contains("ExecStart=\"/b/n\" --config \"/etc/my 100%%.conf\" run\n"));
        }
    }
}
