//! `deepseek.action.v1.SandboxWorker` gRPC server implementation on `WorkerRpcService`.

use std::path::PathBuf;

use deepseek_policy::sandbox_policy::{SandboxBackendKind, SandboxNetworkMode, SandboxSpec};
use deepseek_protocol::generated::deepseek::action::v1::{
    CancelSandboxRequest, CancelSandboxResponse, CleanupSandboxRequest, CleanupSandboxResponse,
    ExecuteSandboxRequest, ExecuteSandboxResponse, ProbeSandboxRequest, ProbeSandboxResponse,
    QuerySandboxEffectRequest, SandboxBackendCapability as ProtoCap,
    SandboxBackendKind as ProtoBackend, SandboxExecutionStatus as ProtoStatus,
    SandboxNetworkMode as ProtoNetMode, sandbox_worker_server::SandboxWorker,
};
use deepseek_protocol::generated::deepseek::common::v1::{ActionFence, EffectState, ErrorDetail};
use deepseek_protocol::validate_fence;
use tonic::{Request, Response, Status};

use crate::sandbox::journal::{SandboxEffectRecord, SandboxEffectState, SandboxJournalStatus};
use crate::sandbox::{SandboxExecInput, SandboxManager};
use crate::service::WorkerRpcService;

pub(crate) fn proto_backend_from(kind: SandboxBackendKind) -> i32 {
    match kind {
        SandboxBackendKind::Auto => ProtoBackend::Auto as i32,
        SandboxBackendKind::LinuxLandlock => ProtoBackend::LinuxLandlock as i32,
        SandboxBackendKind::LinuxBubblewrap => ProtoBackend::LinuxBwrap as i32,
        SandboxBackendKind::WindowsJobRestricted => ProtoBackend::WindowsJobRestricted as i32,
        SandboxBackendKind::MacosSeatbelt => ProtoBackend::MacosSeatbelt as i32,
        SandboxBackendKind::Container => ProtoBackend::Container as i32,
        SandboxBackendKind::MicroVm => ProtoBackend::Microvm as i32,
        SandboxBackendKind::LocalDev => ProtoBackend::LocalDev as i32,
    }
}

pub(crate) fn backend_from_proto(raw: i32) -> SandboxBackendKind {
    match ProtoBackend::try_from(raw) {
        Ok(ProtoBackend::LinuxLandlock) => SandboxBackendKind::LinuxLandlock,
        Ok(ProtoBackend::LinuxBwrap) => SandboxBackendKind::LinuxBubblewrap,
        Ok(ProtoBackend::WindowsJobRestricted) => SandboxBackendKind::WindowsJobRestricted,
        Ok(ProtoBackend::MacosSeatbelt) => SandboxBackendKind::MacosSeatbelt,
        Ok(ProtoBackend::Container) => SandboxBackendKind::Container,
        Ok(ProtoBackend::Microvm) => SandboxBackendKind::MicroVm,
        Ok(ProtoBackend::LocalDev) => SandboxBackendKind::LocalDev,
        _ => SandboxBackendKind::Auto,
    }
}

fn net_mode_from_proto(raw: i32) -> SandboxNetworkMode {
    match ProtoNetMode::try_from(raw) {
        Ok(ProtoNetMode::Restricted) => SandboxNetworkMode::Restricted,
        Ok(ProtoNetMode::Full) => SandboxNetworkMode::Full,
        _ => SandboxNetworkMode::None,
    }
}

fn proto_status_from(status: SandboxJournalStatus) -> i32 {
    match status {
        SandboxJournalStatus::Confirmed => ProtoStatus::Confirmed as i32,
        SandboxJournalStatus::Failed => ProtoStatus::Failed as i32,
        SandboxJournalStatus::TimedOut => ProtoStatus::TimedOut as i32,
        SandboxJournalStatus::Cancelled => ProtoStatus::Cancelled as i32,
        SandboxJournalStatus::Rejected => ProtoStatus::Rejected as i32,
        SandboxJournalStatus::EffectUnknown
        | SandboxJournalStatus::Executing
        | SandboxJournalStatus::Reserved => ProtoStatus::EffectUnknown as i32,
    }
}

fn proto_effect_state_from(state: SandboxEffectState) -> i32 {
    match state {
        SandboxEffectState::NotApplied => EffectState::NotApplied as i32,
        SandboxEffectState::Applied => EffectState::Applied as i32,
        SandboxEffectState::Unknown => EffectState::Unknown as i32,
    }
}

