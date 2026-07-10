//! Per-OS process-control primitives.
//!
//! skope's lifecycle code (kernel cancel, script shutdown escalation,
//! daemon liveness) is written against POSIX signals and process groups.
//! Those have no direct Windows analog, so the primitives are collected
//! here once instead of open-coding the per-OS `unsafe` at every call
//! site.
//!
//! Mapping:
//!
//! | primitive          | unix                     | windows                        |
//! |--------------------|--------------------------|--------------------------------|
//! | `process_alive`    | `kill(pid, 0)` != ESRCH  | `OpenProcess`+`GetExitCode`    |
//! | `interrupt`        | `kill(pid, SIGINT)`      | `CTRL_BREAK_EVENT` → group     |
//! | `kill`             | `kill(pid, SIGKILL)`     | `TerminateProcess`             |
//! | `interrupt_group`  | `killpg(pid, SIGINT)`    | `CTRL_BREAK_EVENT` → group     |
//! | `terminate_group`  | `killpg(pid, SIGTERM)`   | `TerminateProcess`             |
//! | `kill_group`       | `killpg(pid, SIGKILL)`   | `TerminateProcess`             |
//!
//! On Windows children are spawned with `CREATE_NEW_PROCESS_GROUP`, so a
//! child's process-group id equals its pid and `CTRL_BREAK_EVENT` reaches
//! exactly that subtree. Windows has no graceful SIGTERM tier, so
//! `terminate_group` and `kill_group` both forcibly `TerminateProcess`.

/// Windows `CreateProcess` flag: put the child in a new process group so
/// `CTRL_BREAK_EVENT` can target it without also hitting the daemon.
/// Mirrors the unix `Command::process_group(0)` call. Consumed via
/// `std::os::windows::process::CommandExt::creation_flags`.
#[cfg(windows)]
pub const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

#[cfg(unix)]
mod imp {
    /// True unless the process is definitively gone (`ESRCH`). A live
    /// process we lack permission to signal (`EPERM`) still counts as
    /// alive.
    pub fn process_alive(pid: u32) -> bool {
        // SAFETY: kill(pid, 0) is a side-effect-free existence probe.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }

    pub fn interrupt(pid: u32) {
        signal(pid as libc::pid_t, libc::SIGINT, false);
    }

    pub fn kill(pid: u32) {
        signal(pid as libc::pid_t, libc::SIGKILL, false);
    }

    pub fn interrupt_group(pid: u32) {
        signal(pid as libc::pid_t, libc::SIGINT, true);
    }

    pub fn terminate_group(pid: u32) {
        signal(pid as libc::pid_t, libc::SIGTERM, true);
    }

    pub fn kill_group(pid: u32) {
        signal(pid as libc::pid_t, libc::SIGKILL, true);
    }

    /// Best-effort signal delivery to a process (`group == false`) or its
    /// process group (`group == true`). Failure (e.g. `ESRCH` because the
    /// target already exited) is logged at debug, never propagated.
    fn signal(pid: libc::pid_t, sig: libc::c_int, group: bool) {
        // SAFETY: kill/killpg are POSIX calls with no side effects beyond
        // signal delivery.
        let rc = unsafe {
            if group {
                libc::killpg(pid, sig)
            } else {
                libc::kill(pid, sig)
            }
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            tracing::debug!(pid, sig, group, error = %err, "signal delivery failed");
        }
    }
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::{CloseHandle, FALSE};
    use windows_sys::Win32::System::Console::{GenerateConsoleCtrlEvent, CTRL_BREAK_EVENT};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_TERMINATE,
    };

    /// `GetExitCodeProcess` reports this while the process is still
    /// running (a.k.a. `STILL_ACTIVE` / `STATUS_PENDING`).
    const STILL_ACTIVE: u32 = 259;

    pub fn process_alive(pid: u32) -> bool {
        // SAFETY: OpenProcess with a read-only access mask; the returned
        // handle is closed below. A null handle means the process is gone
        // (or inaccessible — treated as gone, matching the unix probe's
        // practical behavior for our own children).
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
            if handle.is_null() {
                return false;
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &mut code);
            CloseHandle(handle);
            ok != FALSE && code == STILL_ACTIVE
        }
    }

    pub fn interrupt(pid: u32) {
        ctrl_break(pid);
    }

    pub fn kill(pid: u32) {
        terminate(pid);
    }

    pub fn interrupt_group(pid: u32) {
        ctrl_break(pid);
    }

    pub fn terminate_group(pid: u32) {
        terminate(pid);
    }

    pub fn kill_group(pid: u32) {
        terminate(pid);
    }

    /// Send `CTRL_BREAK_EVENT` to the child's process group (group id ==
    /// pid, because children are spawned with `CREATE_NEW_PROCESS_GROUP`).
    fn ctrl_break(pid: u32) {
        // SAFETY: FFI call with no memory operands.
        let rc = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) };
        if rc == FALSE {
            let err = std::io::Error::last_os_error();
            tracing::debug!(pid, error = %err, "GenerateConsoleCtrlEvent failed");
        }
    }

    /// Forcibly terminate the process. Windows has no graceful mid-tier
    /// analog to SIGTERM.
    fn terminate(pid: u32) {
        // SAFETY: OpenProcess with terminate rights; handle closed after
        // use. Best-effort — a gone process yields a null handle.
        unsafe {
            let handle = OpenProcess(PROCESS_TERMINATE, FALSE, pid);
            if handle.is_null() {
                return;
            }
            let rc = TerminateProcess(handle, 1);
            if rc == FALSE {
                let err = std::io::Error::last_os_error();
                tracing::debug!(pid, error = %err, "TerminateProcess failed");
            }
            CloseHandle(handle);
        }
    }
}

pub use imp::{interrupt, interrupt_group, kill, kill_group, process_alive, terminate_group};
