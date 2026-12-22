//! The macOS LaunchDaemon: generates the property list and names the `launchctl` calls that
//! switch it on and off.

use std::path::{Path, PathBuf};

use super::{Definition, MARKER, ServiceFile, words};

/// Where the property list is written.
const PLIST: &str = "/Library/LaunchDaemons/netwatcher.plist";
/// Where launchd sends the daemon's error output (config errors show up here).
pub const ERROR_LOG: &str = "/Library/Logs/netwatcher.err.log";

/// The LaunchDaemon for the binary `exe` with an optional config file.
///
/// Output: the property list and the `launchctl` calls (nothing is written or run here).
pub fn definition(exe: &Path, config: Option<&Path>) -> Definition {
    Definition {
        files: vec![ServiceFile { path: PathBuf::from(PLIST), text: plist(exe, config), mode: 0o644 }],
        start: vec![
            words(&["launchctl", "enable", "system/netwatcher"]),
            words(&["launchctl", "bootstrap", "system", PLIST]),
        ],
        stop: vec![words(&["launchctl", "bootout", "system/netwatcher"])],
        ..Definition::default()
    }
}

/// The property list's text.
///
/// launchd cannot single out exit status 78 (bad config), so restarts are 30 s apart.
fn plist(exe: &Path, config: Option<&Path>) -> String {
    let mut args = vec![exe.display().to_string()];
    if let Some(c) = config {
        args.extend(["--config".to_string(), c.display().to_string()]);
    }
    args.push("run".to_string());
    let args: String = args.iter().map(|a| format!("\t\t<string>{}</string>\n", xml_escape(a))).collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">
<!-- {MARKER} -->
<plist version=\"1.0\">
<dict>
\t<key>Label</key>
\t<string>netwatcher</string>
\t<key>ProgramArguments</key>
\t<array>
{args}\t</array>
\t<key>RunAtLoad</key>
\t<true/>
\t<key>KeepAlive</key>
\t<dict>
\t\t<key>SuccessfulExit</key>
\t\t<false/>
\t</dict>
\t<key>ThrottleInterval</key>
\t<integer>30</integer>
\t<key>Umask</key>
\t<integer>18</integer>
\t<key>StandardErrorPath</key>
\t<string>{ERROR_LOG}</string>
</dict>
</plist>
"
    )
}

/// Escapes text for an XML element.
fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::super::tests::assert_golden;
    use super::*;

    mod property_list {
        use super::*;

        #[test]
        fn it_matches_the_golden_file() {
            let exe = Path::new("/Library/Application Support/netwatcher/netwatcher");
            let def = definition(exe, None);
            assert_golden(
                &def.files[0].text,
                include_str!("../../tests/fixtures/service/launchd.plist"),
                "launchd.plist",
            );
        }

        #[test]
        fn it_escapes_the_config_path() {
            let text = plist(Path::new("/b/n"), Some(Path::new("/etc/a&b")));
            assert!(text.contains("<string>--config</string>\n\t\t<string>/etc/a&amp;b</string>"));
        }
    }
}
