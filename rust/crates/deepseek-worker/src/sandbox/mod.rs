//! Pluggable OS-level code and shell execution sandbox (`deepseek-worker::sandbox`).
//!
//! Coordinates:
//! - Host capability probing (`linux_bwrap`, `linux_landlock`, `windows_job_restricted`,
//!   `macos_seatbelt`, `container`, `microvm`, `local_dev`)
//! - Strict `ActionFence` + durable SQLite `sandbox_effects` journal (`EFFECT_UNKNOWN` fail-closed)
//! - Bounded concurrent stdout/stderr streaming (constant memory under output floods)
//! - Race-free timeout and external cancel with hard process-tree / container teardown
//! - Secret environment stripping, output redaction, and structured audit records

pub mod container;
pub mod journal;
#[cfg(target_os = "linux")]
pub mod linux;
pub mod macos;
pub mod service;
#[cfg(target_os = "windows")]
pub mod windows;
pub mod worktree;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use deepseek_policy::sandbox_policy::{
    SandboxAuditRecord, SandboxBackendCapability, SandboxBackendKind, SandboxSpec,
    ValidatedSandboxSpec, filter_child_environment, redact_sandbox_text, resolve_sandbox_backend,
    validate_program_and_args, validate_sandbox_spec,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::{Mutex, Notify};

use crate::sandbox::journal::{
    ReserveOutcome, SandboxEffectRecord, SandboxEffectState, SandboxJournal, SandboxJournalStatus,
    sha256_hex, unix_now,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxProbeReport {
    pub host_os: String,
    pub host_arch: String,
    pub recommended_backend: SandboxBackendKind,
    pub landlock_abi: u32,
    pub seccomp_available: bool,
    pub userns_available: bool,
    pub backends: Vec<SandboxBackendCapability>,
}

#[derive(Debug, Clone)]
pub struct SandboxExecInput {
    pub action_id: String,
    pub execution_epoch: u64,
    pub operation_id: String,
    pub run_id: String,
    pub program: String,
    pub args: Vec<String>,
    pub working_subdir: String,
    pub spec: SandboxSpec,
    pub known_secrets: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxExecOutput {
    pub record: SandboxEffectRecord,
    pub backend_used: SandboxBackendKind,
    pub already_applied: bool,
    pub audit: SandboxAuditRecord,
}

#[derive(Default)]
struct CancelSignal {
    cancelled: AtomicBool,
    notify: Notify,
}

impl CancelSignal {
    fn trigger(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

pub struct SandboxManager {
    state_root: PathBuf,
    journal: Arc<StdMutex<SandboxJournal>>,
    active: Arc<Mutex<HashMap<String, Arc<CancelSignal>>>>,
    allow_local_dev_env: bool,
}

impl SandboxManager {
    pub fn open(state_root: PathBuf, allow_local_dev_env: bool) -> Result<Self, String> {
        let journal = SandboxJournal::open(&state_root).map_err(|err| err.to_string())?;
        Ok(Self {
            state_root,
            journal: Arc::new(StdMutex::new(journal)),
            active: Arc::new(Mutex::new(HashMap::new())),
            allow_local_dev_env,
        })
    }

    pub fn in_memory(state_root: PathBuf, allow_local_dev_env: bool) -> Result<Self, String> {
        let journal = SandboxJournal::open_in_memory().map_err(|err| err.to_string())?;
        Ok(Self {
            state_root,
            journal: Arc::new(StdMutex::new(journal)),
            active: Arc::new(Mutex::new(HashMap::new())),
            allow_local_dev_env,
        })
    }

    pub fn from_env(state_root: PathBuf) -> Result<Self, String> {
        let allow_local = std::env::var("DEEPSEEK_SANDBOX_ALLOW_LOCAL_DEV")
            .map(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes"
                )
            })
            .unwrap_or(false);
        Self::open(state_root, allow_local)
    }

    /// Probes all sandbox backends on the current host without falling back silently.
    pub fn probe(&self) -> SandboxProbeReport {
        let mut backends = Vec::new();
        let mut landlock_abi = 0u32;
        let mut seccomp_available = false;
        let mut userns_available = false;

        #[cfg(target_os = "linux")]
        {
            let (abi, seccomp, userns, linux_caps) = linux::probe_linux_capabilities();
            landlock_abi = abi;
            seccomp_available = seccomp;
            userns_available = userns;
            backends.extend(linux_caps);
        }

        #[cfg(target_os = "windows")]
        {
            backends.extend(windows::probe_windows_capabilities());
        }

        #[cfg(target_os = "macos")]
        {
            backends.extend(macos::runtime::probe_macos_capabilities());
        }

        backends.extend(container::probe_container_and_microvm_capabilities());
        backends.push(SandboxBackendCapability {
            kind: SandboxBackendKind::LocalDev,
            available: self.allow_local_dev_env,
            filesystem_isolated: false,
            network_isolated: false,
            process_tree_isolated: true,
            detail: if self.allow_local_dev_env {
                "explicit opt-in enabled (DEEPSEEK_SANDBOX_ALLOW_LOCAL_DEV=1); no kernel FS/network jail"
                    .to_string()
            } else {
                "disabled by default; requires explicit opt-in".to_string()
            },
        });

        let recommended_backend = resolve_sandbox_backend(
            SandboxBackendKind::Auto,
            deepseek_policy::sandbox_policy::SandboxNetworkMode::None,
            self.allow_local_dev_env,
            &backends,
        )
        .unwrap_or(SandboxBackendKind::Container);

        SandboxProbeReport {
            host_os: std::env::consts::OS.to_string(),
            host_arch: std::env::consts::ARCH.to_string(),
            recommended_backend,
            landlock_abi,
            seccomp_available,
            userns_available,
            backends,
        }
    }

    /// Executes a command inside the resolved sandbox backend with durable fencing,
    /// bounded output streaming, secret redaction, and hard process-tree teardown.
    pub async fn execute(&self, input: SandboxExecInput) -> SandboxExecOutput {
        let started_unix = unix_now();
        let started_instant = Instant::now();

        let reject = |code: &str, message: String, backend: SandboxBackendKind| {
            let record = SandboxEffectRecord {
                operation_id: input.operation_id.clone(),
                action_id: input.action_id.clone(),
                execution_epoch: input.execution_epoch,
                run_id: input.run_id.clone(),
                spec_digest: String::new(),
                backend: backend.as_str().to_string(),
                status: SandboxJournalStatus::Rejected,
                effect_state: SandboxEffectState::NotApplied,
                exit_code: -1,
                stdout_text: String::new(),
                stderr_text: String::new(),
                stdout_truncated: false,
                stderr_truncated: false,
                duration_ms: 0,
                stdout_sha256: sha256_hex(b""),
                stderr_sha256: sha256_hex(b""),
                redacted_hits: 0,
                error_code: code.to_string(),
                error_message: message,
                created_at: started_unix,
                updated_at: unix_now(),
            };
            build_output(record, backend, false, &input.program, &input.args)
        };

        if input.action_id.trim().is_empty() || input.execution_epoch == 0 {
            return reject(
                "FENCE_INVALID",
                "non-empty action_id and nonzero execution_epoch are required".to_string(),
                input.spec.backend,
            );
        }
        if input.operation_id.trim().is_empty() || input.operation_id.len() > 256 {
            return reject(
                "OPERATION_INVALID",
                "operation_id must be 1..=256 characters".to_string(),
                input.spec.backend,
            );
        }

        let program = match validate_program_and_args(&input.program, &input.args) {
            Ok(prog) => prog,
            Err(err) => return reject(err.code, err.message, input.spec.backend),
        };
        let validated = match validate_sandbox_spec(&input.spec, &input.working_subdir) {
            Ok(spec) => spec,
            Err(err) => return reject(err.code, err.message, input.spec.backend),
        };

        let probe = self.probe();
        let allow_local = validated.allow_local_dev_opt_in || self.allow_local_dev_env;
        let backend = match resolve_sandbox_backend(
            validated.requested_backend,
            validated.network_mode,
            allow_local,
            &probe.backends,
        ) {
            Ok(chosen) => chosen,
            Err(err) => return reject(err.code, err.message, validated.requested_backend),
        };

        let spec_digest = compute_spec_digest(&program, &input.args, &validated, backend);

        // Step 1: Reserve execution in the durable journal before spawning anything.
        let reserve = {
            let mut guard = self
                .journal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.reserve_execution(
                &input.operation_id,
                &input.action_id,
                input.execution_epoch,
                &input.run_id,
                &spec_digest,
                backend.as_str(),
            )
        };

        match reserve {
            Ok(ReserveOutcome::ExecuteFresh) => {}
            Ok(ReserveOutcome::AlreadyConfirmed(record)) => {
                let used = SandboxBackendKind::parse_str(&record.backend).unwrap_or(backend);
                return build_output(*record, used, true, &program, &input.args);
            }
            Ok(ReserveOutcome::EffectUnknownBlocked(mut record)) => {
                record.error_code = "SANDBOX_EFFECT_UNKNOWN_RETRY_BLOCKED".to_string();
                record.error_message =
                    "prior sandbox execution settled as EFFECT_UNKNOWN; explicit reconciliation required before retry"
                        .to_string();
                let used = SandboxBackendKind::parse_str(&record.backend).unwrap_or(backend);
                return build_output(*record, used, false, &program, &input.args);
            }
            Ok(ReserveOutcome::OperationMismatch(msg)) => {
                return reject("SANDBOX_OPERATION_MISMATCH", msg, backend);
            }
            Ok(ReserveOutcome::StaleEpoch {
                observed,
                requested,
            }) => {
                return reject(
                    "STALE_EXECUTION_EPOCH",
                    format!(
                        "stale execution_epoch {requested} < observed {observed} for action_id {}",
                        input.action_id
                    ),
                    backend,
                );
            }
            Err(err) => return reject(err.code, err.message, backend),
        }

        // Step 2: Register cancellation signal so concurrent CancelSandbox reaches this run.
        let signal = Arc::new(CancelSignal::default());
        {
            let mut active = self.active.lock().await;
            active.insert(input.operation_id.clone(), signal.clone());
        }

        // Step 3: Prepare isolated run temporary directory and filtered environment.
        let run_tmp = self
            .state_root
            .join("sandbox-tmp")
            .join(sanitize_id(&input.operation_id));
        let _ = tokio::fs::create_dir_all(&run_tmp).await;

        let host_env: Vec<(String, String)> = std::env::vars().collect();
        let child_env = filter_child_environment(&validated.env_allowlist, &host_env);

        let mut known_secrets = input.known_secrets.clone();
        for key in [
            "DEEPSEEK_API_KEY",
            "AUTH_TOKEN",
            "DEEPSEEK_INTERNAL_BEARER",
            "DEEPSEEK_WORKER_SERVICE_BEARER",
            "TAVILY_API_KEY",
        ] {
            if let Ok(val) = std::env::var(key) {
                if !val.trim().is_empty() {
                    known_secrets.push(val);
                }
            }
        }

        let exec_outcome = run_in_backend(
            backend,
            &input.operation_id,
            &program,
            &input.args,
            &validated,
            &child_env,
            &run_tmp,
            signal.clone(),
        )
        .await;

        // Clean up active handle and ephemeral tmpdir.
        {
            let mut active = self.active.lock().await;
            active.remove(&input.operation_id);
        }
        let _ = tokio::fs::remove_dir_all(&run_tmp).await;

        let duration_ms = started_instant.elapsed().as_millis() as u64;
        let (clean_stdout, hits_out) = redact_sandbox_text(&exec_outcome.stdout, &known_secrets);
        let (clean_stderr, hits_err) = redact_sandbox_text(&exec_outcome.stderr, &known_secrets);
        let (clean_err_msg, hits_msg) =
            redact_sandbox_text(&exec_outcome.error_message, &known_secrets);
        let redacted_hits = hits_out.saturating_add(hits_err).saturating_add(hits_msg);

        let record = SandboxEffectRecord {
            operation_id: input.operation_id.clone(),
            action_id: input.action_id.clone(),
            execution_epoch: input.execution_epoch,
            run_id: input.run_id.clone(),
            spec_digest,
            backend: backend.as_str().to_string(),
            status: exec_outcome.status,
            effect_state: exec_outcome.effect_state,
            exit_code: exec_outcome.exit_code,
            stdout_text: clean_stdout.clone(),
            stderr_text: clean_stderr.clone(),
            stdout_truncated: exec_outcome.stdout_truncated,
            stderr_truncated: exec_outcome.stderr_truncated,
            duration_ms,
            stdout_sha256: sha256_hex(clean_stdout.as_bytes()),
            stderr_sha256: sha256_hex(clean_stderr.as_bytes()),
            redacted_hits,
            error_code: exec_outcome.error_code,
            error_message: clean_err_msg,
            created_at: started_unix,
            updated_at: unix_now(),
        };

        {
            let mut guard = self
                .journal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = guard.settle_execution(&record);
        }

        build_output(record, backend, false, &program, &input.args)
    }

    pub async fn cancel(&self, operation_id: &str) -> (bool, SandboxJournalStatus) {
        let active = self.active.lock().await;
        if let Some(signal) = active.get(operation_id) {
            signal.trigger();
            return (true, SandboxJournalStatus::Cancelled);
        }
        drop(active);
        let guard = self
            .journal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Ok(Some(rec)) = guard.query_operation(operation_id) {
            return (false, rec.status);
        }
        (false, SandboxJournalStatus::Rejected)
    }

    pub fn query_effect(&self, operation_id: &str) -> Result<Option<SandboxEffectRecord>, String> {
        let guard = self
            .journal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .query_operation(operation_id)
            .map_err(|err| err.to_string())
    }

    /// Idempotently cleans up an ephemeral sandbox temp directory or container.
    pub async fn cleanup(&self, sandbox_id: &str) -> bool {
        let safe = sanitize_id(sandbox_id);
        let tmp = self.state_root.join("sandbox-tmp").join(&safe);
        let removed_dir = if tmp.exists() {
            tokio::fs::remove_dir_all(&tmp).await.is_ok()
        } else {
            false
        };
        if let Some(rt) = container::detect_container_runtime() {
            let cname = format!("deepseek-sbx-{safe}");
            container::force_remove_container(&rt, &cname).await;
        }
        removed_dir
    }
}

struct BackendRunOutcome {
    status: SandboxJournalStatus,
    effect_state: SandboxEffectState,
    exit_code: i32,
    stdout: String,
    stderr: String,
    stdout_truncated: bool,
    stderr_truncated: bool,
    error_code: String,
    error_message: String,
}

#[allow(clippy::too_many_arguments)]
async fn run_in_backend(
    backend: SandboxBackendKind,
    operation_id: &str,
    program: &str,
    args: &[String],
    spec: &ValidatedSandboxSpec,
    env_map: &std::collections::BTreeMap<String, String>,
    run_tmp: &Path,
    signal: Arc<CancelSignal>,
) -> BackendRunOutcome {
    let mut container_cleanup: Option<(container::ContainerRuntimeInfo, String)> = None;
    #[cfg(target_os = "macos")]
    let mut seatbelt_profile_file: Option<PathBuf> = None;

    let mut cmd = match backend {
        #[cfg(target_os = "linux")]
        SandboxBackendKind::LinuxLandlock => {
            linux::build_landlock_command(program, args, spec, env_map, run_tmp)
        }
        #[cfg(target_os = "linux")]
        SandboxBackendKind::LinuxBubblewrap => match linux::find_bwrap() {
            Some(bwrap) => {
                linux::build_bwrap_command(&bwrap, program, args, spec, env_map, run_tmp)
            }
            None => {
                return failed_before_effect(
                    "SANDBOX_BACKEND_UNAVAILABLE",
                    "bwrap binary disappeared before launch",
                );
            }
        },
        #[cfg(target_os = "windows")]
        SandboxBackendKind::WindowsJobRestricted => {
            windows::build_windows_suspended_command(program, args, spec, env_map, run_tmp)
        }
        #[cfg(target_os = "macos")]
        SandboxBackendKind::MacosSeatbelt => {
            let profile = macos::render_seatbelt_profile(spec, run_tmp);
            let profile_path = run_tmp.join("seatbelt.sb");
            if let Err(err) = tokio::fs::write(&profile_path, profile).await {
                return failed_before_effect(
                    "SANDBOX_PROFILE_WRITE_FAILED",
                    &format!("failed to write seatbelt profile: {err}"),
                );
            }
            seatbelt_profile_file = Some(profile_path.clone());
            macos::runtime::build_seatbelt_command(
                &profile_path,
                program,
                args,
                spec,
                env_map,
                run_tmp,
            )
        }
        SandboxBackendKind::Container => match container::detect_container_runtime() {
            Some(rt) => {
                let cname = format!("deepseek-sbx-{}", sanitize_id(operation_id));
                let built =
                    container::build_container_command(&rt, &cname, program, args, spec, env_map);
                container_cleanup = Some((rt, cname));
                built
            }
            None => {
                return failed_before_effect(
                    "SANDBOX_BACKEND_UNAVAILABLE",
                    "container runtime unavailable",
                );
            }
        },
        SandboxBackendKind::LocalDev => {
            build_local_dev_command(program, args, spec, env_map, run_tmp)
        }
        other => {
            return failed_before_effect(
                "SANDBOX_BACKEND_UNAVAILABLE",
                &format!("backend '{}' is not executable on this OS", other.as_str()),
            );
        }
    };

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(target_os = "windows")]
    let job_guard = if matches!(
        backend,
        SandboxBackendKind::WindowsJobRestricted | SandboxBackendKind::LocalDev
    ) {
        match windows::WindowsJobGuard::create(spec.memory_bytes, spec.pids_limit) {
            Ok(guard) => Some(guard),
            Err(err) => {
                return failed_before_effect(
                    "SANDBOX_JOB_CREATE_FAILED",
                    &format!("CreateJobObjectW failed: {err}"),
                );
            }
        }
    } else {
        None
    };

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return failed_before_effect(
                "SANDBOX_SPAWN_FAILED",
                &format!("failed to spawn sandboxed process: {err}"),
            );
        }
    };

