# Specification: Durable Coding & Computer-Use Agent Runtime

<!-- docs-language-switcher:start -->
[中文](../../README.md) / [English](../../README.en.md)
<!-- docs-language-switcher:end -->

- Status: Implementing (v5.0.0 native line)
- Architecture Decision: [ADR-0051](../adr/ADR-0051-durable-coding-computer-use-runtime.md)
- Threat Model: [Agent Sandbox Threat Model](../THREAT_MODEL_AGENT_SANDBOX.md)
- Browser Sidecar Spec: [Browser Engine Sidecar](browser-engine-sidecar.md)

## 1. Objective

Deliver an end-to-end, crash-recoverable, OS-sandboxed Coding & Computer-Use Agent runtime built directly on DeepSeek Infra's Go control plane (`deepseekd`) and Rust execution/security plane (`deepseek-worker`, `deepseek-browser`, `deepseek-gateway`, `deepseek-policy`, `deepseek-cli`).

### Success Criteria

1. **Durable Coding Agent Loop & CLI/Daemon**:
   - Explicit state machine (`created`, `running`, `waiting_approval`, `tool_executing`, `completed`, `failed`, `cancelled`) with strict transition checks and terminal immutability.
   - Append-only JSONL event journal + periodic snapshots + truncated-tail recovery.
   - Idempotent `tool_call_id` + `ActionFence` (`actionId + executionEpoch`) deduplication; crashing after `tool.completed` and resuming never re-executes non-idempotent tools.
   - `EFFECT_UNKNOWN` fail-closed barrier blocks blind retries until explicit reconciliation.
   - Interactive & async approval (`read` auto-allowed, `write`/`execute`/`browser_write` gated, `--non-interactive` fails closed, Context Taint hits escalate confirmation).
   - Git worktree isolation per coding session (`create`, `status`, `diff`, `remove`).
   - Trace replay & export derived from the single event source (no dual-write drift).
2. **OS-Level Execution Sandbox (`deepseek-worker`)**:
   - `SandboxWorker` gRPC service on `deepseek-worker` (`:50052`) enforcing `ActionFence` and durable SQLite `sandbox_effects` journal.
   - Real OS isolation: Linux Landlock + seccomp-bpf + rlimit + Bubblewrap; Windows Job Object (`CREATE_SUSPENDED` atomic assignment + memory/process limits) + Restricted Token; macOS Seatbelt (`sandbox-exec`); optional hardened Container (`docker`/`podman`) & MicroVM contract.
   - Hard process-tree termination on cancel/timeout (no orphan background processes), bounded stdout/stderr streaming (no unbounded memory growth), secret env stripping, path/symlink escape refusal, and zero silent downgrade from unavailable isolation backends.
3. **Computer-Use Browser Plane (`deepseek-browser` + `deepseek-gateway`)**:
   - Resolved non-root container sandbox policy with runtime capability probe, `/dev/shm` detection (`--disable-dev-shm-usage`), audited `packaging/browser/chromium-seccomp.json`, and fail-closed `Status` diagnostics.
   - Additive `BrowserEngine` RPCs: `GetAccessibilityTree`, `CaptureAnnotatedView` (Set-of-Mark overlay + `RefMap` + zero DOM residue), `ClickRef`, `TypeRef`, `ClickAt`, `PressKey`, `WaitForSelector`.
   - Gateway `/api/computer-use/*` routes gated by `browser_safety` + `context_taint` (`UNTRUSTED_BROWSER`).
4. **Native Offline Eval & Cloud CI Qualification**:
   - `deepseek-cli eval --suite all --strict` covering 30+ coding, recovery, sandbox security, and computer-use cases.
   - All existing CI gates green (`rust-cloud.yml` >= 80% Rust coverage, `ci.yml` >= 95% Go default & Android coverage, `native-protocol`, `native-browser-engine`, `native-probe-parity`, `docs`, `release-version`, `production_runtime_inventory.py --check` <= 19,999 Python lines).

## 2. Architecture & Component Layout

| Layer | Location | Responsibility |
| :--- | :--- | :--- |
| **Protobuf Contracts** | `proto/action/v1/action.proto`, `proto/agent/v1/coding_agent.proto`, `proto/browser/v1/browser.proto` | Additive versioned gRPC boundaries with mandatory `ActionFence`, `EffectState`, and zero secret fields |
| **Go Control Plane** | `go/internal/api/coding_control_rpc.go`, `go/internal/api/control_rpc.go` | Authoritative `CodingSessionControl` gRPC backed by `store.Control` (`action_journal` leases, `executionEpoch`, `EFFECT_UNKNOWN`) |
| **Rust Policy Core** | `rust/crates/deepseek-policy/src/{coding_agent,sandbox_policy,computer_use}.rs` | Pure state machine, event log/snapshot codec, taint escalation, sandbox policy/path/secret validation, AX/SoM grounding & safety |
| **Rust Worker Sandbox** | `rust/crates/deepseek-worker/src/sandbox/{mod,linux,windows,macos,container,worktree,journal,service}.rs` | Pluggable OS/container sandbox execution, process-tree cleanup, durable `sandbox_effects` journal, `SandboxWorker` gRPC |
| **Rust CLI & Daemon** | `rust/crates/deepseek-worker/src/coding_agent/`, `rust/crates/deepseek-worker/src/bin/deepseek_cli.rs` | Single-binary `deepseek-cli` (`run`/`resume`/`approve`/`cancel`/`status`/`trace`/`worktree`/`sandbox-probe`/`daemon`/`eval`) |
| **Rust Browser Engine** | `rust/crates/deepseek-browser/src/{sandbox_policy,computer_use,engine,sidecar}.rs`, `packaging/browser/chromium-seccomp.json` | Container non-root sandbox probe, CDP AX Tree, Set-of-Mark annotated viewport, ref/coordinate/key actions |
| **Rust Gateway Edge** | `rust/crates/deepseek-gateway/src/{browser_engine_client,computer_use_routes,coding_agent_routes}.rs` | HTTP + SSE APIs for `/api/coding/*` and `/api/computer-use/*`, taint & safety enforcement, trace writing |
| **Offline Eval Corpus** | `evals/coding_agent/cases/*.jsonl` | Declarative offline fixtures consumed by native `deepseek-cli eval` and Rust integration tests |

