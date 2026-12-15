//! Container non-root Chromium sandbox posture policy and runtime probe (ADR-0050 / ADR-0051).
//!
//! Resolves ADR-0050's open security review item:
//! - Inside a container without unprivileged user namespaces, Chromium's sandbox fails to start
//!   unless either a userns-enabling seccomp profile (`packaging/browser/chromium-seccomp.json`)
//!   is attached or the operator explicitly opts in with `DEEPSEEK_BROWSER_NO_SANDBOX=1`.
//! - Rather than silently disabling the sandbox or claiming `Status.available == true` only to
//!   crash on first launch, this module probes the environment fail-closed and reports structured
//!   posture fields over `BrowserEngine.Status`.

#[cfg(target_os = "linux")]
use std::path::Path;

pub const SANDBOX_MODE_ENV: &str = "DEEPSEEK_BROWSER_SANDBOX_MODE";
pub const NO_SANDBOX_ENV: &str = "DEEPSEEK_BROWSER_NO_SANDBOX";
pub const SECCOMP_PROFILE_ENV: &str = "DEEPSEEK_BROWSER_SECCOMP_PROFILE";
pub const DISABLE_DEV_SHM_ENV: &str = "DEEPSEEK_BROWSER_DISABLE_DEV_SHM";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserSandboxMode {
    Auto,
    UserNamespaces,
    SeccompProfile,
    NoSandboxOptIn,
}

impl BrowserSandboxMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::UserNamespaces => "userns",
            Self::SeccompProfile => "seccomp",
            Self::NoSandboxOptIn => "no_sandbox_opt_in",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "userns" | "user_namespaces" | "strict" => Self::UserNamespaces,
            "seccomp" | "seccomp_profile" => Self::SeccompProfile,
            "no_sandbox" | "no_sandbox_opt_in" | "no-sandbox" => Self::NoSandboxOptIn,
            _ => Self::Auto,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostBrowserEnvironment {
    pub is_linux: bool,
    pub running_as_root: bool,
    pub container_detected: bool,
    pub userns_available: bool,
    pub dev_shm_small_or_missing: bool,
}

