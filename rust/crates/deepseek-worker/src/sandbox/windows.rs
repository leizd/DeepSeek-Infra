//! Windows OS-level sandbox backend:
//! - Win32 Job Object (`KILL_ON_JOB_CLOSE | ACTIVE_PROCESS | JOB_MEMORY | PROCESS_MEMORY`)
//! - Atomic `CREATE_SUSPENDED` assignment prior to resuming the initial thread
//! - Restricted Token (`CreateRestrictedToken` with `DISABLE_MAX_PRIVILEGE`) capability probe
//! - Hard `TerminateJobObject` process-tree cleanup with zero lingering descendants
//!
//! Uses direct Win32 kernel32/advapi32 FFI so `Cargo.lock` stays pinned with zero new crates.

#![cfg(target_os = "windows")]

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::io;
use std::os::windows::process::CommandExt;
use std::path::Path;

use deepseek_policy::sandbox_policy::{
    SandboxBackendCapability, SandboxBackendKind, ValidatedSandboxSpec,
};
use tokio::process::Command;

const CREATE_SUSPENDED: u32 = 0x0000_0004;
const PROCESS_SET_QUOTA: u32 = 0x0100;
const PROCESS_TERMINATE: u32 = 0x0001;
const THREAD_SUSPEND_RESUME: u32 = 0x0002;
const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
const TOKEN_DUPLICATE: u32 = 0x0002;
const TOKEN_QUERY: u32 = 0x0008;
const DISABLE_MAX_PRIVILEGE: u32 = 0x0001;

const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
const JOB_OBJECT_LIMIT_ACTIVE_PROCESS: u32 = 0x0000_0008;
const JOB_OBJECT_LIMIT_PROCESS_MEMORY: u32 = 0x0000_0100;
const JOB_OBJECT_LIMIT_JOB_MEMORY: u32 = 0x0000_0200;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

type Handle = *mut c_void;
const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;

#[repr(C)]
#[derive(Default)]
struct IoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[repr(C)]
#[derive(Default)]
struct JobObjectBasicLimitInformation {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[repr(C)]
#[derive(Default)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[repr(C)]
struct ThreadEntry32 {
    dw_size: u32,
    cnt_usage: u32,
    th32_thread_id: u32,
    th32_owner_process_id: u32,
    tp_base_pri: i32,
    tp_delta_pri: i32,
    dw_flags: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateJobObjectW(security_attrs: *mut c_void, name: *const u16) -> Handle;
    fn SetInformationJobObject(
        job: Handle,
        info_class: u32,
        info: *const c_void,
        info_len: u32,
    ) -> i32;
    fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
    fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
    fn CloseHandle(handle: Handle) -> i32;
    fn OpenProcess(desired_access: u32, inherit_handle: i32, pid: u32) -> Handle;
    fn GetCurrentProcess() -> Handle;
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
    fn Thread32First(snapshot: Handle, entry: *mut ThreadEntry32) -> i32;
    fn Thread32Next(snapshot: Handle, entry: *mut ThreadEntry32) -> i32;
    fn OpenThread(desired_access: u32, inherit_handle: i32, tid: u32) -> Handle;
    fn ResumeThread(thread: Handle) -> u32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process: Handle, desired_access: u32, token: *mut Handle) -> i32;
    fn CreateRestrictedToken(
        existing_token: Handle,
        flags: u32,
        disable_sid_count: u32,
        sids_to_disable: *const c_void,
        delete_privilege_count: u32,
        privileges_to_delete: *const c_void,
        restricted_sid_count: u32,
        sids_to_restrict: *const c_void,
        new_token: *mut Handle,
    ) -> i32;
}

/// Owned Windows Job Object guard that kills the entire child process tree on drop.
pub struct WindowsJobGuard {
    handle: usize,
}