fn record_to_response(
    record: SandboxEffectRecord,
    already_applied: bool,
) -> ExecuteSandboxResponse {
    let backend =
        SandboxBackendKind::parse_str(&record.backend).unwrap_or(SandboxBackendKind::Auto);
    let error = if record.error_code.is_empty() {
        None
    } else {
        Some(ErrorDetail {
            code: record.error_code,
            category: "SANDBOX".to_string(),
            message: record.error_message,
        })
    };
    ExecuteSandboxResponse {
        status: proto_status_from(record.status),
        state: proto_effect_state_from(record.effect_state),
        fence: Some(ActionFence {
            action_id: record.action_id,
            execution_epoch: record.execution_epoch,
        }),
        operation_id: record.operation_id,
        backend_used: proto_backend_from(backend),
        exit_code: record.exit_code,
        stdout_text: record.stdout_text,
        stderr_text: record.stderr_text,
        stdout_truncated: record.stdout_truncated,
        stderr_truncated: record.stderr_truncated,
        duration_ms: record.duration_ms,
        stdout_sha256: record.stdout_sha256,
        stderr_sha256: record.stderr_sha256,
        already_applied,
        redacted_hits: record.redacted_hits,
        error,
    }
}

fn rejected_exec(
    fence: Option<ActionFence>,
    operation_id: String,
    code: &str,
    category: &str,
    message: &str,
) -> ExecuteSandboxResponse {
    ExecuteSandboxResponse {
        status: ProtoStatus::Rejected as i32,
        state: EffectState::NotApplied as i32,
        fence,
        operation_id,
        backend_used: ProtoBackend::Unspecified as i32,
        exit_code: -1,
        stdout_text: String::new(),
        stderr_text: String::new(),
        stdout_truncated: false,
        stderr_truncated: false,
        duration_ms: 0,
        stdout_sha256: String::new(),
        stderr_sha256: String::new(),
        already_applied: false,
        redacted_hits: 0,
        error: Some(ErrorDetail {
            code: code.to_string(),
            category: category.to_string(),
            message: message.to_string(),
        }),
    }
}

impl WorkerRpcService {
    fn sandbox_manager(&self) -> Result<&SandboxManager, ErrorDetail> {
        self.sandbox_manager.as_deref().ok_or_else(|| ErrorDetail {
            code: "SANDBOX_MANAGER_UNAVAILABLE".to_string(),
            category: "SANDBOX".to_string(),
            message: "sandbox manager is not configured on this worker".to_string(),
        })
    }
}

#[tonic::async_trait]
impl SandboxWorker for WorkerRpcService {
    async fn probe_sandbox(
        &self,
        request: Request<ProbeSandboxRequest>,
    ) -> Result<Response<ProbeSandboxResponse>, Status> {
        let auth = self.authenticator.authenticate(request.metadata());
        let allow_shadow = self.authenticator.permits_unauthenticated_shadow();
        if let Err(err) = auth {
            if !allow_shadow {
                return Ok(Response::new(ProbeSandboxResponse {
                    error: Some(ErrorDetail {
                        code: err.code().to_string(),
                        category: "AUTHENTICATION".to_string(),
                        message: "caller authentication rejected".to_string(),
                    }),
                    ..Default::default()
                }));
            }
        }
        let input = request.into_inner();
        let Some(fence) = input.fence.as_ref() else {
            return Ok(Response::new(ProbeSandboxResponse {
                error: Some(ErrorDetail {
                    code: "EMPTY_ACTION_ID".to_string(),
                    category: "FENCE".to_string(),
                    message: "missing fence".to_string(),
                }),
                ..Default::default()
            }));
        };
        if let Err(err) = validate_fence(fence) {
            return Ok(Response::new(ProbeSandboxResponse {
                error: Some(ErrorDetail {
                    code: err.code().to_string(),
                    category: "FENCE".to_string(),
                    message: "invalid fence".to_string(),
                }),
                ..Default::default()
            }));
        }
        let manager = match self.sandbox_manager() {
            Ok(mgr) => mgr,
            Err(detail) => {
                return Ok(Response::new(ProbeSandboxResponse {
                    error: Some(detail),
                    ..Default::default()
                }));
            }
        };
        let report = manager.probe();
        Ok(Response::new(ProbeSandboxResponse {
            host_os: report.host_os,
            host_arch: report.host_arch,
            recommended_backend: proto_backend_from(report.recommended_backend),
            landlock_abi: report.landlock_abi,
            seccomp_available: report.seccomp_available,
            userns_available: report.userns_available,
            backends: report
                .backends
                .into_iter()
                .map(|cap| ProtoCap {
                    kind: proto_backend_from(cap.kind),
                    available: cap.available,
                    filesystem_isolated: cap.filesystem_isolated,
                    network_isolated: cap.network_isolated,
                    process_tree_isolated: cap.process_tree_isolated,
                    detail: cap.detail,
                })
                .collect(),
            error: None,
        }))
    }

