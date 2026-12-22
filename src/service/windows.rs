//! Installs and removes the Windows service, copies the program to a safe place, and locks the data folder it trusts.
//!
//! The service runs as LocalSystem and reads its settings, which may name commands to run, from
//! `%ProgramData%\netwatcher`. Ordinary users may create folders in `%ProgramData%`, so the
//! folder is limited to SYSTEM and Administrators before the service first starts, and a config
//! file that an ordinary user put there earlier is refused. For the same reason the service runs a
//! copy of the program in `%ProgramFiles%`, which ordinary users cannot change, and never the file
//! in a download folder.

use std::ffi::OsString;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::Win32::Security::{
    GetFileSecurityW, GetSecurityDescriptorOwner, IsWellKnownSid, OWNER_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows::core::{BOOL, PCWSTR};
use windows_service::service::{
    Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceErrorControl, ServiceFailureActions,
    ServiceFailureResetPeriod, ServiceInfo, ServiceStartType, ServiceState, ServiceType,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

use super::SERVICE_NAME;
use crate::command;
use crate::config::default_paths;
use crate::windows::service::describe;

/// SYSTEM by its language-independent id.
const SID_SYSTEM: &str = "*S-1-5-18";
/// The Administrators group by its language-independent id.
const SID_ADMINS: &str = "*S-1-5-32-544";
/// Win32 `ERROR_SERVICE_DOES_NOT_EXIST`.
const NO_SUCH_SERVICE: i32 = 1060;
/// How long a stop may take (the service finishes a card reset first).
const STOP_LIMIT: Duration = Duration::from_secs(180);
/// How long the old program file may stay locked after its service has stopped.
const COPY_LIMIT: Duration = Duration::from_secs(15);
/// Time limit of one `icacls` call.
const ICACLS_LIMIT: Duration = Duration::from_secs(60);

/// Copies the program `source`, then registers and starts the service. Output: what was done.
///
/// An existing service is stopped and updated. Needs administrator rights.
pub fn install(source: &Path) -> Result<String, String> {
    let manager = connect(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?;
    let folder = data_folder()?;
    lock_folder(&folder)?;
    let access = ServiceAccess::QUERY_STATUS
        | ServiceAccess::CHANGE_CONFIG
        | ServiceAccess::START
        | ServiceAccess::STOP;
    let exe = installed_program();
    let info = service_info(&exe);
    let service = match open_existing(&manager, access)? {
        Some(service) => {
            stop_and_wait(&service)?;
            copy_program(source, &exe)?;
            service.change_config(&info).map_err(failed("updating the service"))?;
            service
        }
        None => {
            copy_program(source, &exe)?;
            manager.create_service(&info, access).map_err(failed("creating the service"))?
        }
    };
    service
        .set_description("Keeps this computer on the Wi-Fi access point that works, and repairs the Wi-Fi.")
        .map_err(failed("describing the service"))?;
    service.update_failure_actions(restart_after_crash()).map_err(failed("setting restarts"))?;
    service.start::<OsString>(&[]).map_err(failed("starting the service"))?;
    Ok(format!(
        "service {SERVICE_NAME} installed and started from {}; {} limited to SYSTEM and Administrators",
        exe.display(),
        folder.display()
    ))
}

/// Stops and removes the service. Output: what was done.
pub fn uninstall() -> Result<String, String> {
    let manager = connect(ServiceManagerAccess::CONNECT)?;
    let access = ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE;
    let Some(service) = open_existing(&manager, access)? else {
        return Ok(format!("service {SERVICE_NAME} was not installed"));
    };
    stop_and_wait(&service)?;
    service.delete().map_err(failed("removing the service"))?;
    let exe = installed_program();
    if remove_program(&exe) {
        return Ok(format!("service {SERVICE_NAME} stopped and removed"));
    }
    Ok(format!("service {SERVICE_NAME} stopped and removed; delete {} yourself", exe.display()))
}

/// Where the installed program lives.
fn installed_program() -> PathBuf {
    let base = std::env::var_os("ProgramFiles").unwrap_or_else(|| "C:\\Program Files".into());
    PathBuf::from(base).join(SERVICE_NAME).join(format!("{SERVICE_NAME}.exe"))
}

/// Copies the program into place, unless it already runs from there. A program that just stopped
/// can stay locked for a moment, so a refused copy is tried again.
fn copy_program(source: &Path, target: &Path) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("copying the program to {}: {e}", target.display());
    if target.canonicalize().is_ok_and(|t| source.canonicalize().is_ok_and(|s| s == t)) {
        return Ok(());
    }
    if let Some(folder) = target.parent() {
        std::fs::create_dir_all(folder).map_err(failed)?;
    }
    let started = Instant::now();
    loop {
        match std::fs::copy(source, target) {
            Ok(_) => return Ok(()),
            Err(e) if started.elapsed() >= COPY_LIMIT => return Err(failed(e)),
            Err(_) => std::thread::sleep(Duration::from_millis(500)),
        }
    }
}

/// Deletes the installed program and its folder, once the stopped service has let go of it.
/// Output: false when it is still there, as when `uninstall` itself runs from it.
fn remove_program(exe: &Path) -> bool {
    let running = std::env::current_exe().and_then(|p| p.canonicalize()).ok();
    if running.is_some() && running == exe.canonicalize().ok() {
        return false;
    }
    let started = Instant::now();
    while exe.exists() && std::fs::remove_file(exe).is_err() && started.elapsed() < COPY_LIMIT {
        std::thread::sleep(Duration::from_millis(500));
    }
    // remove_dir: only succeeds on an empty folder, so other files are safe.
    let _ = exe.parent().map(std::fs::remove_dir);
    !exe.exists()
}

/// Makes an error adapter that says which step failed.
fn failed(step: &'static str) -> impl Fn(windows_service::Error) -> String {
    // describe: the system's text for a service error.
    move |e| format!("{step}: {}", describe(&e))
}

/// Connects to the local service manager. Input: the rights needed.
fn connect(access: ServiceManagerAccess) -> Result<ServiceManager, String> {
    ServiceManager::local_computer(None::<&str>, access)
        .map_err(|e| format!("the service manager refused (run this as administrator): {}", describe(&e)))
}

/// Opens the service. Output: `None` when it is not installed.
fn open_existing(manager: &ServiceManager, access: ServiceAccess) -> Result<Option<Service>, String> {
    match manager.open_service(SERVICE_NAME, access) {
        Ok(service) => Ok(Some(service)),
        Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(NO_SUCH_SERVICE) => Ok(None),
        Err(e) => Err(failed("opening the service")(e)),
    }
}

/// Stops the service when it runs, and waits until it has stopped.
fn stop_and_wait(service: &Service) -> Result<(), String> {
    let state = || service.query_status().map(|s| s.current_state).map_err(failed("asking for its state"));
    if state()? == ServiceState::Stopped {
        return Ok(());
    }
    if state()? != ServiceState::StopPending {
        service.stop().map_err(failed("stopping the service"))?;
    }
    let started = Instant::now();
    while started.elapsed() < STOP_LIMIT {
        if state()? == ServiceState::Stopped {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(format!("the service did not stop within {} s", STOP_LIMIT.as_secs()))
}

/// The service definition: started at boot, as LocalSystem, running `exe service`.
fn service_info(exe: &Path) -> ServiceInfo {
    ServiceInfo {
        name: SERVICE_NAME.into(),
        display_name: SERVICE_NAME.into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe.to_path_buf(),
        launch_arguments: vec!["service".into()],
        // Not on WlanSvc: the watcher waits for it, and must not be stopped along with it.
        dependencies: Vec::new(),
        account_name: None,
        account_password: None,
    }
}

/// Restarts after a crash. An orderly stop with an error code, such as a bad setting, does not
/// count as a crash, so it cannot loop.
fn restart_after_crash() -> ServiceFailureActions {
    let restart = |seconds| ServiceAction {
        action_type: ServiceActionType::Restart,
        delay: Duration::from_secs(seconds),
    };
    ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(86400)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![restart(5), restart(30), restart(60)]),
    }
}

/// The folder of the config, log and state files.
fn data_folder() -> Result<PathBuf, String> {
    // default_paths: this OS's file places; the config file sits directly in the folder.
    let config = default_paths().0;
    config.parent().map(Path::to_path_buf).ok_or_else(|| "no data folder".to_string())
}

/// Creates `folder` and limits it and its contents to SYSTEM and Administrators.
///
/// The folder itself comes first, so that nothing can be added while its contents are checked.
fn lock_folder(folder: &Path) -> Result<(), String> {
    let shown = folder.display();
    std::fs::create_dir_all(folder).map_err(|e| format!("creating {shown}: {e}"))?;
    let meta = std::fs::symlink_metadata(folder).map_err(|e| format!("reading {shown}: {e}"))?;
    // A link or junction would send the service, and the permissions below, somewhere else.
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!("{shown} is a link, not a folder: remove it and install again"));
    }
    icacls(folder, &["/setowner", SID_ADMINS, "/L"])?;
    icacls(folder, &["/reset", "/L"])?;
    let (system, admins) = (format!("{SID_SYSTEM}:(OI)(CI)F"), format!("{SID_ADMINS}:(OI)(CI)F"));
    icacls(folder, &["/inheritance:r", "/grant:r", &system, &admins])?;

    let config = default_config_in(folder);
    if config.exists() && !owned_by_admins(&config)? {
        return Err(format!(
            "{} was created by an ordinary user: check it, delete it and create it again as administrator",
            config.display()
        ));
    }
    let entries = std::fs::read_dir(folder).map_err(|e| format!("reading {shown}: {e}"))?;
    for entry in entries {
        let path = entry.map_err(|e| format!("reading {shown}: {e}"))?.path();
        // A link planted earlier would let the service write its files somewhere else.
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(format!("{} is a link: remove it and install again", path.display()));
        }
        icacls(&path, &["/setowner", SID_ADMINS, "/T", "/L"])?;
        icacls(&path, &["/reset", "/T", "/L"])?;
    }
    Ok(())
}