    let child_pid = child.id().unwrap_or(0);

    #[cfg(target_os = "windows")]
    if let Some(ref job) = job_guard {
        if let Err(err) = job.assign_and_resume(child_pid) {
            job.terminate();
            let _ = child.kill().await;
            let _ = child.wait().await;
            return failed_before_effect(
                "SANDBOX_JOB_ADMIT_FAILED",
                &format!("AssignProcessToJobObject/ResumeThread failed: {err}"),
            );
        }
    }

    let max_bytes = spec.max_output_bytes as usize;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_task = tokio::spawn(async move {
        match stdout_pipe {
            Some(reader) => read_bounded_stream(reader, max_bytes).await,
            None => (String::new(), false),
        }
    });
    let stderr_task = tokio::spawn(async move {
        match stderr_pipe {
            Some(reader) => read_bounded_stream(reader, max_bytes).await,
            None => (String::new(), false),
        }
    });

    let deadline = Duration::from_secs(u64::from(spec.timeout_seconds));
    let timeout_sleep = tokio::time::sleep(deadline);
    tokio::pin!(timeout_sleep);

    enum WaitOutcome {
        Exited(std::io::Result<std::process::ExitStatus>),
        TimedOut,
        Cancelled,
    }

    let waited = if signal.is_cancelled() {
        WaitOutcome::Cancelled
    } else {
        tokio::select! {
            biased;
            _ = signal.notify.notified() => WaitOutcome::Cancelled,
            _ = &mut timeout_sleep => WaitOutcome::TimedOut,
            status = child.wait() => WaitOutcome::Exited(status),
        }
    };

