//! Per-OS process-control primitives.
//!
//! skope's lifecycle code (kernel cancel, script shutdown escalation,
//! daemon liveness) is written against POSIX signals and process groups.
//! Those have no direct Windows analog, so the primitives are collected
//! here once instead of open-coding the per-OS `unsafe` at every call
//! site.
//!
//! Windows children are spawned with `CREATE_NEW_PROCESS_GROUP` for
//! cooperative Ctrl-Break handling and assigned to a Job Object for
//! reliable forced cleanup of descendants.

use std::path::Path;

/// Windows `CreateProcess` flag: put the child in a new process group so
/// `CTRL_BREAK_EVENT` can target it without also hitting the daemon.
/// Mirrors the unix `Command::process_group(0)` call. Consumed via
/// `std::os::windows::process::CommandExt::creation_flags`.
#[cfg(windows)]
pub const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// Control for an auto-spawned daemon. Unlike [`ProcessTree`], this does
/// not own a Windows Job Object because MCP intentionally detaches daemons
/// across bridge process restarts.
pub struct DaemonProcess {
    pid: u32,
}

impl DaemonProcess {
    pub fn new(pid: u32) -> Self {
        Self { pid }
    }

    pub fn interrupt(&self) -> std::io::Result<()> {
        imp::interrupt_daemon(self.pid)
    }

    pub fn kill(&self) -> std::io::Result<()> {
        imp::kill_daemon(self.pid)
    }
}

/// Atomically replace `destination` with `source` in the same directory.
pub fn replace_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    imp::replace_file(source, destination)
}

#[cfg(unix)]
mod imp {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    pub struct ProcessTree {
        pid: u32,
        armed: AtomicBool,
    }

    impl ProcessTree {
        pub fn spawn(
            cmd: &mut tokio::process::Command,
        ) -> std::io::Result<(tokio::process::Child, Self)> {
            cmd.process_group(0);
            let child = cmd.spawn()?;
            let pid = child
                .id()
                .ok_or_else(|| std::io::Error::other("child has no pid"))?;
            Ok((
                child,
                Self {
                    pid,
                    armed: AtomicBool::new(true),
                },
            ))
        }

        pub fn pid(&self) -> u32 {
            self.pid
        }

        pub fn interrupt(&self) -> std::io::Result<()> {
            if !self.armed.load(Ordering::Acquire) {
                return Ok(());
            }
            signal(self.pid as libc::pid_t, libc::SIGINT, true)
        }

        pub fn terminate(&self) -> std::io::Result<()> {
            if !self.armed.load(Ordering::Acquire) {
                return Ok(());
            }
            signal(self.pid as libc::pid_t, libc::SIGTERM, true)
        }

        pub fn kill(&self) -> std::io::Result<()> {
            if !self.armed.load(Ordering::Acquire) {
                return Ok(());
            }
            signal(self.pid as libc::pid_t, libc::SIGKILL, true)
        }

        pub fn is_alive(&self) -> bool {
            if !self.armed.load(Ordering::Acquire) {
                return false;
            }
            let alive = process_group_alive(self.pid);
            if !alive {
                self.disarm();
            }
            alive
        }

        pub fn disarm(&self) {
            self.armed.store(false, Ordering::Release);
        }
    }

    impl Drop for ProcessTree {
        fn drop(&mut self) {
            if self.armed.load(Ordering::Acquire) {
                let _ = self.kill();
            }
        }
    }

    pub fn replace_file(source: &Path, destination: &Path) -> std::io::Result<()> {
        std::fs::rename(source, destination)
    }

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