    async fn execute_sandbox(
        &self,
        request: Request<ExecuteSandboxRequest>,
    ) -> Result<Response<ExecuteSandboxResponse>, Status> {
        let auth = self.authenticator.authenticate(request.metadata());
        let allow_shadow = self.authenticator.permits_unauthenticated_shadow();
        let input = request.into_inner();
        if let Err(err) = auth {
            if !allow_shadow {
                return Ok(Response::new(rejected_exec(
                    input.fence,
                    input.operation_id,
                    err.code(),
                    "AUTHENTICATION",
                    "caller authentication rejected",
                )));
            }
        }
        let Some(fence) = input.fence.clone() else {
            return Ok(Response::new(rejected_exec(
                None,
                input.operation_id,
                "EMPTY_ACTION_ID",
                "FENCE",
                "missing action fence",
            )));
        };
        if let Err(err) = validate_fence(&fence) {
            return Ok(Response::new(rejected_exec(
                Some(fence),
                input.operation_id,
                err.code(),
                "FENCE",
                "invalid action fence",
            )));
        }
        let manager = match self.sandbox_manager() {
            Ok(mgr) => mgr,
            Err(detail) => {
                return Ok(Response::new(rejected_exec(
                    Some(fence),
                    input.operation_id,
                    &detail.code,
                    &detail.category,
                    &detail.message,
                )));
            }
        };
        let Some(proto_spec) = input.spec else {
            return Ok(Response::new(rejected_exec(
                Some(fence),
                input.operation_id,
                "SANDBOX_SPEC_MISSING",
                "SANDBOX",
                "sandbox spec is required",
            )));
        };
        let spec = SandboxSpec {
            workspace: PathBuf::from(proto_spec.workspace_path),
            read_only_paths: proto_spec
                .read_only_paths
                .into_iter()
                .map(PathBuf::from)
                .collect(),
            writable_paths: proto_spec
                .writable_paths
                .into_iter()
                .map(PathBuf::from)
                .collect(),
            network_mode: net_mode_from_proto(proto_spec.network_mode),
            network_allowlist: proto_spec.network_allowlist,
            cpu_millis: proto_spec.cpu_millis,
            memory_bytes: proto_spec.memory_bytes,
            pids_limit: proto_spec.pids_limit,
            timeout_seconds: proto_spec.timeout_seconds,
            max_output_bytes: proto_spec.max_output_bytes,
            env_allowlist: proto_spec.env_allowlist,
            backend: backend_from_proto(proto_spec.backend),
            container_image: proto_spec.container_image,
            allow_local_dev_opt_in: input.allow_local_dev_opt_in,
        };
        let output = manager
            .execute(SandboxExecInput {
                action_id: fence.action_id,
                execution_epoch: fence.execution_epoch,
                operation_id: input.operation_id,
                run_id: input.run_id,
                program: input.program,
                args: input.args,
                working_subdir: input.working_subdir,
                spec,
                known_secrets: Vec::new(),
            })
            .await;
        Ok(Response::new(record_to_response(
            output.record,
            output.already_applied,
        )))
    }

    async fn cancel_sandbox(
        &self,
        request: Request<CancelSandboxRequest>,
    ) -> Result<Response<CancelSandboxResponse>, Status> {
        let auth = self.authenticator.authenticate(request.metadata());
        let allow_shadow = self.authenticator.permits_unauthenticated_shadow();
        let input = request.into_inner();
        if let Err(err) = auth {
            if !allow_shadow {
                return Ok(Response::new(CancelSandboxResponse {
                    cancelled: false,
                    status: ProtoStatus::Rejected as i32,
                    error: Some(ErrorDetail {
                        code: err.code().to_string(),
                        category: "AUTHENTICATION".to_string(),
                        message: "caller authentication rejected".to_string(),
                    }),
                }));
            }
        }
        let Some(fence) = input.fence.as_ref() else {
            return Ok(Response::new(CancelSandboxResponse {
                cancelled: false,
                status: ProtoStatus::Rejected as i32,
                error: Some(ErrorDetail {
                    code: "EMPTY_ACTION_ID".to_string(),
                    category: "FENCE".to_string(),
                    message: "missing fence".to_string(),
                }),
            }));
        };
        if let Err(err) = validate_fence(fence) {
            return Ok(Response::new(CancelSandboxResponse {
                cancelled: false,
                status: ProtoStatus::Rejected as i32,
                error: Some(ErrorDetail {
                    code: err.code().to_string(),
                    category: "FENCE".to_string(),
                    message: "invalid fence".to_string(),
                }),
            }));
        }
        let manager = match self.sandbox_manager() {
            Ok(mgr) => mgr,
            Err(detail) => {
                return Ok(Response::new(CancelSandboxResponse {
                    cancelled: false,
                    status: ProtoStatus::Rejected as i32,
                    error: Some(detail),
                }));
            }
        };
        let (cancelled, status) = manager.cancel(&input.operation_id).await;
        Ok(Response::new(CancelSandboxResponse {
            cancelled,
            status: proto_status_from(status),
            error: None,
        }))
    }