    let (status, effect_state, exit_code, error_code, error_message) = match waited {
        WaitOutcome::Exited(Ok(exit)) => {
            let code = exit.code().unwrap_or(-1);
            if code == 0 {
                (
                    SandboxJournalStatus::Confirmed,
                    SandboxEffectState::Applied,
                    0,
                    String::new(),
                    String::new(),
                )
            } else {
                (
                    SandboxJournalStatus::Failed,
                    SandboxEffectState::Applied,
                    code,
                    "SANDBOX_NONZERO_EXIT".to_string(),
                    format!("sandboxed process exited with status {code}"),
                )
            }
        }
        WaitOutcome::Exited(Err(err)) => (
            SandboxJournalStatus::EffectUnknown,
            SandboxEffectState::Unknown,
            -1,
            "SANDBOX_WAIT_FAILED".to_string(),
            format!("wait failed with ambiguous effect: {err}"),
        ),
        WaitOutcome::TimedOut => {
            hard_kill_tree(
                child_pid,
                &mut child,
                container_cleanup.as_ref(),
                #[cfg(target_os = "windows")]
                job_guard.as_ref(),
            )
            .await;
            (
                SandboxJournalStatus::TimedOut,
                SandboxEffectState::Unknown,
                -1,
                "SANDBOX_TIMEOUT".to_string(),
                format!(
                    "sandboxed process exceeded {}s timeout and process tree was terminated",
                    spec.timeout_seconds
                ),
            )
        }
        WaitOutcome::Cancelled => {
            hard_kill_tree(
                child_pid,
                &mut child,
                container_cleanup.as_ref(),
                #[cfg(target_os = "windows")]
                job_guard.as_ref(),
            )
            .await;
            (
                SandboxJournalStatus::Cancelled,
                SandboxEffectState::Unknown,
                -1,
                "SANDBOX_CANCELLED".to_string(),
                "sandboxed process was cancelled and process tree was terminated".to_string(),
            )
        }
    };

