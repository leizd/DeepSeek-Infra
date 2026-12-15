# ADR-0051: Durable Coding & Computer-Use Agent Runtime

<!-- docs-language-switcher:start -->
[中文](../../README.md) / [English](../../README.en.md)
<!-- docs-language-switcher:end -->

- Status: Accepted
- Date: 2026-12-15
- Applies to: `deepseekd`, `deepseek-worker`, `deepseek-browser`, `deepseek-gateway`, `deepseek-policy`, and `deepseek-cli`
- Related:
  - [ADR-0049: Native Runtime Ownership Inversion](ADR-0049-native-runtime-ownership-inversion.md)
  - [ADR-0050: Browser Engine as a Versioned gRPC Sidecar](ADR-0050-browser-engine-sidecar.md)
  - [Specification: Durable Coding & Computer-Use Agent Runtime](../specs/durable-coding-computer-use-runtime.md)
  - [Agent Sandbox Threat Model](../THREAT_MODEL_AGENT_SANDBOX.md)

## Context

DeepSeek Infra 5.0.0 established a zero-Python native authority split: Go (`deepseekd`) owns transactional control state (`ActionJournal`, `executionEpoch`, writer/action leases, `EFFECT_UNKNOWN` reconciliation, `agent_runs`), while Rust owns the public edge (`deepseek-gateway`), fenced worker execution (`deepseek-worker`), policy/taint firewall (`deepseek-policy`), and CDP browser sidecar (`deepseek-browser`).

Most coding and computer-use agents fail in three recurring ways:

1. **Non-durable execution loops**: process crashes or disconnects lose run state; naive retries duplicate file mutations or external tool calls.
2. **Weak execution boundaries**: ad-hoc subprocess execution leaks host secrets, leaves orphan background process trees, permits `../` or symlink workspace escapes, or silently falls back from container isolation to an unsandboxed host shell.
3. **Brittle browser automation**: raw CSS-selector clicking without Accessibility Tree or Set-of-Mark grounding breaks on modern UIs, while running Chromium inside non-root containers lacks an explicit, fail-closed sandbox posture.

At the same time, this repository enforces strict machine-checked invariants:

- Zero Python in production runtimes and an offline Python toolkit budget of `< 20,000` lines (`scripts/production_runtime_inventory.py --check`).
- Go production packages outside the bounded native supervisor cannot import `os/exec` (`scripts/check_native_process_tree.py`).
- Cross-process boundaries must use additive Protobuf/gRPC contracts inside versioned packages with `ActionFence` bound on every request/result and zero secret-bearing fields (`scripts/native_runtime_contract.py --check`).
- Existing 28-tool catalog and 9-action browser parity fixtures must remain byte-identical.

## Decision

### 1. Durable Coding Agent Loop & Single-Binary `deepseek-cli` / Headless Daemon

- Keep durable control authority in Go (`deepseekd`) via an additive gRPC service `deepseek.agent.v1.CodingSessionControl` backed by the existing `action_journal` (`AdmitAndClaimAction`, `RenewActionLease`, `CompleteAction`, `FailAction`, `MarkActionEffectUnknown`, `GetActionLease`) and `agent_runs` domain — requiring zero destructive schema changes and preserving Go's `>= 95.0%` default and Android coverage floors.
- Implement the deterministic Coding Agent state machine (`Created -> Running -> WaitingApproval -> ToolExecuting -> Completed | Failed | Cancelled`), append-only JSONL event journal + periodic snapshots + truncated-tail recovery, idempotent `tool_call_id` + `ActionFence` deduplication, `EFFECT_UNKNOWN` fail-closed barrier, Context Taint escalation, and Trace projection in `deepseek-policy::coding_agent`.
- Ship a single native Rust binary `deepseek-cli` (built in `deepseek-worker`) supporting both interactive/non-interactive CLI workflows (`run`, `resume`, `approve`, `cancel`, `status`, `trace`, `worktree`, `sandbox-probe`, `eval`) and a Headless Coding Agent Daemon (`daemon`) with HTTP/SSE streaming, async approvals, Git worktree isolation, and `.traces/traces.sqlite3` replay.
- Expose additive gateway routes under `/api/coding/*` in `deepseek-gateway` so IDE/CI/Web clients share the exact same durable coding session contract.

### 2. Pluggable OS-Level Execution Sandbox in `deepseek-worker`

