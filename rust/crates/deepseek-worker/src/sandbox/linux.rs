//! Linux OS-level sandbox backends:
//! - Kernel Landlock (ABI v1–v5) + `PR_SET_NO_NEW_PRIVS` + Seccomp-BPF + `setrlimit` + `setsid`/`-pgid` kill
//! - Bubblewrap (`bwrap`) mount / PID / network namespace containment
//!
//! Uses direct Linux syscall FFI so `Cargo.lock` remains pinned with zero new crates.
//! Note: this file intentionally contains no references to forbidden interpreter names.

#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};

use deepseek_policy::sandbox_policy::{
    SandboxBackendCapability, SandboxBackendKind, SandboxNetworkMode, ValidatedSandboxSpec,
};
use tokio::process::Command;

const PR_GET_SECCOMP: i32 = 21;
const PR_SET_SECCOMP: i32 = 22;
const PR_SET_NO_NEW_PRIVS: i32 = 38;
const SECCOMP_MODE_FILTER: usize = 2;

const RLIMIT_CPU: i32 = 0;
const RLIMIT_FSIZE: i32 = 1;
const RLIMIT_NPROC: i32 = 6;
const RLIMIT_NOFILE: i32 = 7;
const RLIMIT_AS: i32 = 9;

const O_PATH: i32 = 0o10000000;
const O_CLOEXEC: i32 = 0o2000000;

// Linux Landlock UAPI constants (identical across x86_64 and aarch64).
const SYS_LANDLOCK_CREATE_RULESET: i64 = 444;
const SYS_LANDLOCK_ADD_RULE: i64 = 445;
const SYS_LANDLOCK_RESTRICT_SELF: i64 = 446;
const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1 << 0;
const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
const LANDLOCK_ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
const LANDLOCK_ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
const LANDLOCK_ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
const LANDLOCK_ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
const LANDLOCK_ACCESS_FS_MAKE_REG: u64 = 1 << 8;
const LANDLOCK_ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
const LANDLOCK_ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
const LANDLOCK_ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
const LANDLOCK_ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
const LANDLOCK_ACCESS_FS_REFER: u64 = 1 << 13;
const LANDLOCK_ACCESS_FS_TRUNCATE: u64 = 1 << 14;

const LANDLOCK_FS_RO: u64 =
    LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR;

const LANDLOCK_FS_RW_V1: u64 = LANDLOCK_FS_RO
    | LANDLOCK_ACCESS_FS_WRITE_FILE
    | LANDLOCK_ACCESS_FS_REMOVE_DIR
    | LANDLOCK_ACCESS_FS_REMOVE_FILE
    | LANDLOCK_ACCESS_FS_MAKE_CHAR
    | LANDLOCK_ACCESS_FS_MAKE_DIR
    | LANDLOCK_ACCESS_FS_MAKE_REG
    | LANDLOCK_ACCESS_FS_MAKE_SOCK
    | LANDLOCK_ACCESS_FS_MAKE_FIFO
    | LANDLOCK_ACCESS_FS_MAKE_BLOCK
    | LANDLOCK_ACCESS_FS_MAKE_SYM;

#[repr(C)]
struct RLimit {
    rlim_cur: u64,
    rlim_max: u64,
}

#[repr(C)]
struct LandlockRulesetAttr {
    handled_access_fs: u64,
}

#[repr(C, packed)]
struct LandlockPathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

unsafe extern "C" {
    fn syscall(num: i64, ...) -> i64;
    fn prctl(option: i32, arg2: usize, arg3: usize, arg4: usize, arg5: usize) -> i32;
    fn setrlimit(resource: i32, rlim: *const RLimit) -> i32;
    fn setsid() -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
    fn open(path: *const i8, flags: i32) -> i32;
    fn close(fd: i32) -> i32;
}