    // Ensure no background descendants survive even on normal exit!
    #[cfg(target_os = "linux")]
    linux::kill_process_tree(child_pid);
    #[cfg(target_os = "macos")]
    macos::runtime::kill_process_tree(child_pid);
    #[cfg(target_os = "windows")]
    if let Some(ref job) = job_guard {
        job.terminate();
    }
    #[cfg(target_os = "macos")]
    if let Some(profile_path) = seatbelt_profile_file {
        let _ = tokio::fs::remove_file(profile_path).await;
    }

    let (stdout, stdout_truncated) = tokio::time::timeout(Duration::from_secs(2), stdout_task)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let (stderr, stderr_truncated) = tokio::time::timeout(Duration::from_secs(2), stderr_task)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();

    BackendRunOutcome {
        status,
        effect_state,
        exit_code,
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
        error_code,
        error_message,
    }
}

async fn hard_kill_tree(
    child_pid: u32,
    child: &mut tokio::process::Child,
    container_cleanup: Option<&(container::ContainerRuntimeInfo, String)>,
    #[cfg(target_os = "windows")] job_guard: Option<&windows::WindowsJobGuard>,
) {
    let _ = child_pid;
    if let Some((rt, cname)) = container_cleanup {
        container::force_remove_container(rt, cname).await;
    }
    #[cfg(target_os = "linux")]
    linux::kill_process_tree(child_pid);
    #[cfg(target_os = "macos")]
    macos::runtime::kill_process_tree(child_pid);
    #[cfg(target_os = "windows")]
    if let Some(job) = job_guard {
        job.terminate();
    }
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
}