- Add `deepseek.action.v1.SandboxWorker` (`ProbeSandbox`, `ExecuteSandbox`, `CancelSandbox`, `QuerySandboxEffect`, `CleanupSandbox`) to `proto/action/v1/action.proto`, bound end-to-end by `ActionFence` (`actionId + executionEpoch`) and backed by a durable SQLite `sandbox_effects` journal inside `deepseek-worker`.
- Implement a pluggable `SandboxBackend` trait with genuine OS-level isolation and hard process-tree teardown:
  - **Linux**: kernel Landlock (ABI v1–v5) + `PR_SET_NO_NEW_PRIVS` + seccomp-bpf syscall filter + `setrlimit` (`CPU`, `AS`, `FSIZE`, `NOFILE`, `NPROC`) + `setsid`/`-pgid` `SIGKILL`, plus optional Bubblewrap (`bwrap`) mount/network/PID namespaces.
  - **Windows**: Win32 Job Object (`KILL_ON_JOB_CLOSE`, `ACTIVE_PROCESS`, `JOB_MEMORY`, `PROCESS_MEMORY`) with atomic `CREATE_SUSPENDED` assignment prior to thread resume, Restricted Token (`DISABLE_MAX_PRIVILEGE`), AppContainer capability probing, and hard `TerminateJobObject`.
  - **macOS**: dynamic Seatbelt (`sandbox-exec -f`) profile confining writes to canonical workspace + run tmpdir, denying host secrets and network by default, plus `-pgid` `SIGKILL`.
  - **Container / MicroVM**: hardened `docker`/`podman` backend (`--user 10001:10001`, `--network=none`, `--read-only`, `--cap-drop=ALL`, `--security-opt=no-new-privileges:true`, `--pids-limit`, `--memory`, `--cpus`) and pluggable MicroVM (`firecracker`/`cloud-hypervisor`) backend contract.
- **Fail-closed backend selection**: requesting `container`, `microvm`, or an OS sandbox when unavailable fails with an explicit diagnostic (`SANDBOX_BACKEND_UNAVAILABLE`) and never silently degrades to `local-dev`. `local-dev` requires explicit opt-in and documents its reduced trust boundary.

### 3. Productizing ADR-0050 Browser Engine into an Agent Computer-Use Plane

- Resolve ADR-0050's open container non-root sandbox item in `deepseek-browser::sandbox_policy`:
  - Probe container environment, UID, unprivileged user-namespace availability, seccomp profile configuration, and `/dev/shm` capacity (auto-enabling `--disable-dev-shm-usage` when `/dev/shm < 128 MiB`).
  - Ship an audited Chromium container seccomp profile (`packaging/browser/chromium-seccomp.json`) enabling non-root Chromium user-namespace sandboxing without `--no-sandbox` when applied by the container runtime.
  - Fail closed (`Status.available == false` with structured `sandbox_posture` diagnostics) whenever running in a container without user namespaces and without explicit `DEEPSEEK_BROWSER_NO_SANDBOX=1` opt-in.
- Extend `deepseek.browser.v1.BrowserEngine` additively (preserving all 11 existing RPCs and frozen parity probes byte-for-byte) with Computer-Use primitives:
  - `GetAccessibilityTree` (CDP `Accessibility.getFullAXTree` pruned into compact semantic nodes with stable `ref_id`s).
  - `CaptureAnnotatedView` (Set-of-Mark interactive element bounding boxes + numbered visual overlay captured into PNG and cleanly removed with zero DOM residue + session `RefMap`).
  - `ClickRef`, `TypeRef`, `ClickAt`, `PressKey`, and `WaitForSelector`.
- Expose additive `/api/computer-use/*` routes in `deepseek-gateway` gated by `browser_safety::evaluate_action` and scanned by `context_taint::scan_text` (`UNTRUSTED_BROWSER`), automatically escalating confirmation when untrusted page content carries prompt-injection directives.

### 4. Native Offline Coding, Sandbox, and Computer-Use Eval Suite

- Keep all new production and eval logic in Rust (`deepseek-cli eval`) plus declarative JSON/JSONL corpora under `evals/coding_agent/`, adding zero lines to the 19,999-line offline Python toolkit budget while enforcing strict offline CI gates for reliability, crash recovery, sandbox escape defense, and computer-use grounding/taint security.

## Consequences

- **Zero new third-party Cargo or Go dependencies**: OS FFI wrappers use platform system libraries directly, keeping `rust/Cargo.lock` and `go/go.mod` pinned and `--locked` CI builds deterministic.
- **Additive wire compatibility**: all Protobuf extensions live within the existing 10 versioned packages, passing frozen v1 descriptor compatibility and invariant checks.
- **Honest security posture**: OS sandboxes, container isolation, and browser container postures are explicitly probed, surfaced in status APIs, and tested against adversarial escape fixtures without overclaiming unsupported isolation.