impl WindowsJobGuard {
    pub fn create(memory_bytes: u64, pids_limit: u32) -> io::Result<Self> {
        // SAFETY: CreateJobObjectW returns a valid handle or null on error.
        let handle = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut info = JobObjectExtendedLimitInformation::default();
        let mut flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if pids_limit > 0 {
            flags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
            info.basic_limit_information.active_process_limit = pids_limit;
        }
        if memory_bytes > 0 {
            let clamped = (memory_bytes as usize).max(64 * 1024 * 1024);
            flags |= JOB_OBJECT_LIMIT_JOB_MEMORY | JOB_OBJECT_LIMIT_PROCESS_MEMORY;
            info.job_memory_limit = clamped;
            info.process_memory_limit = clamped;
        }
        info.basic_limit_information.limit_flags = flags;

        // SAFETY: info is a properly initialized JobObjectExtendedLimitInformation struct.
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&info as *const JobObjectExtendedLimitInformation).cast(),
                std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            )
        };
        if ok == 0 {
            let err = io::Error::last_os_error();
            unsafe { CloseHandle(handle) };
            return Err(err);
        }
        Ok(Self {
            handle: handle as usize,
        })
    }

    pub fn assign_and_resume(&self, pid: u32) -> io::Result<()> {
        // SAFETY: OpenProcess/AssignProcessToJobObject operate on the suspended child PID.
        let proc_handle = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
        if proc_handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let assigned = unsafe { AssignProcessToJobObject(self.handle as Handle, proc_handle) };
        let assign_err = io::Error::last_os_error();
        unsafe { CloseHandle(proc_handle) };
        if assigned == 0 {
            return Err(assign_err);
        }
        resume_initial_thread(pid)
    }

    pub fn terminate(&self) {
        if self.handle != 0 {
            // SAFETY: TerminateJobObject terminates every process in the job atomically.
            unsafe {
                let _ = TerminateJobObject(self.handle as Handle, 1);
            }
        }
    }
}

impl Drop for WindowsJobGuard {
    fn drop(&mut self) {
        if self.handle != 0 {
            // SAFETY: Closing a KILL_ON_JOB_CLOSE job handle cleans up any remaining children.
            unsafe {
                let _ = TerminateJobObject(self.handle as Handle, 1);
                let _ = CloseHandle(self.handle as Handle);
            }
            self.handle = 0;
        }
    }
}

fn resume_initial_thread(pid: u32) -> io::Result<()> {
    // SAFETY: Toolhelp32 snapshot enumerates the suspended process's initial thread.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
        return Err(io::Error::last_os_error());
    }
    let mut entry = ThreadEntry32 {
        dw_size: std::mem::size_of::<ThreadEntry32>() as u32,
        cnt_usage: 0,
        th32_thread_id: 0,
        th32_owner_process_id: 0,
        tp_base_pri: 0,
        tp_delta_pri: 0,
        dw_flags: 0,
    };
    let mut found = false;
    let mut ok = unsafe { Thread32First(snapshot, &mut entry) };
    while ok != 0 {
        if entry.th32_owner_process_id == pid {
            let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32_thread_id) };
            if !thread.is_null() {
                let prev = unsafe { ResumeThread(thread) };
                unsafe { CloseHandle(thread) };
                if prev != u32::MAX {
                    found = true;
                    break;
                }
            }
        }
        ok = unsafe { Thread32Next(snapshot, &mut entry) };
    }
    unsafe { CloseHandle(snapshot) };
    if !found {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "initial thread for suspended sandbox child not found",
        ));
    }
    Ok(())
}

/// Probes whether the Windows kernel allows creating a Job Object and Restricted Token.
pub fn probe_windows_capabilities() -> Vec<SandboxBackendCapability> {
    let job_ok = WindowsJobGuard::create(128 * 1024 * 1024, 16).is_ok();
    let restricted_token_ok = probe_restricted_token();
    let detail = format!(
        "JobObject={} (KILL_ON_JOB_CLOSE, ACTIVE_PROCESS, JOB_MEMORY), RestrictedToken(DISABLE_MAX_PRIVILEGE)={}",
        job_ok, restricted_token_ok
    );
    vec![SandboxBackendCapability {
        kind: SandboxBackendKind::WindowsJobRestricted,
        available: job_ok,
        filesystem_isolated: false,
        network_isolated: false,
        process_tree_isolated: job_ok,
        detail,
    }]
}

fn probe_restricted_token() -> bool {
    let mut token: Handle = std::ptr::null_mut();
    // SAFETY: Queries current process token and verifies CreateRestrictedToken works.
    let opened = unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY,
            &mut token,
        )
    };
    if opened == 0 || token.is_null() {
        return false;
    }
    let mut restricted: Handle = std::ptr::null_mut();
    let created = unsafe {
        CreateRestrictedToken(
            token,
            DISABLE_MAX_PRIVILEGE,
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            &mut restricted,
        )
    };
    unsafe {
        if !restricted.is_null() {
            let _ = CloseHandle(restricted);
        }
        let _ = CloseHandle(token);
    }
    created != 0
}

pub fn build_windows_suspended_command(
    program: &str,
    args: &[String],
    spec: &ValidatedSandboxSpec,
    env_map: &BTreeMap<String, String>,
    run_tmp: &Path,
) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(&spec.canonical_working_dir)
        .env_clear()
        .envs(env_map)
        .env("TMP", run_tmp)
        .env("TEMP", run_tmp)
        .env("USERPROFILE", &spec.canonical_workspace)
        .creation_flags(CREATE_SUSPENDED);
    cmd
}