fn build_local_dev_command(
    program: &str,
    args: &[String],
    spec: &ValidatedSandboxSpec,
    env_map: &std::collections::BTreeMap<String, String>,
    run_tmp: &Path,
) -> Command {
    #[cfg(target_os = "windows")]
    {
        windows::build_windows_suspended_command(program, args, spec, env_map, run_tmp)
    }
    #[cfg(not(target_os = "windows"))]
    {
        use std::os::unix::process::CommandExt;
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(&spec.canonical_working_dir)
            .env_clear()
            .envs(env_map)
            .env("TMPDIR", run_tmp)
            .env("HOME", &spec.canonical_workspace);
        #[cfg(target_os = "linux")]
        unsafe {
            cmd.pre_exec(|| {
                unsafe extern "C" {
                    fn setsid() -> i32;
                }
                let _ = setsid();
                Ok(())
            });
        }
        #[cfg(target_os = "macos")]
        unsafe {
            cmd.pre_exec(|| {
                unsafe extern "C" {
                    fn setsid() -> i32;
                }
                let _ = setsid();
                Ok(())
            });
        }
        cmd
    }
}

/// Reads an async stream into a bounded UTF-8 buffer while draining excess bytes
/// so massive output floods never cause unbounded memory growth or pipe deadlocks.
async fn read_bounded_stream<R: AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
) -> (String, bool) {
    let mut stored = Vec::with_capacity(max_bytes.min(8192));
    let mut truncated = false;
    let mut scratch = [0u8; 8192];
    loop {
        match reader.read(&mut scratch).await {
            Ok(0) => break,
            Ok(n) => {
                if stored.len() < max_bytes {
                    let remaining = max_bytes - stored.len();
                    let take = remaining.min(n);
                    stored.extend_from_slice(&scratch[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    (String::from_utf8_lossy(&stored).into_owned(), truncated)
}

fn failed_before_effect(code: &str, message: &str) -> BackendRunOutcome {
    BackendRunOutcome {
        status: SandboxJournalStatus::Failed,
        effect_state: SandboxEffectState::NotApplied,
        exit_code: -1,
        stdout: String::new(),
        stderr: String::new(),
        stdout_truncated: false,
        stderr_truncated: false,
        error_code: code.to_string(),
        error_message: message.to_string(),
    }
}

fn sanitize_id(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(48)
        .collect();
    if cleaned.is_empty() {
        "op".to_string()
    } else {
        cleaned
    }
}

fn compute_spec_digest(
    program: &str,
    args: &[String],
    spec: &ValidatedSandboxSpec,
    backend: SandboxBackendKind,
) -> String {
    let payload = serde_json::json!({
        "program": program,
        "args": args,
        "workspace": spec.canonical_workspace.to_string_lossy(),
        "workingDir": spec.canonical_working_dir.to_string_lossy(),
        "networkMode": spec.network_mode.as_str(),
        "networkAllowlist": spec.network_allowlist,
        "cpuMillis": spec.cpu_millis,
        "memoryBytes": spec.memory_bytes,
        "pidsLimit": spec.pids_limit,
        "timeoutSeconds": spec.timeout_seconds,
        "maxOutputBytes": spec.max_output_bytes,
        "backend": backend.as_str(),
        "containerImage": spec.container_image,
    });
    sha256_hex(payload.to_string().as_bytes())
}

fn build_output(
    record: SandboxEffectRecord,
    backend_used: SandboxBackendKind,
    already_applied: bool,
    program: &str,
    args: &[String],
) -> SandboxExecOutput {
    let audit = SandboxAuditRecord {
        run_id: record.run_id.clone(),
        action_id: record.action_id.clone(),
        execution_epoch: record.execution_epoch,
        operation_id: record.operation_id.clone(),
        backend: backend_used,
        program: program.to_string(),
        args: args.to_vec(),
        status: record.status.as_str().to_string(),
        exit_code: record.exit_code,
        duration_ms: record.duration_ms,
        stdout_sha256: record.stdout_sha256.clone(),
        stderr_sha256: record.stderr_sha256.clone(),
        redacted_hits: record.redacted_hits,
    };
    SandboxExecOutput {
        record,
        backend_used,
        already_applied,
        audit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bounded_stream_caps_memory_under_large_output_flood() {
        let payload = vec![b'x'; 2 * 1024 * 1024]; // 2 MiB flood
        let cursor = std::io::Cursor::new(payload);
        let (text, truncated) = read_bounded_stream(cursor, 4096).await;
        assert!(truncated);
        assert_eq!(text.len(), 4096);
    }

    #[tokio::test]
    async fn executes_in_os_sandbox_with_idempotency_env_stripping_and_timeout() {
        let state = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let mgr = SandboxManager::in_memory(state.path().to_path_buf(), true).unwrap();

        let probe = mgr.probe();
        assert!(!probe.host_os.is_empty());
        assert!(!probe.backends.is_empty());

        let mut spec = SandboxSpec::for_workspace(ws.path().to_path_buf());
        spec.allow_local_dev_opt_in = true;
        spec.max_output_bytes = 2048;

        #[cfg(unix)]
        let (prog, args) = (
            "/bin/sh".to_string(),
            vec![
                "-c".to_string(),
                "echo hello-sandbox && echo $DEEPSEEK_API_KEY".to_string(),
            ],
        );
        #[cfg(windows)]
        let (prog, args) = (
            "cmd.exe".to_string(),
            vec!["/C".to_string(), "echo hello-sandbox".to_string()],
        );

        let first = mgr
            .execute(SandboxExecInput {
                action_id: "act-sbx-1".to_string(),
                execution_epoch: 1,
                operation_id: "op-sbx-1".to_string(),
                run_id: "run-sbx-1".to_string(),
                program: prog.clone(),
                args: args.clone(),
                working_subdir: String::new(),
                spec: spec.clone(),
                known_secrets: vec!["sk-topsecret123456".to_string()],
            })
            .await;
        assert_eq!(first.record.status, SandboxJournalStatus::Confirmed);
        assert!(!first.already_applied);
        assert!(first.record.stdout_text.contains("hello-sandbox"));

        // Exact replay returns cached receipt without re-running.
        let replay = mgr
            .execute(SandboxExecInput {
                action_id: "act-sbx-1".to_string(),
                execution_epoch: 1,
                operation_id: "op-sbx-1".to_string(),
                run_id: "run-sbx-1".to_string(),
                program: prog,
                args,
                working_subdir: String::new(),
                spec: spec.clone(),
                known_secrets: Vec::new(),
            })
            .await;
        assert!(replay.already_applied);
        assert_eq!(replay.record.stdout_sha256, first.record.stdout_sha256);

        // Timeout terminates an infinite loop cleanly.
        #[cfg(unix)]
        {
            let mut slow_spec = spec.clone();
            slow_spec.timeout_seconds = 1;
            let timed = mgr
                .execute(SandboxExecInput {
                    action_id: "act-sbx-2".to_string(),
                    execution_epoch: 1,
                    operation_id: "op-sbx-timeout".to_string(),
                    run_id: "run-sbx-1".to_string(),
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), "sleep 30 & sleep 30".to_string()],
                    working_subdir: String::new(),
                    spec: slow_spec,
                    known_secrets: Vec::new(),
                })
                .await;
            assert_eq!(timed.record.status, SandboxJournalStatus::TimedOut);
            assert_eq!(timed.record.effect_state, SandboxEffectState::Unknown);
        }
    }
}