## 3. Wire Contracts (Additive-Only)

### 3.1 `deepseek.agent.v1.CodingSessionControl` (`proto/agent/v1/coding_agent.proto`)

- `ClaimToolAction`: reserves and leases a tool action in Go's `action_journal` with `(action_id, execution_epoch, owner, lease_seconds, resource_keys)` returning `claim_token`, `lease_until`, and `writer_fencing_token`.
- `RenewToolAction`: extends the active lease while a long-running sandbox command or build is executing.
- `SettleToolAction`: transitions the leased action to `SUCCEEDED` or `FAILED_BEFORE_EFFECT` with redacted digest summary.
- `MarkToolEffectUnknown`: transitions an interrupted or ambiguous action to `EFFECT_UNKNOWN`, retaining resource locks until reconciled.
- `GetToolActionState`: inspects active lease and durable `action_journal` record state for crash recovery and reconciliation.

### 3.2 `deepseek.action.v1.SandboxWorker` (`proto/action/v1/action.proto`)

- `ProbeSandbox`: reports detected OS, available backends (`linux_landlock`, `linux_bwrap`, `windows_job_restricted`, `macos_seatbelt`, `container`, `microvm`, `local_dev`), kernel Landlock ABI, seccomp status, userns support, and container runtime status.
- `ExecuteSandbox`: validates `ActionFence` + `SandboxSpec`, journals `RESERVED -> EXECUTING`, runs command inside the selected OS/container backend with bounded stdout/stderr streaming and hard timeout/cancel process-tree cleanup, journals `CONFIRMED | FAILED | CANCELLED | EFFECT_UNKNOWN`, and returns redacted output + digests + audit metadata.
- `CancelSandbox`: terminates the active process tree / container for `(action_id, execution_epoch, operation_id)` and ensures unique terminal state.
- `QuerySandboxEffect`: returns the durable journal record for crash recovery and `EFFECT_UNKNOWN` reconciliation without re-executing.
- `CleanupSandbox`: idempotently destroys temporary sandbox workspaces/containers and returns cleanup status.

### 3.3 `deepseek.browser.v1.BrowserEngine` (`proto/browser/v1/browser.proto`)

Additive fields on `StatusResponse`:
- `sandbox_mode` (6), `sandbox_enforced` (7), `container_detected` (8), `userns_available` (9), `dev_shm_disabled` (10).

Additive RPCs (all binding `ActionFence`):
- `GetAccessibilityTree`
- `CaptureAnnotatedView`
- `ClickRef`
- `TypeRef`
- `ClickAt`
- `PressKey`
- `WaitForSelector`

## 4. Verification & Quality Gates

- Local static / contract / formatting checks (no local Go/Cargo/Docker builds per host policy):
  - `python scripts/native_codegen.py --check`
  - `python scripts/native_runtime_contract.py --check`
  - `python scripts/control_plane_shadow.py --check`
  - `python scripts/production_runtime_inventory.py --check`
  - `python scripts/check_release_version.py`
  - `python scripts/update_docs_language_nav.py --check`
  - `python scripts/check_doc_links.py`
  - `ruff check .`, `mypy .`, `pytest tests/test_native_runtime_proto_contract.py -p no:cacheprovider`
  - `rustfmt --check` and `gofmt -l`
- Cloud CI qualification on `codex/rust-cloud/durable-coding-computer-use`:
  - `.github/workflows/rust-cloud.yml`: workspace clippy (`-D warnings`), complete workspace tests, `>= 80%` Rust line coverage, process checks.
  - `.github/workflows/ci.yml`: `native-protocol`, `rust`, `native-browser-engine` (live Chromium CDP tests including AX tree + Set-of-Mark + ref/key/coordinate actions), `native-probe-parity`, `native-go-race` (default & Android >= 95.0% coverage), `docker`, `docs`, `security`, `test`.

## 5. Boundaries

- **Always**: bind `ActionFence` on every native boundary; fail closed on `EFFECT_UNKNOWN`, missing sandbox backends, and non-root containers without userns/opt-in; scrub secrets from stdout, stderr, traces, and audit logs.
- **Never**: introduce Python into production runtimes; exceed the 19,999-line Python toolkit budget; import `os/exec` in Go production packages outside the allowlisted supervisor; mutate frozen v1 Protobuf fields or break existing 28-tool / 9-action browser parity.
