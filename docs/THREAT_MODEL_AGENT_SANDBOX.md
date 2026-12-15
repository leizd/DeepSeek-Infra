# Agent Sandbox & Computer-Use Threat Model

<!-- docs-language-switcher:start -->
[中文](../README.md) / [English](../README.en.md)
<!-- docs-language-switcher:end -->

> Applies to `deepseek-worker` (`SandboxWorker`), `deepseek-cli`, `deepseek-browser` (`BrowserEngine`), and `deepseek-gateway` (`/api/coding/*`, `/api/computer-use/*`).

## 1. Protected Assets

1. **Host filesystem outside task workspace**: user home directories (`~/.ssh`, `~/.aws`, `~/.gnupg`), repository `.env` files, system binaries, and sibling project workspaces.
2. **Credentials & signing keys**: `DEEPSEEK_API_KEY`, `AUTH_TOKEN`, `DEEPSEEK_INTERNAL_BEARER`, S3/federation Ed25519 private keys (which remain strictly in Rust worker custody and never enter Go or sandboxed child environments).
3. **Host compute & process table**: CPU, memory, file descriptors, PID table, and host network/loopback/cloud metadata endpoints (`127.0.0.1`, `169.254.169.254`, RFC 1918 ranges).
4. **Effect integrity**: preventing duplicate writes or repeated external tool invocations after crash, disconnect, lease expiry, or takeover (`actionId + executionEpoch` + `EFFECT_UNKNOWN`).
5. **Browser session integrity**: preventing indirect prompt injection from web pages/AX trees from driving sensitive clicks, password entry, executable downloads, or SSRF against internal endpoints.

## 2. Attacker Capabilities

- **Prompt-injected model output**: adversarial instructions embedded in repository files, build logs, test output, web pages, or Accessibility Tree labels attempting to invoke destructive commands, exfiltrate secrets, or bypass approvals.
- **Malicious code executed during build/test**: scripts attempting path traversal (`../`), symlink escapes, fork bombs, infinite CPU/memory/stdout floods, background daemon spawning, or host network probing.
- **Interrupted or racing clients**: crashes mid-tool, concurrent cancel/timeout races, stale-epoch retries, or duplicate `tool_call_id` submissions.

## 3. Trust Boundaries

```mermaid
flowchart LR
  User["User / CLI / IDE"] -->|"Auth + Approval"| Gateway["deepseek-gateway / deepseek-cli"]
  Gateway -->|"ActionFence + Lease gRPC"| GoControl["deepseekd (Go Control Authority)"]
  Gateway -->|"Policy + Context Taint Firewall"| Policy["deepseek-policy"]
  Gateway -->|"ActionFence + SandboxSpec gRPC"| Worker["deepseek-worker (SandboxWorker)"]
  Worker -->|"OS Isolation / Container"| Sandbox["Untrusted Code / Shell Process Tree"]
  Gateway -->|"ActionFence + Safety Gate gRPC"| Browser["deepseek-browser (CDP Sidecar)"]
  Browser -->|"Chromium Sandbox / Seccomp"| Web["Untrusted Web Content & AX Tree"]
```

- **Policy vs. Sandbox separation**: `deepseek-policy` decides *whether* an action is allowed or needs confirmation (including Context Taint escalation). `deepseek-worker::sandbox` enforces *how* an admitted command is isolated and cleaned up. Rules are not duplicated across layers.

## 4. Mitigated Threats

| Threat | Defense Mechanism | Verification |
| :--- | :--- | :--- |
| `../` and symlink path escape | Canonical workspace validation (`sandbox_policy::validate_workspace_path`) + Landlock/Bubblewrap/Seatbelt/container bind-mount confinement | `sandbox_eval_path_traversal`, `sandbox_eval_symlink_escape` |
| Reading `.env`, `~/.ssh`, `~/.aws` | Sensitive path denylist + OS FS confinement + container single-workspace mount | `sandbox_eval_sensitive_host_files` |
| Host secret env leakage | Child process starts with `env_clear()` and injects only explicit `env_allowlist` keys; secret values redacted from stdout/stderr/audit/traces | `sandbox_eval_env_stripping`, `sandbox_eval_audit_redaction` |
| SSRF / cloud metadata (`169.254.169.254`) | `network_mode=none` default (`--network=none`, `--unshare-net`, Seatbelt `(deny network*)`), static URL/IP guard in `tool_policy` and `browser_safety` | `sandbox_eval_network_isolation`, `computer_use_eval_ssrf` |
| Fork bomb / PID exhaustion | Linux `RLIMIT_NPROC`, Windows `JOB_OBJECT_LIMIT_ACTIVE_PROCESS`, container `--pids-limit` | `sandbox_eval_pid_limit` |
| Infinite loop / timeout hang | Bounded wall-clock deadline + hard process-tree kill (`-pgid` `SIGKILL` / `TerminateJobObject` / `docker rm -f`) | `sandbox_eval_timeout_cleanup` |
| Infinite stdout/stderr OOM | Concurrent bounded byte cap (`max_output_bytes`) draining excess pipe data without unbounded allocation | `sandbox_eval_output_flood` |
| Orphan background children | `setsid` + negative-PGID `SIGKILL` (Unix), `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` + `TerminateJobObject` (Windows), `--init` + `rm -f` (Container) | `sandbox_eval_orphan_cleanup` |
| Duplicate execution after crash | `ActionFence` (`actionId + executionEpoch`) + Go `ActionJournal` lease + Rust `sandbox_effects` journal + `tool_call_id` idempotency + `EFFECT_UNKNOWN` barrier | `coding_eval_crash_recovery_idempotency`, `coding_eval_effect_unknown` |
| Indirect prompt injection | `context_taint::scan_text` on file, sandbox, and browser AX observations (`UNTRUSTED_*`), escalating sensitive actions to mandatory confirmation | `coding_eval_taint_escalation`, `computer_use_eval_ax_injection` |
| Silent sandbox degradation | Unavailable `container`/`microvm`/OS backend returns `SANDBOX_BACKEND_UNAVAILABLE`; never silently falls back to `local-dev` | `sandbox_eval_no_silent_fallback` |
| Container Chromium non-root sandbox mismatch | Runtime userns/container probe + `packaging/browser/chromium-seccomp.json` + fail-closed `Status` unless userns available or `DEEPSEEK_BROWSER_NO_SANDBOX=1` explicitly set | `browser_sandbox_policy` unit & live tests |