impl HostBrowserEnvironment {
    pub fn probe() -> Self {
        #[cfg(target_os = "linux")]
        {
            let running_as_root = read_linux_euid().unwrap_or(1000) == 0;
            let container_detected = detect_linux_container();
            let userns_available = detect_linux_userns();
            let dev_shm_small_or_missing = detect_small_dev_shm();
            Self {
                is_linux: true,
                running_as_root,
                container_detected,
                userns_available,
                dev_shm_small_or_missing,
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self {
                is_linux: false,
                running_as_root: false,
                container_detected: false,
                userns_available: true,
                dev_shm_small_or_missing: false,
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserSandboxPosture {
    pub mode: BrowserSandboxMode,
    pub permitted: bool,
    pub sandbox_enforced: bool,
    pub use_no_sandbox_flag: bool,
    pub container_detected: bool,
    pub userns_available: bool,
    pub dev_shm_disabled: bool,
    pub reason: String,
}

impl BrowserSandboxPosture {
    /// Evaluates the Chromium sandbox launch posture from environment variables and host probe.
    pub fn evaluate(
        get_env: impl Fn(&str) -> Result<String, std::env::VarError>,
        host: &HostBrowserEnvironment,
    ) -> Self {
        let explicit_no_sandbox = get_env(NO_SANDBOX_ENV)
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);
        let explicit_seccomp = get_env(SECCOMP_PROFILE_ENV)
            .ok()
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);
        let explicit_disable_shm = get_env(DISABLE_DEV_SHM_ENV)
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);
        let requested_mode = get_env(SANDBOX_MODE_ENV)
            .ok()
            .map(|v| BrowserSandboxMode::parse(&v))
            .unwrap_or(BrowserSandboxMode::Auto);

        let dev_shm_disabled =
            explicit_disable_shm || (host.container_detected && host.dev_shm_small_or_missing);

        if requested_mode == BrowserSandboxMode::NoSandboxOptIn || explicit_no_sandbox {
            return Self {
                mode: BrowserSandboxMode::NoSandboxOptIn,
                permitted: true,
                sandbox_enforced: false,
                use_no_sandbox_flag: true,
                container_detected: host.container_detected,
                userns_available: host.userns_available,
                dev_shm_disabled,
                reason: String::new(),
            };
        }

        if host.is_linux && host.running_as_root {
            return Self {
                mode: requested_mode,
                permitted: false,
                sandbox_enforced: false,
                use_no_sandbox_flag: false,
                container_detected: host.container_detected,
                userns_available: host.userns_available,
                dev_shm_disabled,
                reason: "refusing to run Chromium as root without explicit DEEPSEEK_BROWSER_NO_SANDBOX=1; run as non-root user 'deepseek' (uid 10001)".to_string(),
            };
        }

        if requested_mode == BrowserSandboxMode::SeccompProfile || explicit_seccomp {
            return Self {
                mode: BrowserSandboxMode::SeccompProfile,
                permitted: true,
                sandbox_enforced: true,
                use_no_sandbox_flag: false,
                container_detected: host.container_detected,
                userns_available: host.userns_available,
                dev_shm_disabled,
                reason: String::new(),
            };
        }

        if host.is_linux && host.container_detected && !host.userns_available {
            return Self {
                mode: requested_mode,
                permitted: false,
                sandbox_enforced: false,
                use_no_sandbox_flag: false,
                container_detected: true,
                userns_available: false,
                dev_shm_disabled,
                reason: "non-root container lacks unprivileged user namespaces for Chromium sandbox; attach packaging/browser/chromium-seccomp.json (DEEPSEEK_BROWSER_SECCOMP_PROFILE=1) or explicitly opt in with DEEPSEEK_BROWSER_NO_SANDBOX=1".to_string(),
            };
        }

        Self {
            mode: if host.container_detected {
                BrowserSandboxMode::UserNamespaces
            } else {
                requested_mode
            },
            permitted: true,
            sandbox_enforced: true,
            use_no_sandbox_flag: false,
            container_detected: host.container_detected,
            userns_available: host.userns_available,
            dev_shm_disabled,
            reason: String::new(),
        }
    }
}

#[cfg(target_os = "linux")]
fn read_linux_euid() -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let mut parts = rest.split_whitespace();
            let _real = parts.next();
            if let Some(eff) = parts.next() {
                return eff.parse::<u32>().ok();
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn detect_linux_container() -> bool {
    if Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists() {
        return true;
    }
    if let Ok(cgroup) = std::fs::read_to_string("/proc/1/cgroup") {
        let lower = cgroup.to_ascii_lowercase();
        if lower.contains("docker")
            || lower.contains("containerd")
            || lower.contains("kubepods")
            || lower.contains("podman")
        {
            return true;
        }
    }
    false
}

#[cfg(target_os = "linux")]
fn detect_linux_userns() -> bool {
    if let Ok(val) = std::fs::read_to_string("/proc/sys/kernel/unprivileged_userns_clone") {
        return val.trim() == "1";
    }
    if let Ok(val) = std::fs::read_to_string("/proc/sys/user/max_user_namespaces") {
        return val.trim().parse::<u64>().unwrap_or(0) > 0;
    }
    false
}

#[cfg(target_os = "linux")]
fn detect_small_dev_shm() -> bool {
    if !Path::new("/dev/shm").is_dir() {
        return true;
    }
    // Docker's default /dev/shm is 64 MiB, which causes Chromium tab OOM crashes.
    // Check /proc/self/mounts for an explicit size=<N>k mount option when present.
    if let Ok(mounts) = std::fs::read_to_string("/proc/self/mounts") {
        for line in mounts.lines() {
            let mut fields = line.split_whitespace();
            let _dev = fields.next();
            let mountpoint = fields.next().unwrap_or("");
            let _fstype = fields.next();
            let options = fields.next().unwrap_or("");
            if mountpoint == "/dev/shm" {
                for opt in options.split(',') {
                    if let Some(raw_size) = opt.strip_prefix("size=") {
                        if let Some(kb) = raw_size.strip_suffix('k') {
                            if let Ok(val_kb) = kb.parse::<u64>() {
                                return val_kb < 128 * 1024;
                            }
                        }
                    }
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Result<String, std::env::VarError> {
        Err(std::env::VarError::NotPresent)
    }

    #[test]
    fn container_without_userns_or_opt_in_fails_closed() {
        let host = HostBrowserEnvironment {
            is_linux: true,
            running_as_root: false,
            container_detected: true,
            userns_available: false,
            dev_shm_small_or_missing: true,
        };
        let posture = BrowserSandboxPosture::evaluate(no_env, &host);
        assert!(!posture.permitted);
        assert!(!posture.sandbox_enforced);
        assert!(posture.dev_shm_disabled);
        assert!(posture.reason.contains("chromium-seccomp.json"));
    }

    #[test]
    fn container_with_seccomp_profile_keeps_sandbox_enforced() {
        let host = HostBrowserEnvironment {
            is_linux: true,
            running_as_root: false,
            container_detected: true,
            userns_available: false,
            dev_shm_small_or_missing: true,
        };
        let posture = BrowserSandboxPosture::evaluate(
            |name| {
                if name == SECCOMP_PROFILE_ENV {
                    Ok("packaging/browser/chromium-seccomp.json".to_string())
                } else {
                    Err(std::env::VarError::NotPresent)
                }
            },
            &host,
        );
        assert!(posture.permitted);
        assert!(posture.sandbox_enforced);
        assert!(!posture.use_no_sandbox_flag);
        assert!(posture.dev_shm_disabled);
    }

    #[test]
    fn explicit_no_sandbox_opt_in_is_permitted_and_reported_honestly() {
        let host = HostBrowserEnvironment {
            is_linux: true,
            running_as_root: false,
            container_detected: true,
            userns_available: false,
            dev_shm_small_or_missing: false,
        };
        let posture = BrowserSandboxPosture::evaluate(
            |name| {
                if name == NO_SANDBOX_ENV {
                    Ok("1".to_string())
                } else {
                    Err(std::env::VarError::NotPresent)
                }
            },
            &host,
        );
        assert!(posture.permitted);
        assert!(!posture.sandbox_enforced);
        assert!(posture.use_no_sandbox_flag);
    }

    #[test]
    fn root_without_opt_in_is_refused() {
        let host = HostBrowserEnvironment {
            is_linux: true,
            running_as_root: true,
            container_detected: false,
            userns_available: true,
            dev_shm_small_or_missing: false,
        };
        let posture = BrowserSandboxPosture::evaluate(no_env, &host);
        assert!(!posture.permitted);
        assert!(posture.reason.contains("root"));
    }
}