    fn process_group_alive(pid: u32) -> bool {
        let rc = unsafe { libc::killpg(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }

    pub fn interrupt_daemon(pid: u32) -> std::io::Result<()> {
        signal(pid as libc::pid_t, libc::SIGINT, false)
    }

    pub fn kill_daemon(pid: u32) -> std::io::Result<()> {
        signal(pid as libc::pid_t, libc::SIGKILL, false)
    }

    /// Best-effort signal delivery to a process (`group == false`) or its
    /// process group (`group == true`). Failure (e.g. `ESRCH` because the
    /// target already exited) is logged at debug, never propagated.
    fn signal(pid: libc::pid_t, sig: libc::c_int, group: bool) -> std::io::Result<()> {
        // SAFETY: kill/killpg are POSIX calls with no side effects beyond
        // signal delivery.
        let rc = unsafe {
            if group {
                libc::killpg(pid, sig)
            } else {
                libc::kill(pid, sig)
            }
        };
        if rc == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        Err(error)
    }
}

#[cfg(windows)]
mod imp {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::os::windows::prelude::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_MORE_DATA, FALSE, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    use windows_sys::Win32::System::Console::{GenerateConsoleCtrlEvent, CTRL_BREAK_EVENT};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAccountingInformation,
        JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation, QueryInformationJobObject,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, OpenThread, ResumeThread, TerminateProcess,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, THREAD_SUSPEND_RESUME,
    };

    /// `GetExitCodeProcess` reports this while the process is still
    /// running (a.k.a. `STILL_ACTIVE` / `STATUS_PENDING`).
    const STILL_ACTIVE: u32 = 259;
    const CREATE_SUSPENDED: u32 = 0x0000_0004;

    pub struct ProcessTree {
        pid: u32,
        job: OwnedHandle,
    }

    impl ProcessTree {
        pub fn spawn(
            cmd: &mut tokio::process::Command,
        ) -> std::io::Result<(tokio::process::Child, Self)> {
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return Err(std::io::Error::last_os_error());
                }
                let job = OwnedHandle::from_raw_handle(job);
                let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let configured = SetInformationJobObject(
                    job.as_raw_handle() as HANDLE,
                    JobObjectExtendedLimitInformation,
                    &limits as *const _ as *const std::ffi::c_void,
                    std::mem::size_of_val(&limits) as u32,
                );
                if configured == FALSE {
                    return Err(std::io::Error::last_os_error());
                }
                cmd.creation_flags(super::CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED);
                let mut child = cmd.spawn()?;
                let pid = child
                    .id()
                    .ok_or_else(|| std::io::Error::other("child has no pid"))?;
                let process = child
                    .raw_handle()
                    .ok_or_else(|| std::io::Error::other("child has no process handle"))?;
                if AssignProcessToJobObject(job.as_raw_handle() as HANDLE, process as HANDLE)
                    == FALSE
                {
                    let error = std::io::Error::last_os_error();
                    let _ = child.start_kill();
                    return Err(error);
                }
                let tree = Self { pid, job };
                if let Err(error) = resume_primary_thread(pid) {
                    let _ = tree.kill();
                    let _ = child.start_kill();
                    return Err(error);
                }
                Ok((child, tree))
            }
        }

        pub fn pid(&self) -> u32 {
            self.pid
        }

        pub fn interrupt(&self) -> std::io::Result<()> {
            let mut candidates = self.process_ids()?;
            if !candidates.contains(&self.pid) {
                candidates.push(self.pid);
            }

            let mut delivered = false;
            let mut last_error = None;
            for pid in candidates {
                match ctrl_break(pid) {
                    Ok(()) => delivered = true,
                    Err(error) => last_error = Some(error),
                }
            }
            if delivered {
                Ok(())
            } else {
                Err(last_error.unwrap_or_else(|| std::io::Error::other("job has no processes")))
            }
        }

        pub fn terminate(&self) -> std::io::Result<()> {
            self.terminate_job()
        }

        pub fn kill(&self) -> std::io::Result<()> {
            self.terminate_job()
        }

        pub fn is_alive(&self) -> bool {
            unsafe {
                let mut accounting: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
                let ok = QueryInformationJobObject(
                    self.job.as_raw_handle() as HANDLE,
                    JobObjectBasicAccountingInformation,
                    &mut accounting as *mut _ as *mut std::ffi::c_void,
                    std::mem::size_of_val(&accounting) as u32,
                    std::ptr::null_mut(),
                );
                ok == FALSE || accounting.ActiveProcesses > 0
            }
        }