/// The config file's place inside `folder`.
fn default_config_in(folder: &Path) -> PathBuf {
    folder.join(default_paths().0.file_name().unwrap_or_default())
}

/// Runs `icacls` on `path`. Input: its options. Output: an error with its text when it failed.
fn icacls(path: &Path, options: &[&str]) -> Result<(), String> {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    let argv = [format!("{root}\\System32\\icacls.exe"), path.to_string_lossy().into_owned()];
    // command::run: runs the program without a shell; `ok` means exit code 0 in time.
    let out = command::run(&argv, options, ICACLS_LIMIT);
    if out.ok {
        return Ok(());
    }
    Err(format!("limiting access to {}: {}", path.display(), out.text()))
}

/// True when a file's owner is SYSTEM or the Administrators group.
fn owned_by_admins(path: &Path) -> Result<bool, String> {
    let error = |e: String| format!("reading the owner of {}: {e}", path.display());
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let name = PCWSTR(wide.as_ptr());
    let mut size = 0u32;
    // SAFETY: with no buffer the call only stores the size it needs, and reports failure.
    let _ = unsafe { GetFileSecurityW(name, OWNER_SECURITY_INFORMATION.0, None, 0, &mut size) };
    if size == 0 {
        return Err(error(std::io::Error::last_os_error().to_string()));
    }
    // u64 items keep the descriptor aligned.
    let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
    let descriptor = PSECURITY_DESCRIPTOR(buffer.as_mut_ptr().cast());
    // SAFETY: the buffer has at least `size` bytes and `name` is NUL-terminated.
    let read =
        unsafe { GetFileSecurityW(name, OWNER_SECURITY_INFORMATION.0, Some(descriptor), size, &mut size) };
    if !read.as_bool() {
        return Err(error(std::io::Error::last_os_error().to_string()));
    }
    let (mut owner, mut defaulted) = (PSID::default(), BOOL::default());
    // SAFETY: the descriptor was just filled in; the owner pointer stays inside `buffer`.
    unsafe { GetSecurityDescriptorOwner(descriptor, &mut owner, &mut defaulted) }
        .map_err(|e| error(e.to_string()))?;
    if owner.is_invalid() {
        return Ok(false);
    }
    let kinds = [WinBuiltinAdministratorsSid, WinLocalSystemSid];
    // SAFETY: `owner` points to a valid id inside `buffer`, which is still alive.
    Ok(kinds.iter().any(|kind| unsafe { IsWellKnownSid(owner, *kind) }.as_bool()))
}

