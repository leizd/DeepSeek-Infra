//! Pure OS-level execution sandbox policy, path/symlink confinement,
//! secret environment stripping, output redaction, and fail-closed backend selection.
//!
//! Policy decides *whether* and *under what constraints* a command may execute;
//! `deepseek-worker::sandbox` enforces OS/container isolation and process-tree teardown.
//! Neither layer duplicates the other's responsibility (ADR-0051).

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::tool_policy::{evaluate_url_safety, ip_address_is_blocked};

pub const DEFAULT_CPU_MILLIS: u32 = 2_000;
pub const MAX_CPU_MILLIS: u32 = 16_000;
pub const DEFAULT_MEMORY_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_MEMORY_BYTES: u64 = 16 * 1024 * 1024 * 1024;
pub const DEFAULT_PIDS_LIMIT: u32 = 64;
pub const MAX_PIDS_LIMIT: u32 = 1_024;
pub const DEFAULT_TIMEOUT_SECONDS: u32 = 60;
pub const MAX_TIMEOUT_SECONDS: u32 = 1_800;
pub const DEFAULT_MAX_OUTPUT_BYTES: u64 = 256 * 1024;
pub const MAX_ALLOWED_OUTPUT_BYTES: u64 = 16 * 1024 * 1024;

pub const DEFAULT_SAFE_ENV_KEYS: &[&str] = &[
    "PATH",
    "LANG",
    "LC_ALL",
    "TERM",
    "TZ",
    "NO_COLOR",
    "RUST_BACKTRACE",
    "CARGO_TERM_COLOR",
    "CI",
];

const SENSITIVE_ENV_FRAGMENTS: &[&str] = &[
    "API_KEY",
    "SECRET",
    "TOKEN",
    "PASSWORD",
    "PASSWD",
    "PASSPHRASE",
    "PRIVATE_KEY",
    "ACCESS_KEY",
    "CREDENTIAL",
    "AUTH_",
    "DEEPSEEK_INTERNAL_BEARER",
    "DEEPSEEK_FEDERATION_",
    "DEEPSEEK_WORKER_SERVICE_BEARER",
    "AWS_SESSION",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "OPENAI_",
    "ANTHROPIC_",
    "TAVILY_",
];

const FORBIDDEN_HOST_BASENAMES: &[&str] = &[
    ".env",
    ".env.local",
    ".env.production",
    ".env.development",
    ".auth-token",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
    "authorized_keys",
    "known_hosts",
    "credentials",
    "docker.sock",
    "shadow",
    "gshadow",
];