        pub fn disarm(&self) {}

        fn terminate_job(&self) -> std::io::Result<()> {
            let rc = unsafe { TerminateJobObject(self.job.as_raw_handle() as HANDLE, 1) };
            if rc == FALSE {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        }

        fn process_ids(&self) -> std::io::Result<Vec<u32>> {
            let mut capacity = 8usize;
            loop {
                // The variable-length ProcessIdList tail requires aligned
                // storage; a usize vector provides that alignment.
                let mut buffer = vec![0usize; capacity + 2];
                let ok = unsafe {
                    QueryInformationJobObject(
                        self.job.as_raw_handle() as HANDLE,
                        JobObjectBasicProcessIdList,
                        buffer.as_mut_ptr() as *mut std::ffi::c_void,
                        std::mem::size_of_val(buffer.as_slice()) as u32,
                        std::ptr::null_mut(),
                    )
                };
                if ok == FALSE {
                    let error = std::io::Error::last_os_error();
                    if error.raw_os_error() == Some(ERROR_MORE_DATA as i32) {
                        capacity *= 2;
                        continue;
                    }
                    return Err(error);
                }

                // SAFETY: QueryInformationJobObject initialized the header
                // and at most `capacity` ids in the aligned buffer above.
                let list = unsafe { &*(buffer.as_ptr() as *const JOBOBJECT_BASIC_PROCESS_ID_LIST) };
                let count = list.NumberOfProcessIdsInList as usize;
                if count > capacity {
                    capacity = count;
                    continue;
                }
                // SAFETY: `count` was written by Windows and is bounded by
                // the process-id capacity supplied to the query.
                let ids = unsafe { std::slice::from_raw_parts(list.ProcessIdList.as_ptr(), count) };
                return Ok(ids.iter().map(|pid| *pid as u32).collect());
            }
        }
    }

    fn resume_primary_thread(pid: u32) -> std::io::Result<()> {
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return Err(std::io::Error::last_os_error());
            }
            let snapshot = OwnedHandle::from_raw_handle(snapshot);
            let mut entry: THREADENTRY32 = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
            let mut found = Thread32First(snapshot.as_raw_handle() as HANDLE, &mut entry) != FALSE;
            while found {
                if entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, FALSE, entry.th32ThreadID);
                    if thread.is_null() {
                        return Err(std::io::Error::last_os_error());
                    }
                    let thread = OwnedHandle::from_raw_handle(thread);
                    if ResumeThread(thread.as_raw_handle() as HANDLE) == u32::MAX {
                        return Err(std::io::Error::last_os_error());
                    }
                    return Ok(());
                }
                found = Thread32Next(snapshot.as_raw_handle() as HANDLE, &mut entry) != FALSE;
            }
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("primary thread for process {pid} not found"),
            ))
        }
    }

    pub fn replace_file(source: &Path, destination: &Path) -> std::io::Result<()> {
        let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
        let destination: Vec<u16> = destination
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        let ok = unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok == FALSE {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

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

    pub fn interrupt_daemon(pid: u32) -> std::io::Result<()> {
        ctrl_break(pid)
    }

    pub fn kill_daemon(pid: u32) -> std::io::Result<()> {
        unsafe {
            let handle = OpenProcess(PROCESS_TERMINATE, FALSE, pid);
            if handle.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let rc = TerminateProcess(handle, 1);
            let result = if rc == FALSE {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            };
            CloseHandle(handle);
            result
        }
    }

    /// Send `CTRL_BREAK_EVENT` to the child's process group (group id ==
    /// pid, because children are spawned with `CREATE_NEW_PROCESS_GROUP`).
    fn ctrl_break(pid: u32) -> std::io::Result<()> {
        // SAFETY: FFI call with no memory operands.
        let rc = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) };
        if rc == FALSE {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

pub use imp::process_alive;
pub use imp::ProcessTree;
