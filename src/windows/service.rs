//! Runs the watcher under the Windows service manager (installing the service is the job of
//! `crate::service::windows`).
//!
//! A stop request only sets the watcher's stop flag. The engine then leaves its loop at the next
//! check, so a card reset under way always finishes and the adapter is never left disabled.

use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{ServiceControlHandlerResult, ServiceStatusHandle, register};
use windows_service::{define_windows_service, service_dispatcher};

use crate::cli;
use crate::service::SERVICE_NAME;

/// What the service manager is told a stop may take: a level 2 reset (10 s off) in which
/// each of the five `netsh` calls, the last one while stopping, runs to its 30 s limit.
const STOP_HINT: Duration = Duration::from_secs(180);

/// Exit code of the service body, handed from its thread back to `dispatch`.
static EXIT: AtomicI32 = AtomicI32::new(0);

// define_windows_service!: generates the C entry point that calls `service_main`.
define_windows_service!(ffi_service_main, service_main);

/// Hands control to the service manager; called by `netwatcher service`. Output: exit code.
/// Blocks until the service has stopped.
pub fn dispatch() -> i32 {
    // service_dispatcher::start: fails at once when not started by the service manager.
    if let Err(e) = service_dispatcher::start(SERVICE_NAME, ffi_service_main) {
        eprintln!("netwatcher: this command is only for the Windows service manager: {}", describe(&e));
        return 1;
    }
    EXIT.load(Ordering::SeqCst)
}

/// The service body, on a thread of the service manager's. Input: start arguments (unused).
fn service_main(_arguments: Vec<OsString>) {
    if let Err(e) = run_service() {
        eprintln!("netwatcher: service: {}", describe(&e));
        EXIT.store(1, Ordering::SeqCst);
    }
}

/// Registers for stop requests, runs the watcher and reports each state to the service manager.
fn run_service() -> windows_service::Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    let handle: Arc<OnceLock<ServiceStatusHandle>> = Arc::new(OnceLock::new());
    let (stop_in_handler, handle_in_handler) = (Arc::clone(&stop), Arc::clone(&handle));
    // register: the closure runs on a service manager thread for every control request.
    let status = register(SERVICE_NAME, move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            // Reported before the flag is set: "stop pending" after the main thread's "stopped"
            // would undo it, and the end of the process would then count as a crash.
            if let Some(status) = handle_in_handler.get() {
                report(status, ServiceState::StopPending, 0);
            }
            stop_in_handler.store(true, Ordering::SeqCst);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    })?;
    handle.get_or_init(|| status);
    status.set_service_status(status_of(ServiceState::Running, 0))?;
    // cli::run_watcher: loads the settings from their default place and watches until `stop`.
    let code = cli::run_watcher(None, stop);
    EXIT.store(code, Ordering::SeqCst);
    status.set_service_status(status_of(ServiceState::Stopped, code))
}

/// Reports a state from the control handler, which has no caller to return an error to.
fn report(status: &ServiceStatusHandle, state: ServiceState, code: i32) {
    if let Err(e) = status.set_service_status(status_of(state, code)) {
        eprintln!("netwatcher: reporting the service state: {}", describe(&e));
    }
}

/// Builds the status record for `state`. Input `code`: the watcher's exit code (0 = success).
fn status_of(state: ServiceState, code: i32) -> ServiceStatus {
    let running = state == ServiceState::Running;
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: if running {
            ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
        } else {
            ServiceControlAccept::empty()
        },
        exit_code: match code {
            0 => ServiceExitCode::NO_ERROR,
            other => ServiceExitCode::ServiceSpecific(other.unsigned_abs()),
        },
        checkpoint: 0,
        wait_hint: if state == ServiceState::StopPending { STOP_HINT } else { Duration::ZERO },
        process_id: None,
    }
}

/// The text of a service error with the system's own reason, which `Display` leaves out.
pub(crate) fn describe(error: &windows_service::Error) -> String {
    match error {
        windows_service::Error::Winapi(io) => io.to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod status {
        use super::*;

        #[test]
        fn it_accepts_stop_only_while_running() {
            let running = status_of(ServiceState::Running, 0);
            assert!(running.controls_accepted.contains(ServiceControlAccept::STOP));
            assert!(status_of(ServiceState::StopPending, 0).controls_accepted.is_empty());
        }

        #[test]
        fn it_passes_the_exit_code_on() {
            let stopped = status_of(ServiceState::Stopped, 78);
            assert_eq!(stopped.exit_code, ServiceExitCode::ServiceSpecific(78));
        }
    }
}
