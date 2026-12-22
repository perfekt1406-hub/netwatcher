//! The runit service: generates the `run` and `finish` scripts and names the link that makes
//! runit supervise them. Folder names differ between Void, Artix and Debian.

use std::path::{Path, PathBuf};

use super::{Definition, MARKER, ServiceFile, sh_quote};

/// Folders that hold service definitions; the first that exists is used.
const DEFINITIONS: [&str; 2] = ["/etc/runit/sv", "/etc/sv"];
/// Folders that runit watches for active services; the first that exists is used.
const ACTIVE: [&str; 3] = ["/var/service", "/run/runit/service", "/etc/service"];

/// The runit service for the binary `exe` with an optional config file.
///
/// Input `exists`: tells whether a folder exists (the real check, or a test's). Output: the
/// scripts, the link and the `sv` calls (nothing is written or run here). runit starts the
/// service by itself within 5 s of the link appearing.
pub fn definition(exe: &Path, config: Option<&Path>, exists: &dyn Fn(&Path) -> bool) -> Definition {
    let dir = first(&DEFINITIONS, exists).join("netwatcher");
    let link = first(&ACTIVE, exists).join("netwatcher");
    Definition {
        files: vec![
            ServiceFile { path: dir.join("run"), text: run_script(exe, config), mode: 0o755 },
            ServiceFile { path: dir.join("finish"), text: finish_script(), mode: 0o755 },
        ],
        // -w 30: waits for the watcher to clean up and end.
        stop: vec![
            ["sv", "-w", "30", "stop"]
                .map(str::to_string)
                .into_iter()
                .chain([link.display().to_string()])
                .collect(),
        ],
        links: vec![(link, dir.clone())],
        dirs: vec![dir],
        ..Definition::default()
    }
}

/// The first of `folders` that exists, or the last one when none does.
fn first(folders: &[&str], exists: &dyn Fn(&Path) -> bool) -> PathBuf {
    let found = folders.iter().find(|f| exists(Path::new(f))).or(folders.last());
    PathBuf::from(found.copied().unwrap_or_default())
}

/// The `run` script's text.
fn run_script(exe: &Path, config: Option<&Path>) -> String {
    let exe = sh_quote(&exe.display().to_string());
    let config =
        config.map(|c| format!(" --config {}", sh_quote(&c.display().to_string()))).unwrap_or_default();
    format!(
        "#!/bin/sh
# {MARKER}
exec 2>&1
umask 022
install -d -m 0700 /run/netwatcher
exec {exe}{config} run
"
    )
}

/// The `finish` script's text: keeps the service down after a bad config (exit status 78).
fn finish_script() -> String {
    format!(
        "#!/bin/sh
# {MARKER}
[ \"$1\" = 78 ] && sv down .
exit 0
"
    )
}

#[cfg(test)]
mod tests {
    use super::super::tests::assert_golden;
    use super::*;

    mod scripts {
        use super::*;

        #[test]
        fn it_matches_the_golden_files() {
            let def = definition(Path::new("/usr/local/bin/netwatcher"), None, &|_| true);
            assert_golden(
                &def.files[0].text,
                include_str!("../../tests/fixtures/service/runit-run"),
                "runit-run",
            );
            assert_golden(
                &def.files[1].text,
                include_str!("../../tests/fixtures/service/runit-finish"),
                "runit-finish",
            );
        }
    }

    mod folders {
        use super::*;

        #[test]
        fn it_uses_the_folders_of_the_distribution() {
            let void = |p: &Path| p == Path::new("/etc/sv") || p == Path::new("/var/service");
            let def = definition(Path::new("/b/n"), None, &void);
            assert_eq!(def.dirs, vec![PathBuf::from("/etc/sv/netwatcher")]);
            assert_eq!(def.links[0].0, PathBuf::from("/var/service/netwatcher"));
            let artix = |p: &Path| p.starts_with("/etc/runit") || p.starts_with("/run/runit");
            let def = definition(Path::new("/b/n"), None, &artix);
            assert_eq!(def.dirs, vec![PathBuf::from("/etc/runit/sv/netwatcher")]);
            assert_eq!(def.links[0].0, PathBuf::from("/run/runit/service/netwatcher"));
        }
    }
}