    async fn query_sandbox_effect(
        &self,
        request: Request<QuerySandboxEffectRequest>,
    ) -> Result<Response<ExecuteSandboxResponse>, Status> {
        let auth = self.authenticator.authenticate(request.metadata());
        let allow_shadow = self.authenticator.permits_unauthenticated_shadow();
        let input = request.into_inner();
        if let Err(err) = auth {
            if !allow_shadow {
                return Ok(Response::new(rejected_exec(
                    input.fence,
                    input.operation_id,
                    err.code(),
                    "AUTHENTICATION",
                    "caller authentication rejected",
                )));
            }
        }
        let Some(fence) = input.fence.clone() else {
            return Ok(Response::new(rejected_exec(
                None,
                input.operation_id,
                "EMPTY_ACTION_ID",
                "FENCE",
                "missing fence",
            )));
        };
        if let Err(err) = validate_fence(&fence) {
            return Ok(Response::new(rejected_exec(
                Some(fence),
                input.operation_id,
                err.code(),
                "FENCE",
                "invalid fence",
            )));
        }
        let manager = match self.sandbox_manager() {
            Ok(mgr) => mgr,
            Err(detail) => {
                return Ok(Response::new(rejected_exec(
                    Some(fence),
                    input.operation_id,
                    &detail.code,
                    &detail.category,
                    &detail.message,
                )));
            }
        };
        match manager.query_effect(&input.operation_id) {
            Ok(Some(record)) => Ok(Response::new(record_to_response(record, true))),
            Ok(None) => Ok(Response::new(ExecuteSandboxResponse {
                status: ProtoStatus::EffectUnknown as i32,
                state: EffectState::Unknown as i32,
                fence: Some(fence),
                operation_id: input.operation_id,
                error: Some(ErrorDetail {
                    code: "SANDBOX_OPERATION_NOT_FOUND".to_string(),
                    category: "SANDBOX".to_string(),
                    message: "sandbox operation not found in worker journal".to_string(),
                }),
                ..Default::default()
            })),
            Err(msg) => Ok(Response::new(rejected_exec(
                Some(fence),
                input.operation_id,
                "SANDBOX_JOURNAL_IO",
                "SANDBOX",
                &msg,
            ))),
        }
    }

    async fn cleanup_sandbox(
        &self,
        request: Request<CleanupSandboxRequest>,
    ) -> Result<Response<CleanupSandboxResponse>, Status> {
        let auth = self.authenticator.authenticate(request.metadata());
        let allow_shadow = self.authenticator.permits_unauthenticated_shadow();
        let input = request.into_inner();
        if let Err(err) = auth {
            if !allow_shadow {
                return Ok(Response::new(CleanupSandboxResponse {
                    cleaned: false,
                    error: Some(ErrorDetail {
                        code: err.code().to_string(),
                        category: "AUTHENTICATION".to_string(),
                        message: "caller authentication rejected".to_string(),
                    }),
                }));
            }
        }
        let Some(fence) = input.fence.as_ref() else {
            return Ok(Response::new(CleanupSandboxResponse {
                cleaned: false,
                error: Some(ErrorDetail {
                    code: "EMPTY_ACTION_ID".to_string(),
                    category: "FENCE".to_string(),
                    message: "missing fence".to_string(),
                }),
            }));
        };
        if let Err(err) = validate_fence(fence) {
            return Ok(Response::new(CleanupSandboxResponse {
                cleaned: false,
                error: Some(ErrorDetail {
                    code: err.code().to_string(),
                    category: "FENCE".to_string(),
                    message: "invalid fence".to_string(),
                }),
            }));
        }
        let manager = match self.sandbox_manager() {
            Ok(mgr) => mgr,
            Err(detail) => {
                return Ok(Response::new(CleanupSandboxResponse {
                    cleaned: false,
                    error: Some(detail),
                }));
            }
        };
        let cleaned = manager.cleanup(&input.sandbox_id).await;
        Ok(Response::new(CleanupSandboxResponse {
            cleaned,
            error: None,
        }))
    }
}