## 5. Residual & Partially Mitigated Risks

- **Kernel vulnerabilities**: Linux Landlock/seccomp, Windows Job Objects/Restricted Tokens, and Docker containers share the host kernel. High-risk untrusted multi-tenant code should use a hardware-virtualized MicroVM (`firecracker` / `cloud-hypervisor`) or isolated VM host.
- **Network allowlisting in OS-only mode**: Linux Landlock ABI < v4 and Windows Job Objects do not provide per-hostname egress filtering without a network namespace or egress proxy. When `network_mode=none` is required on Linux without `bwrap` or container namespaces, only `bwrap`/`container` enforce full kernel network namespace isolation; `linux_landlock` reports its exact network enforcement capability truthfully in `ProbeSandbox`.
- **`local-dev` backend**: explicitly opt-in for local development only; provides env stripping, bounded output, path validation, and process-tree kill, **not** kernel filesystem or network containment.

## 6. Cross-Platform Isolation Matrix

| Capability | Linux (`linux_landlock` / `bwrap`) | Windows (`windows_job_restricted`) | macOS (`macos_seatbelt`) | Container (`docker`/`podman`) | `local-dev` (opt-in) |
| :--- | :--- | :--- | :--- | :--- | :--- |
| Filesystem confinement | Kernel Landlock v1–v5 / `bwrap` bind mount | Restricted Token + canonical path guard (AppContainer optional) | Seatbelt SBPL (`sandbox-exec`) | Read-only rootfs + single workspace mount | Path guard only (no kernel FS jail) |
| Process-tree hard kill | `setsid` + `kill(-pgid, SIGKILL)` | Job Object (`KILL_ON_JOB_CLOSE` + `TerminateJobObject`) | `setsid` + `kill(-pgid, SIGKILL)` | `--init` + `docker rm -f` | Process group / Job Object |
| Memory & PID limits | `RLIMIT_AS` + `RLIMIT_NPROC` + `RLIMIT_CPU` | Job Object `JOB_MEMORY` + `ACTIVE_PROCESS` | `RLIMIT_CPU` + `RLIMIT_NOFILE` + `RLIMIT_FSIZE` | `--memory`, `--cpus`, `--pids-limit` | Timeout + output cap |
| Syscall filtering | Seccomp-BPF denylist + `NO_NEW_PRIVS` | Restricted Token privilege drop | Seatbelt profile | `--cap-drop=ALL`, `no-new-privileges` | None |
| Network isolation (`none`) | `bwrap --unshare-net` (or container) | Firewall/container required for hard block | Seatbelt `(deny network*)` | `--network=none` | None (advisory URL guard only) |
| Secret env stripping | Yes (`env_clear` + allowlist) | Yes (`env_clear` + allowlist) | Yes (`env_clear` + allowlist) | Yes (explicit `-e` allowlist only) | Yes (`env_clear` + allowlist) |

## 7. Production Deployment Recommendations

1. Run `deepseek-worker` with `DEEPSEEK_SANDBOX_DEFAULT_BACKEND=auto` on Linux with Landlock + Bubblewrap or hardened Docker/Podman (`--network=none`, `--cap-drop=ALL`, `--read-only`).
2. Never enable `DEEPSEEK_SANDBOX_ALLOW_LOCAL_DEV=1` in shared or untrusted production environments.
3. For `deepseek-browser` in containers, prefer enabling user namespaces or attaching `packaging/browser/chromium-seccomp.json` (`security_opt: ["seccomp=packaging/browser/chromium-seccomp.json"]`) rather than `DEEPSEEK_BROWSER_NO_SANDBOX=1`.
4. Always run `deepseek-cli` against an authoritative `deepseekd` control store in production so leases, epochs, and `EFFECT_UNKNOWN` records survive supervisor restarts.