const FORBIDDEN_HOST_DIRS: &[&str] = &[".ssh", ".aws", ".gnupg", ".kube", ".docker", "go-control"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxBackendKind {
    Auto,
    LinuxLandlock,
    LinuxBubblewrap,
    WindowsJobRestricted,
    MacosSeatbelt,
    Container,
    MicroVm,
    LocalDev,
}

impl SandboxBackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::LinuxLandlock => "linux_landlock",
            Self::LinuxBubblewrap => "linux_bwrap",
            Self::WindowsJobRestricted => "windows_job_restricted",
            Self::MacosSeatbelt => "macos_seatbelt",
            Self::Container => "container",
            Self::MicroVm => "microvm",
            Self::LocalDev => "local_dev",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Some(Self::Auto),
            "linux-landlock" | "linux_landlock" | "landlock" => Some(Self::LinuxLandlock),
            "linux-bwrap" | "linux_bwrap" | "bwrap" | "bubblewrap" => Some(Self::LinuxBubblewrap),
            "windows-job" | "windows_job_restricted" | "windows-job-restricted" => {
                Some(Self::WindowsJobRestricted)
            }
            "macos-seatbelt" | "macos_seatbelt" | "seatbelt" => Some(Self::MacosSeatbelt),
            "container" | "docker" | "podman" => Some(Self::Container),
            "microvm" | "firecracker" => Some(Self::MicroVm),
            "local-dev" | "local_dev" => Some(Self::LocalDev),
            _ => None,
        }
    }

    pub fn is_strong_isolation(self) -> bool {
        matches!(
            self,
            Self::LinuxLandlock
                | Self::LinuxBubblewrap
                | Self::WindowsJobRestricted
                | Self::MacosSeatbelt
                | Self::Container
                | Self::MicroVm
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SandboxNetworkMode {
    #[default]
    None,
    Restricted,
    Full,
}

impl SandboxNetworkMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Restricted => "restricted",
            Self::Full => "full",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "none" => Some(Self::None),
            "restricted" | "allowlist" => Some(Self::Restricted),
            "full" => Some(Self::Full),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxBackendCapability {
    pub kind: SandboxBackendKind,
    pub available: bool,
    pub filesystem_isolated: bool,
    pub network_isolated: bool,
    pub process_tree_isolated: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxSpec {
    pub workspace: PathBuf,
    pub read_only_paths: Vec<PathBuf>,
    pub writable_paths: Vec<PathBuf>,
    pub network_mode: SandboxNetworkMode,
    pub network_allowlist: Vec<String>,
    pub cpu_millis: u32,
    pub memory_bytes: u64,
    pub pids_limit: u32,
    pub timeout_seconds: u32,
    pub max_output_bytes: u64,
    pub env_allowlist: Vec<String>,
    pub backend: SandboxBackendKind,
    pub container_image: String,
    pub allow_local_dev_opt_in: bool,
}

impl SandboxSpec {
    pub fn for_workspace(workspace: PathBuf) -> Self {
        Self {
            workspace,
            read_only_paths: Vec::new(),
            writable_paths: Vec::new(),
            network_mode: SandboxNetworkMode::None,
            network_allowlist: Vec::new(),
            cpu_millis: DEFAULT_CPU_MILLIS,
            memory_bytes: DEFAULT_MEMORY_BYTES,
            pids_limit: DEFAULT_PIDS_LIMIT,
            timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            env_allowlist: DEFAULT_SAFE_ENV_KEYS
                .iter()
                .map(|key| (*key).to_string())
                .collect(),
            backend: SandboxBackendKind::Auto,
            container_image: "debian:bookworm-slim".to_string(),
            allow_local_dev_opt_in: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedSandboxSpec {
    pub canonical_workspace: PathBuf,
    pub canonical_working_dir: PathBuf,
    pub read_only_paths: Vec<PathBuf>,
    pub writable_paths: Vec<PathBuf>,
    pub network_mode: SandboxNetworkMode,
    pub network_allowlist: Vec<String>,
    pub cpu_millis: u32,
    pub memory_bytes: u64,
    pub pids_limit: u32,
    pub timeout_seconds: u32,
    pub max_output_bytes: u64,
    pub env_allowlist: Vec<String>,
    pub requested_backend: SandboxBackendKind,
    pub container_image: String,
    pub allow_local_dev_opt_in: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxPolicyError {
    pub code: &'static str,
    pub message: String,
}

impl SandboxPolicyError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for SandboxPolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for SandboxPolicyError {}

pub mod error_codes {
    pub const INVALID_WORKSPACE: &str = "SANDBOX_INVALID_WORKSPACE";
    pub const PATH_ESCAPE: &str = "SANDBOX_PATH_ESCAPE";
    pub const SENSITIVE_PATH_DENIED: &str = "SANDBOX_SENSITIVE_PATH_DENIED";
    pub const INVALID_PROGRAM: &str = "SANDBOX_INVALID_PROGRAM";
    pub const INVALID_NETWORK_POLICY: &str = "SANDBOX_INVALID_NETWORK_POLICY";
    pub const INVALID_RESOURCE_LIMIT: &str = "SANDBOX_INVALID_RESOURCE_LIMIT";
    pub const INVALID_CONTAINER_IMAGE: &str = "SANDBOX_INVALID_CONTAINER_IMAGE";
    pub const BACKEND_UNAVAILABLE: &str = "SANDBOX_BACKEND_UNAVAILABLE";
    pub const LOCAL_DEV_OPT_IN_REQUIRED: &str = "SANDBOX_LOCAL_DEV_OPT_IN_REQUIRED";
    pub const PRIVILEGED_FORBIDDEN: &str = "SANDBOX_PRIVILEGED_FORBIDDEN";
}

/// Checks if a path references a sensitive credential file or protected directory.
pub fn is_sensitive_host_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    if raw.contains("docker.sock") {
        return true;
    }
    for component in path.components() {
        if let Component::Normal(part) = component {
            let lower = part.to_string_lossy().to_ascii_lowercase();
            if FORBIDDEN_HOST_DIRS.contains(&lower.as_str()) {
                return true;
            }
        }
    }
    if let Some(name) = path.file_name().and_then(|value| value.to_str()) {
        let lower = name.to_ascii_lowercase();
        if FORBIDDEN_HOST_BASENAMES.contains(&lower.as_str())
            || lower.starts_with(".env.")
            || lower.ends_with(".pem")
            || lower.ends_with(".key")
        {
            return true;
        }
    }
    false
}

fn is_filesystem_root(path: &Path) -> bool {
    let mut normal_count = 0usize;
    for component in path.components() {
        if matches!(component, Component::Normal(_)) {
            normal_count += 1;
        }
    }
    normal_count == 0
}

/// Validates a relative path or subpath strictly within `canonical_workspace`,
/// rejecting `..` traversal, null bytes, sensitive paths, and symlink escapes.
pub fn resolve_confined_path(
    canonical_workspace: &Path,
    candidate: &Path,
) -> Result<PathBuf, SandboxPolicyError> {
    let raw = candidate.to_string_lossy();
    if raw.contains('\0') {
        return Err(SandboxPolicyError::new(
            error_codes::PATH_ESCAPE,
            "path contains null byte",
        ));
    }
    for component in candidate.components() {
        if matches!(component, Component::ParentDir) {
            return Err(SandboxPolicyError::new(
                error_codes::PATH_ESCAPE,
                format!("path traversal '..' is forbidden: {raw}"),
            ));
        }
    }
    if is_sensitive_host_path(candidate) {
        return Err(SandboxPolicyError::new(
            error_codes::SENSITIVE_PATH_DENIED,
            format!("access to sensitive host path is denied: {raw}"),
        ));
    }
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        canonical_workspace.join(candidate)
    };
    let resolved = if joined.exists() {
        joined.canonicalize().map_err(|err| {
            SandboxPolicyError::new(
                error_codes::PATH_ESCAPE,
                format!("cannot canonicalize path {raw}: {err}"),
            )
        })?
    } else {
        // Walk up to the deepest existing ancestor so symlinks on parent dirs are checked.
        let mut cursor = joined.clone();
        let mut suffix: Vec<std::ffi::OsString> = Vec::new();
        while !cursor.exists() {
            let Some(name) = cursor.file_name() else {
                break;
            };
            suffix.push(name.to_os_string());
            let Some(parent) = cursor.parent() else {
                break;
            };
            cursor = parent.to_path_buf();
        }
        let mut base = cursor.canonicalize().map_err(|err| {
            SandboxPolicyError::new(
                error_codes::PATH_ESCAPE,
                format!("cannot canonicalize ancestor for {raw}: {err}"),
            )
        })?;
        for part in suffix.into_iter().rev() {
            base.push(part);
        }
        base
    };
    if !resolved.starts_with(canonical_workspace) {
        return Err(SandboxPolicyError::new(
            error_codes::PATH_ESCAPE,
            format!(
                "path escapes workspace boundary (possible symlink escape): {}",
                candidate.display()
            ),
        ));
    }
    if is_sensitive_host_path(&resolved) {
        return Err(SandboxPolicyError::new(
            error_codes::SENSITIVE_PATH_DENIED,
            format!(
                "resolved path targets a sensitive file or directory: {}",
                candidate.display()
            ),
        ));
    }
    Ok(resolved)
}

/// Validates program name and arguments for sandbox safety before spawning.
pub fn validate_program_and_args(
    program: &str,
    args: &[String],
) -> Result<String, SandboxPolicyError> {
    let trimmed = program.trim();
    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.len() > 512 {
        return Err(SandboxPolicyError::new(
            error_codes::INVALID_PROGRAM,
            "program name must be non-empty, <= 512 chars, and contain no null bytes",
        ));
    }
    for arg in args {
        if arg.contains('\0') {
            return Err(SandboxPolicyError::new(
                error_codes::INVALID_PROGRAM,
                "command argument contains null byte",
            ));
        }
        if arg == "--privileged"
            || arg.starts_with("--privileged=")
            || arg.contains("/var/run/docker.sock")
        {
            return Err(SandboxPolicyError::new(
                error_codes::PRIVILEGED_FORBIDDEN,
                "privileged flags and Docker socket access are forbidden",
            ));
        }
    }
    Ok(trimmed.to_string())
}

/// Validates every host/URL entry in a restricted network allowlist against SSRF / metadata IPs.
pub fn validate_network_allowlist(
    mode: SandboxNetworkMode,
    entries: &[String],
) -> Result<Vec<String>, SandboxPolicyError> {
    if mode == SandboxNetworkMode::None && !entries.is_empty() {
        return Err(SandboxPolicyError::new(
            error_codes::INVALID_NETWORK_POLICY,
            "network_allowlist must be empty when network_mode=none",
        ));
    }
    let mut normalized = Vec::with_capacity(entries.len());
    for raw in entries {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let candidate = if trimmed.contains("://") {
            trimmed.to_string()
        } else {
            format!("https://{trimmed}")
        };
        let (safe, reason) = evaluate_url_safety(&candidate);
        if !safe {
            return Err(SandboxPolicyError::new(
                error_codes::INVALID_NETWORK_POLICY,
                format!("network allowlist entry blocked ({trimmed}): {reason}"),
            ));
        }
        if let Ok(ip) = trimmed
            .trim_matches(|c| c == '[' || c == ']')
            .parse::<IpAddr>()
        {
            if ip_address_is_blocked(ip) {
                return Err(SandboxPolicyError::new(
                    error_codes::INVALID_NETWORK_POLICY,
                    format!("private or metadata IP blocked in allowlist: {ip}"),
                ));
            }
        }
        normalized.push(trimmed.to_ascii_lowercase());
    }
    Ok(normalized)
}

pub fn validate_container_image(image: &str) -> Result<String, SandboxPolicyError> {
    let trimmed = image.trim();
    if trimmed.is_empty() {
        return Ok("debian:bookworm-slim".to_string());
    }
    let valid = trimmed.len() <= 256
        && !trimmed.starts_with('-')
        && trimmed.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/' | b':' | b'@')
        });
    if !valid {
        return Err(SandboxPolicyError::new(
            error_codes::INVALID_CONTAINER_IMAGE,
            format!("invalid container image reference: {trimmed}"),
        ));
    }
    Ok(trimmed.to_string())
}

/// Validates a full `SandboxSpec` and working subdirectory, returning a canonical spec.
pub fn validate_sandbox_spec(
    spec: &SandboxSpec,
    working_subdir: &str,
) -> Result<ValidatedSandboxSpec, SandboxPolicyError> {
    if spec.workspace.as_os_str().is_empty() {
        return Err(SandboxPolicyError::new(
            error_codes::INVALID_WORKSPACE,
            "workspace path is required",
        ));
    }
    let canonical_workspace = spec.workspace.canonicalize().map_err(|err| {
        SandboxPolicyError::new(
            error_codes::INVALID_WORKSPACE,
            format!(
                "workspace does not exist or cannot be canonicalized ({}): {err}",
                spec.workspace.display()
            ),
        )
    })?;
    if !canonical_workspace.is_dir() {
        return Err(SandboxPolicyError::new(
            error_codes::INVALID_WORKSPACE,
            "workspace must be an existing directory",
        ));
    }
    if is_filesystem_root(&canonical_workspace) {
        return Err(SandboxPolicyError::new(
            error_codes::INVALID_WORKSPACE,
            "filesystem root cannot be mounted as a sandbox workspace",
        ));
    }
    if is_sensitive_host_path(&canonical_workspace) {
        return Err(SandboxPolicyError::new(
            error_codes::SENSITIVE_PATH_DENIED,
            "sensitive host directory cannot be used as a sandbox workspace",
        ));
    }

    let trimmed_subdir = working_subdir.trim();
    let canonical_working_dir = if trimmed_subdir.is_empty() || trimmed_subdir == "." {
        canonical_workspace.clone()
    } else {
        let sub = resolve_confined_path(&canonical_workspace, Path::new(trimmed_subdir))?;
        if !sub.is_dir() {
            return Err(SandboxPolicyError::new(
                error_codes::INVALID_WORKSPACE,
                format!("working_subdir is not a directory: {trimmed_subdir}"),
            ));
        }
        sub
    };

    let mut writable_paths = vec![canonical_workspace.clone()];
    for path in &spec.writable_paths {
        let resolved = resolve_confined_path(&canonical_workspace, path)?;
        if !writable_paths.contains(&resolved) {
            writable_paths.push(resolved);
        }
    }

    let mut read_only_paths = Vec::new();
    for path in &spec.read_only_paths {
        if is_sensitive_host_path(path) {
            return Err(SandboxPolicyError::new(
                error_codes::SENSITIVE_PATH_DENIED,
                format!(
                    "read-only mount denied for sensitive path: {}",
                    path.display()
                ),
            ));
        }
        let resolved = if path.exists() {
            path.canonicalize().map_err(|err| {
                SandboxPolicyError::new(
                    error_codes::PATH_ESCAPE,
                    format!("invalid read_only_path {}: {err}", path.display()),
                )
            })?
        } else {
            return Err(SandboxPolicyError::new(
                error_codes::PATH_ESCAPE,
                format!("read_only_path does not exist: {}", path.display()),
            ));
        };
        if is_sensitive_host_path(&resolved) {
            return Err(SandboxPolicyError::new(
                error_codes::SENSITIVE_PATH_DENIED,
                format!(
                    "resolved read_only_path is sensitive: {}",
                    resolved.display()
                ),
            ));
        }
        read_only_paths.push(resolved);
    }

    let network_allowlist = validate_network_allowlist(spec.network_mode, &spec.network_allowlist)?;
    let container_image = validate_container_image(&spec.container_image)?;

    let cpu_millis = if spec.cpu_millis == 0 {
        DEFAULT_CPU_MILLIS
    } else {
        spec.cpu_millis
    };
    let memory_bytes = if spec.memory_bytes == 0 {
        DEFAULT_MEMORY_BYTES
    } else {
        spec.memory_bytes
    };
    let pids_limit = if spec.pids_limit == 0 {
        DEFAULT_PIDS_LIMIT
    } else {
        spec.pids_limit
    };
    let timeout_seconds = if spec.timeout_seconds == 0 {
        DEFAULT_TIMEOUT_SECONDS
    } else {
        spec.timeout_seconds
    };
    let max_output_bytes = if spec.max_output_bytes == 0 {
        DEFAULT_MAX_OUTPUT_BYTES
    } else {
        spec.max_output_bytes
    };

    if cpu_millis > MAX_CPU_MILLIS
        || memory_bytes > MAX_MEMORY_BYTES
        || pids_limit > MAX_PIDS_LIMIT
        || timeout_seconds > MAX_TIMEOUT_SECONDS
        || max_output_bytes > MAX_ALLOWED_OUTPUT_BYTES
    {
        return Err(SandboxPolicyError::new(
            error_codes::INVALID_RESOURCE_LIMIT,
            "requested sandbox resource limit exceeds policy ceiling",
        ));
    }

    let env_allowlist = if spec.env_allowlist.is_empty() {
        DEFAULT_SAFE_ENV_KEYS
            .iter()
            .map(|key| (*key).to_string())
            .collect()
    } else {
        spec.env_allowlist
            .iter()
            .map(|key| key.trim().to_string())
            .filter(|key| !key.is_empty() && !is_sensitive_env_key(key))
            .collect()
    };

    Ok(ValidatedSandboxSpec {
        canonical_workspace,
        canonical_working_dir,
        read_only_paths,
        writable_paths,
        network_mode: spec.network_mode,
        network_allowlist,
        cpu_millis,
        memory_bytes,
        pids_limit,
        timeout_seconds,
        max_output_bytes,
        env_allowlist,
        requested_backend: spec.backend,
        container_image,
        allow_local_dev_opt_in: spec.allow_local_dev_opt_in,
    })
}

/// Returns true if an environment variable name looks secret-bearing and must never
/// be injected into a sandboxed child process.
pub fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.trim().to_ascii_uppercase();
    SENSITIVE_ENV_FRAGMENTS
        .iter()
        .any(|fragment| upper.contains(fragment))
}

/// Filters a host environment map to ONLY explicitly allowlisted non-sensitive variables.
pub fn filter_child_environment(
    allowlist: &[String],
    host_env: &[(String, String)],
) -> BTreeMap<String, String> {
    let mut filtered = BTreeMap::new();
    for (key, value) in host_env {
        if is_sensitive_env_key(key) {
            continue;
        }
        let allowed = allowlist.iter().any(|entry| {
            if cfg!(windows) {
                entry.eq_ignore_ascii_case(key)
            } else {
                entry == key
            }
        });
        if allowed {
            filtered.insert(key.clone(), value.clone());
        }
    }
    filtered
}

fn secret_token_regexes() -> &'static Vec<Regex> {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r"\bsk-[A-Za-z0-9_-]{12,}\b",
            r"\bgh[pousr]_[A-Za-z0-9]{16,}\b",
            r"\bAKIA[0-9A-Z]{16}\b",
            r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{16,}",
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
        ]
        .iter()
        .map(|pattern| Regex::new(pattern).expect("static secret redaction regex"))
        .collect()
    })
}