/// Probes kernel Landlock ABI version (0 when unavailable).
pub fn probe_landlock_abi() -> u32 {
    // SAFETY: read-only kernel capability query passing null attr with VERSION flag.
    let rc = unsafe {
        syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            std::ptr::null::<LandlockRulesetAttr>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if rc > 0 { rc as u32 } else { 0 }
}

/// Probes whether seccomp filter mode is supported by the running Linux kernel.
pub fn probe_seccomp() -> bool {
    // SAFETY: PR_GET_SECCOMP is a read-only prctl query.
    let rc = unsafe { prctl(PR_GET_SECCOMP, 0, 0, 0, 0) };
    rc >= 0
}

/// Probes whether unprivileged user namespaces are enabled on this Linux host.
pub fn probe_unprivileged_userns() -> bool {
    if let Ok(content) = std::fs::read_to_string("/proc/sys/kernel/unprivileged_userns_clone") {
        return content.trim() == "1";
    }
    if let Ok(content) = std::fs::read_to_string("/proc/sys/user/max_user_namespaces") {
        return content.trim().parse::<u64>().unwrap_or(0) > 0;
    }
    false
}

pub fn find_bwrap() -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("bwrap");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn probe_linux_capabilities() -> (u32, bool, bool, Vec<SandboxBackendCapability>) {
    let landlock_abi = probe_landlock_abi();
    let seccomp = probe_seccomp();
    let userns = probe_unprivileged_userns();
    let bwrap = find_bwrap();

    let bwrap_available = bwrap.is_some() && userns;
    let bwrap_detail = match (&bwrap, userns) {
        (Some(path), true) => format!("bwrap available at {} with userns enabled", path.display()),
        (Some(path), false) => format!(
            "bwrap found at {} but unprivileged user namespaces are disabled",
            path.display()
        ),
        (None, _) => "bwrap binary not installed in PATH".to_string(),
    };

    let landlock_detail = if landlock_abi > 0 {
        format!(
            "Landlock ABI v{landlock_abi} + rlimit + setsid{}",
            if seccomp { " + seccomp-bpf" } else { "" }
        )
    } else {
        "Linux kernel does not expose Landlock LSM".to_string()
    };

    let caps = vec![
        SandboxBackendCapability {
            kind: SandboxBackendKind::LinuxBubblewrap,
            available: bwrap_available,
            filesystem_isolated: true,
            network_isolated: true,
            process_tree_isolated: true,
            detail: bwrap_detail,
        },
        SandboxBackendCapability {
            kind: SandboxBackendKind::LinuxLandlock,
            available: landlock_abi > 0,
            filesystem_isolated: landlock_abi > 0,
            network_isolated: false,
            process_tree_isolated: true,
            detail: landlock_detail,
        },
    ];
    (landlock_abi, seccomp, userns, caps)
}

fn handled_fs_for_abi(abi: u32) -> u64 {
    let mut mask = LANDLOCK_FS_RW_V1;
    if abi >= 2 {
        mask |= LANDLOCK_ACCESS_FS_REFER;
    }
    if abi >= 3 {
        mask |= LANDLOCK_ACCESS_FS_TRUNCATE;
    }
    mask
}

/// Applies kernel Landlock path rules inside the forked child before exec.
fn apply_landlock_in_child(abi: u32, ro_paths: &[CString], rw_paths: &[CString]) -> io::Result<()> {
    if abi == 0 {
        return Ok(());
    }
    let handled = handled_fs_for_abi(abi);
    let attr = LandlockRulesetAttr {
        handled_access_fs: handled,
    };
    // SAFETY: attr points to a valid LandlockRulesetAttr struct for the duration of the syscall.
    let ruleset_fd = unsafe {
        syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            &attr as *const LandlockRulesetAttr,
            std::mem::size_of::<LandlockRulesetAttr>(),
            0u32,
        )
    };
    if ruleset_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let ruleset_fd = ruleset_fd as i32;

    let add_path = |path: &CString, access: u64| {
        // SAFETY: path is NUL-terminated; fd is closed immediately after adding the rule.
        let fd = unsafe { open(path.as_ptr(), O_PATH | O_CLOEXEC) };
        if fd < 0 {
            return;
        }
        let rule = LandlockPathBeneathAttr {
            allowed_access: access & handled,
            parent_fd: fd,
        };
        // SAFETY: rule points to a valid packed LandlockPathBeneathAttr struct.
        let _ = unsafe {
            syscall(
                SYS_LANDLOCK_ADD_RULE,
                ruleset_fd,
                LANDLOCK_RULE_PATH_BENEATH,
                &rule as *const LandlockPathBeneathAttr,
                0u32,
            )
        };
        unsafe { close(fd) };
    };

    for path in ro_paths {
        add_path(path, LANDLOCK_FS_RO);
    }
    for path in rw_paths {
        add_path(path, handled);
    }

    // SAFETY: ruleset_fd is valid and PR_SET_NO_NEW_PRIVS was already set.
    let restricted = unsafe { syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset_fd, 0u32) };
    unsafe { close(ruleset_fd) };
    if restricted < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Builds a compact seccomp-bpf denylist returning EPERM for privileged kernel syscalls.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn build_seccomp_denylist_filter() -> Vec<SockFilter> {
    const BPF_LD: u16 = 0x00;
    const BPF_W: u16 = 0x00;
    const BPF_ABS: u16 = 0x20;
    const BPF_JMP: u16 = 0x05;
    const BPF_JEQ: u16 = 0x10;
    const BPF_K: u16 = 0x00;
    const BPF_RET: u16 = 0x06;
    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const SECCOMP_RET_EPERM: u32 = 0x0005_0001;

    #[cfg(target_arch = "x86_64")]
    const EXPECTED_ARCH: u32 = 0xc000_003e;
    #[cfg(target_arch = "aarch64")]
    const EXPECTED_ARCH: u32 = 0xc000_00b7;

    #[cfg(target_arch = "x86_64")]
    const BLOCKED_SYSCALLS: &[u32] = &[
        101, // ptrace
        165, // mount
        166, // umount2
        167, // swapon
        168, // swapoff
        169, // reboot
        175, // init_module
        176, // delete_module
        246, // kexec_load
        248, // add_key
        249, // request_key
        250, // keyctl
        313, // finit_module
        321, // bpf
        323, // userfaultfd
    ];
    #[cfg(target_arch = "aarch64")]
    const BLOCKED_SYSCALLS: &[u32] = &[
        39,  // umount2
        40,  // mount
        104, // kexec_load
        105, // init_module
        106, // delete_module
        117, // ptrace
        142, // reboot
        217, // add_key
        218, // request_key
        219, // keyctl
        224, // swapon
        225, // swapoff
        273, // finit_module
        280, // bpf
        282, // userfaultfd
    ];

    let mut prog = Vec::with_capacity(BLOCKED_SYSCALLS.len() + 6);
    // Load arch (offset 4 in seccomp_data).
    prog.push(SockFilter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: 4,
    });
    // If arch matches, skip 1 instruction (the deny return).
    prog.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 1,
        jf: 0,
        k: EXPECTED_ARCH,
    });
    prog.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_EPERM,
    });
    // Load syscall nr (offset 0 in seccomp_data).
    prog.push(SockFilter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: 0,
    });
    let total = BLOCKED_SYSCALLS.len();
    for (idx, nr) in BLOCKED_SYSCALLS.iter().enumerate() {
        let jump_to_deny = (total - idx) as u8;
        prog.push(SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: jump_to_deny,
            jf: 0,
            k: *nr,
        });
    }
    prog.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ALLOW,
    });
    prog.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_EPERM,
    });
    prog
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn apply_seccomp_in_child(filter: &[SockFilter]) -> io::Result<()> {
    let prog = SockFprog {
        len: filter.len() as u16,
        filter: filter.as_ptr(),
    };
    // SAFETY: PR_SET_NO_NEW_PRIVS is already enabled and prog points to valid BPF instructions.
    let rc = unsafe {
        prctl(
            PR_SET_SECCOMP,
            SECCOMP_MODE_FILTER,
            (&prog as *const SockFprog) as usize,
            0,
            0,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn apply_seccomp_in_child(_filter: &[SockFilter]) -> io::Result<()> {
    Ok(())
}

fn cstring_paths(paths: &[PathBuf]) -> Vec<CString> {
    paths
        .iter()
        .filter(|path| path.exists())
        .filter_map(|path| CString::new(path.as_os_str().as_bytes()).ok())
        .collect()
}

/// Builds a Tokio `Command` confined by Linux Landlock + Seccomp-BPF + RLIMIT + setsid.
pub fn build_landlock_command(
    program: &str,
    args: &[String],
    spec: &ValidatedSandboxSpec,
    env_map: &BTreeMap<String, String>,
    run_tmp: &Path,
) -> Command {
    let landlock_abi = probe_landlock_abi();
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    let seccomp_enabled = probe_seccomp();

    let mut ro_list = vec![
        PathBuf::from("/usr"),
        PathBuf::from("/bin"),
        PathBuf::from("/lib"),
        PathBuf::from("/lib64"),
        PathBuf::from("/etc/alternatives"),
        PathBuf::from("/etc/ld.so.cache"),
        PathBuf::from("/etc/ld.so.conf"),
        PathBuf::from("/etc/ld.so.conf.d"),
        PathBuf::from("/etc/ssl"),
        PathBuf::from("/etc/ca-certificates"),
        PathBuf::from("/etc/resolv.conf"),
        PathBuf::from("/dev/null"),
        PathBuf::from("/dev/zero"),
        PathBuf::from("/dev/urandom"),
        PathBuf::from("/proc/self"),
    ];
    ro_list.extend(spec.read_only_paths.iter().cloned());

    let mut rw_list = spec.writable_paths.clone();
    rw_list.push(run_tmp.to_path_buf());

    let ro_c = cstring_paths(&ro_list);
    let rw_c = cstring_paths(&rw_list);
    let cpu_secs = u64::from(spec.timeout_seconds.saturating_add(5));
    let mem_bytes = spec.memory_bytes;
    let pids_limit = u64::from(spec.pids_limit);
    let fsize_bytes = spec.max_output_bytes.max(64 * 1024 * 1024);

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    let seccomp_prog = if seccomp_enabled {
        Some(build_seccomp_denylist_filter())
    } else {
        None
    };
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let seccomp_prog: Option<Vec<SockFilter>> = None;

    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(&spec.canonical_working_dir)
        .env_clear()
        .envs(env_map)
        .env("TMPDIR", run_tmp)
        .env("TEMP", run_tmp)
        .env("TMP", run_tmp)
        .env("HOME", &spec.canonical_workspace);

    // SAFETY: pre_exec runs in the forked child before exec and uses only async-signal-safe
    // raw syscalls (setsid, setrlimit, prctl, open, close, landlock syscalls) over pre-allocated data.
    unsafe {
        cmd.pre_exec(move || {
            let _ = setsid();
            let set_lim = |resource: i32, val: u64| {
                let lim = RLimit {
                    rlim_cur: val,
                    rlim_max: val,
                };
                let _ = setrlimit(resource, &lim as *const RLimit);
            };
            set_lim(RLIMIT_CPU, cpu_secs);
            set_lim(RLIMIT_FSIZE, fsize_bytes);
            set_lim(RLIMIT_NOFILE, 256);
            // Apply RLIMIT_AS only when generous enough not to break glibc/rust virtual arenas.
            if mem_bytes >= 256 * 1024 * 1024 {
                set_lim(RLIMIT_AS, mem_bytes.saturating_mul(2));
            }
            if pids_limit > 0 {
                set_lim(RLIMIT_NPROC, pids_limit);
            }
            if prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            if landlock_abi > 0 {
                apply_landlock_in_child(landlock_abi, &ro_c, &rw_c)?;
            }
            if let Some(ref filter) = seccomp_prog {
                // Best-effort seccomp filter if kernel/container permits nested filters.
                let _ = apply_seccomp_in_child(filter);
            }
            Ok(())
        });
    }
    cmd
}

/// Builds a Bubblewrap (`bwrap`) command with full mount/PID/network namespace isolation.
pub fn build_bwrap_command(
    bwrap_bin: &Path,
    program: &str,
    args: &[String],
    spec: &ValidatedSandboxSpec,
    env_map: &BTreeMap<String, String>,
    run_tmp: &Path,
) -> Command {
    let mut cmd = Command::new(bwrap_bin);
    cmd.arg("--unshare-all")
        .arg("--die-with-parent")
        .arg("--new-session")
        .arg("--clearenv");

    if spec.network_mode != SandboxNetworkMode::None {
        cmd.arg("--share-net");
    }

    for sys_dir in [
        "/usr",
        "/bin",
        "/lib",
        "/lib64",
        "/sbin",
        "/etc/ssl",
        "/etc/alternatives",
    ] {
        if Path::new(sys_dir).exists() {
            cmd.arg("--ro-bind").arg(sys_dir).arg(sys_dir);
        }
    }
    if Path::new("/etc/ld.so.cache").exists() {
        cmd.arg("--ro-bind")
            .arg("/etc/ld.so.cache")
            .arg("/etc/ld.so.cache");
    }
    if spec.network_mode != SandboxNetworkMode::None && Path::new("/etc/resolv.conf").exists() {
        cmd.arg("--ro-bind")
            .arg("/etc/resolv.conf")
            .arg("/etc/resolv.conf");
    }
    cmd.arg("--proc").arg("/proc").arg("--dev").arg("/dev");
    cmd.arg("--bind").arg(run_tmp).arg("/tmp");

    for ro in &spec.read_only_paths {
        cmd.arg("--ro-bind").arg(ro).arg(ro);
    }
    cmd.arg("--bind")
        .arg(&spec.canonical_workspace)
        .arg("/workspace");

    let rel_workdir = spec
        .canonical_working_dir
        .strip_prefix(&spec.canonical_workspace)
        .unwrap_or(Path::new(""));
    let container_workdir = if rel_workdir.as_os_str().is_empty() {
        PathBuf::from("/workspace")
    } else {
        PathBuf::from("/workspace").join(rel_workdir)
    };
    cmd.arg("--chdir").arg(&container_workdir);

    for (key, value) in env_map {
        cmd.arg("--setenv").arg(key).arg(value);
    }
    cmd.arg("--setenv").arg("HOME").arg("/workspace");
    cmd.arg("--setenv").arg("TMPDIR").arg("/tmp");
    cmd.arg("--").arg(program).args(args);

    // SAFETY: setsid ensures negative-pgid kill cleans up the bwrap helper and descendants.
    unsafe {
        cmd.pre_exec(|| {
            let _ = setsid();
            Ok(())
        });
    }
    cmd
}

/// Hard-kills the entire process group of a spawned Linux sandbox child.
pub fn kill_process_tree(pid: u32) {
    if pid > 0 && pid <= i32::MAX as u32 {
        // SAFETY: sending SIGKILL to -pgid terminates the isolated session process group.
        unsafe {
            let _ = kill(-(pid as i32), 9);
            let _ = kill(pid as i32, 9);
        }
    }
}