#[cfg(test)]
mod tests {
    use super::*;

    mod definition {
        use super::*;

        #[test]
        fn it_runs_the_service_command_at_boot() {
            let info = service_info(Path::new("C:\\x\\netwatcher.exe"));
            assert_eq!(info.launch_arguments, vec![OsString::from("service")]);
            assert_eq!(info.start_type, ServiceStartType::AutoStart);
            assert!(info.account_name.is_none());
        }
    }

    mod program {
        use super::*;

        #[test]
        fn it_is_copied_and_removed_again() {
            let dir = tempfile::tempdir().unwrap();
            let (source, target) = (dir.path().join("a.exe"), dir.path().join("sub").join("b.exe"));
            std::fs::write(&source, "x").unwrap();
            copy_program(&source, &target).unwrap();
            copy_program(&target, &target).unwrap();
            assert_eq!(std::fs::read(&target).unwrap(), b"x");
            assert!(remove_program(&target));
            assert!(!target.parent().unwrap().exists());
        }
    }

    mod ownership {
        use super::*;

        #[test]
        fn it_reads_the_owner_of_a_file() {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("f");
            std::fs::write(&file, "x").unwrap();
            assert!(owned_by_admins(&file).is_ok());
            assert!(owned_by_admins(&dir.path().join("missing")).is_err());
        }
    }
}