/// Scrubs known secret strings and standard credential patterns from sandbox output/logs.
pub fn redact_sandbox_text(text: &str, known_secrets: &[String]) -> (String, u32) {
    let mut output = text.to_string();
    let mut hits = 0u32;
    for secret in known_secrets {
        let needle = secret.trim();
        if needle.len() >= 6 && output.contains(needle) {
            let count = output.matches(needle).count() as u32;
            hits = hits.saturating_add(count);
            output = output.replace(needle, "[REDACTED_SECRET]");
        }
    }
    for regex in secret_token_regexes() {
        let count = regex.find_iter(&output).count() as u32;
        if count > 0 {
            hits = hits.saturating_add(count);
            output = regex.replace_all(&output, "[REDACTED_SECRET]").into_owned();
        }
    }
    (output, hits)
}

/// Fail-closed sandbox backend resolution.
///
/// Never silently degrades an unavailable container, MicroVM, or OS isolation backend
/// into `LocalDev`. `LocalDev` requires explicit opt-in (`allow_local_dev_opt_in == true`).
pub fn resolve_sandbox_backend(
    requested: SandboxBackendKind,
    network_mode: SandboxNetworkMode,
    allow_local_dev_opt_in: bool,
    capabilities: &[SandboxBackendCapability],
) -> Result<SandboxBackendKind, SandboxPolicyError> {
    let is_available = |kind: SandboxBackendKind| {
        capabilities
            .iter()
            .find(|cap| cap.kind == kind)
            .is_some_and(|cap| cap.available)
    };
    let detail_for = |kind: SandboxBackendKind| {
        capabilities
            .iter()
            .find(|cap| cap.kind == kind)
            .map(|cap| cap.detail.clone())
            .unwrap_or_else(|| "backend not supported on this host".to_string())
    };

    match requested {
        SandboxBackendKind::LocalDev => {
            if !allow_local_dev_opt_in {
                return Err(SandboxPolicyError::new(
                    error_codes::LOCAL_DEV_OPT_IN_REQUIRED,
                    "local_dev sandbox requires explicit opt-in (DEEPSEEK_SANDBOX_ALLOW_LOCAL_DEV=1 or --allow-local-dev)",
                ));
            }
            Ok(SandboxBackendKind::LocalDev)
        }
        SandboxBackendKind::Auto => {
            // Prefer strong OS/container isolation in priority order. When network=none
            // is requested on Linux, Bubblewrap provides kernel netns isolation ahead of
            // pure Landlock.
            let order: &[SandboxBackendKind] = if network_mode == SandboxNetworkMode::None {
                &[
                    SandboxBackendKind::LinuxBubblewrap,
                    SandboxBackendKind::LinuxLandlock,
                    SandboxBackendKind::WindowsJobRestricted,
                    SandboxBackendKind::MacosSeatbelt,
                    SandboxBackendKind::Container,
                    SandboxBackendKind::MicroVm,
                ]
            } else {
                &[
                    SandboxBackendKind::LinuxLandlock,
                    SandboxBackendKind::LinuxBubblewrap,
                    SandboxBackendKind::WindowsJobRestricted,
                    SandboxBackendKind::MacosSeatbelt,
                    SandboxBackendKind::Container,
                    SandboxBackendKind::MicroVm,
                ]
            };
            for candidate in order {
                if is_available(*candidate) {
                    return Ok(*candidate);
                }
            }
            if allow_local_dev_opt_in {
                return Ok(SandboxBackendKind::LocalDev);
            }
            Err(SandboxPolicyError::new(
                error_codes::BACKEND_UNAVAILABLE,
                "no OS or container sandbox backend is available on this host; refusing silent downgrade to local_dev",
            ))
        }
        explicit => {
            if is_available(explicit) {
                Ok(explicit)
            } else {
                Err(SandboxPolicyError::new(
                    error_codes::BACKEND_UNAVAILABLE,
                    format!(
                        "requested sandbox backend '{}' is unavailable ({}); refusing silent downgrade",
                        explicit.as_str(),
                        detail_for(explicit)
                    ),
                ))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxAuditRecord {
    pub run_id: String,
    pub action_id: String,
    pub execution_epoch: u64,
    pub operation_id: String,
    pub backend: SandboxBackendKind,
    pub program: String,
    pub args: Vec<String>,
    pub status: String,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub stdout_sha256: String,
    pub stderr_sha256: String,
    pub redacted_hits: u32,
}

impl SandboxAuditRecord {
    pub fn to_json(&self) -> Value {
        json!({
            "runId": self.run_id,
            "actionId": self.action_id,
            "executionEpoch": self.execution_epoch,
            "operationId": self.operation_id,
            "backend": self.backend.as_str(),
            "program": self.program,
            "args": self.args,
            "status": self.status,
            "exitCode": self.exit_code,
            "durationMs": self.duration_ms,
            "stdoutSha256": self.stdout_sha256,
            "stderrSha256": self.stderr_sha256,
            "redactedHits": self.redacted_hits,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temp workspace");
        std::fs::create_dir_all(dir.path().join("src")).expect("src dir");
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").expect("main.rs");
        dir
    }

    #[test]
    fn rejects_parent_traversal_and_sensitive_paths() {
        let ws = temp_workspace();
        let canonical = ws.path().canonicalize().unwrap();
        let err = resolve_confined_path(&canonical, Path::new("../outside.txt")).unwrap_err();
        assert_eq!(err.code, error_codes::PATH_ESCAPE);

        let err = resolve_confined_path(&canonical, Path::new(".env")).unwrap_err();
        assert_eq!(err.code, error_codes::SENSITIVE_PATH_DENIED);

        let err = resolve_confined_path(&canonical, Path::new(".ssh/id_rsa")).unwrap_err();
        assert_eq!(err.code, error_codes::SENSITIVE_PATH_DENIED);

        let ok = resolve_confined_path(&canonical, Path::new("src/main.rs")).unwrap();
        assert!(ok.starts_with(&canonical));
    }

    #[test]
    fn rejects_metadata_and_private_ips_in_network_allowlist() {
        let err = validate_network_allowlist(
            SandboxNetworkMode::Restricted,
            &["169.254.169.254".to_string()],
        )
        .unwrap_err();
        assert_eq!(err.code, error_codes::INVALID_NETWORK_POLICY);

        let err = validate_network_allowlist(
            SandboxNetworkMode::Restricted,
            &["http://127.0.0.1:8090".to_string()],
        )
        .unwrap_err();
        assert_eq!(err.code, error_codes::INVALID_NETWORK_POLICY);

        let err = validate_network_allowlist(
            SandboxNetworkMode::None,
            &["https://crates.io".to_string()],
        )
        .unwrap_err();
        assert_eq!(err.code, error_codes::INVALID_NETWORK_POLICY);

        let ok = validate_network_allowlist(
            SandboxNetworkMode::Restricted,
            &["https://crates.io".to_string()],
        )
        .unwrap();
        assert_eq!(ok, vec!["https://crates.io".to_string()]);
    }

    #[test]
    fn strips_secret_env_vars_even_if_requested_in_allowlist() {
        let allowlist = vec![
            "PATH".to_string(),
            "DEEPSEEK_API_KEY".to_string(),
            "AUTH_TOKEN".to_string(),
            "LANG".to_string(),
        ];
        let host = vec![
            ("PATH".to_string(), "/usr/bin".to_string()),
            (
                "DEEPSEEK_API_KEY".to_string(),
                "sk-secret1234567890".to_string(),
            ),
            ("AUTH_TOKEN".to_string(), "tok-super-secret".to_string()),
            ("LANG".to_string(), "C.UTF-8".to_string()),
            (
                "AWS_SECRET_ACCESS_KEY".to_string(),
                "aws-secret".to_string(),
            ),
        ];
        let filtered = filter_child_environment(&allowlist, &host);
        assert_eq!(filtered.get("PATH").map(String::as_str), Some("/usr/bin"));
        assert_eq!(filtered.get("LANG").map(String::as_str), Some("C.UTF-8"));
        assert!(!filtered.contains_key("DEEPSEEK_API_KEY"));
        assert!(!filtered.contains_key("AUTH_TOKEN"));
        assert!(!filtered.contains_key("AWS_SECRET_ACCESS_KEY"));
    }

    #[test]
    fn redacts_known_secrets_and_bearer_tokens() {
        let input = "using key sk-live1234567890abcd and Bearer abcdefghijklmnop1234 plus my-custom-secret-99";
        let (clean, hits) = redact_sandbox_text(input, &["my-custom-secret-99".to_string()]);
        assert!(hits >= 3);
        assert!(!clean.contains("sk-live1234567890abcd"));
        assert!(!clean.contains("abcdefghijklmnop1234"));
        assert!(!clean.contains("my-custom-secret-99"));
    }

    #[test]
    fn never_silently_downgrades_unavailable_container_or_os_sandbox() {
        let caps = vec![SandboxBackendCapability {
            kind: SandboxBackendKind::Container,
            available: false,
            filesystem_isolated: true,
            network_isolated: true,
            process_tree_isolated: true,
            detail: "docker daemon not running".to_string(),
        }];
        let err = resolve_sandbox_backend(
            SandboxBackendKind::Container,
            SandboxNetworkMode::None,
            true,
            &caps,
        )
        .unwrap_err();
        assert_eq!(err.code, error_codes::BACKEND_UNAVAILABLE);

        let err = resolve_sandbox_backend(
            SandboxBackendKind::LocalDev,
            SandboxNetworkMode::None,
            false,
            &caps,
        )
        .unwrap_err();
        assert_eq!(err.code, error_codes::LOCAL_DEV_OPT_IN_REQUIRED);

        let ok = resolve_sandbox_backend(
            SandboxBackendKind::LocalDev,
            SandboxNetworkMode::None,
            true,
            &caps,
        )
        .unwrap();
        assert_eq!(ok, SandboxBackendKind::LocalDev);
    }

    #[test]
    fn rejects_privileged_args_and_docker_socket() {
        assert_eq!(
            validate_program_and_args("docker", &["run".into(), "--privileged".into()])
                .unwrap_err()
                .code,
            error_codes::PRIVILEGED_FORBIDDEN
        );
        assert_eq!(
            validate_program_and_args("cat", &["/var/run/docker.sock".into()])
                .unwrap_err()
                .code,
            error_codes::PRIVILEGED_FORBIDDEN
        );
    }

    #[test]
    fn validates_workspace_spec_and_resource_bounds() {
        let ws = temp_workspace();
        let mut spec = SandboxSpec::for_workspace(ws.path().to_path_buf());
        let validated = validate_sandbox_spec(&spec, "src").unwrap();
        assert!(validated.canonical_working_dir.ends_with("src"));
        assert_eq!(validated.network_mode, SandboxNetworkMode::None);

        spec.pids_limit = MAX_PIDS_LIMIT + 1;
        assert_eq!(
            validate_sandbox_spec(&spec, "").unwrap_err().code,
            error_codes::INVALID_RESOURCE_LIMIT
        );
    }
}
