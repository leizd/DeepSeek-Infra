# Durable Coding & Computer-Use Agent Runtime

<!-- docs-language-switcher:start -->
[中文](../README.md) / [English](../README.en.md)
<!-- docs-language-switcher:end -->

This guide documents the **Durable Coding & Computer-Use Agent Runtime** introduced by [ADR-0051](adr/ADR-0051-durable-coding-computer-use-runtime.md) and [the runtime specification](specs/durable-coding-computer-use-runtime.md).

## Architecture Summary

The runtime builds directly on DeepSeek Infra's zero-Python Go control plane (`deepseekd`) and Rust execution/security plane (`deepseek-worker`, `deepseek-browser`, `deepseek-gateway`, `deepseek-policy`, `deepseek-cli`):

1. **Authoritative Control & Lease Fencing (`deepseekd`, `deepseek.agent.v1.CodingSessionControl`)**:
   - Binds coding agent tool actions to `action_journal` (`ActionFence = actionId + executionEpoch`), resource leases, and fail-closed `EFFECT_UNKNOWN` reconciliation.
   - Enforces loopback bearer auth, authoritative process mode, and `control-authority-v1` domain cutover before accepting any write.
2. **Durable Event-Sourced Coding Loop (`deepseek-cli` + `/api/coding/*`)**:
   - Persists append-only, secret-redacted `events.jsonl` plus atomic periodic `snapshot.json` under `.agent-runs/coding/<run_id>/`.
   - Recovers cleanly across `SIGKILL`/restarts (tolerates truncated trailing JSONL lines, skips already-settled `tool_call_id`s, blocks blind retries on unresolved `EFFECT_UNKNOWN`).
   - Isolates edits and tests in per-run Git worktrees (`deepseek/run-<run_id>`).
   - Scans untrusted file, command, and browser outputs via the Context Taint Firewall (`deepseek-policy::context_taint`), escalating subsequent mutating calls to explicit approval even under `--approval-mode auto-all`.
3. **Pluggable OS-Level Execution Sandbox (`deepseek-worker`, `deepseek.action.v1.SandboxWorker`)**:
   - Linux: Landlock ABI v1–v5 + Seccomp-BPF denylist + `PR_SET_NO_NEW_PRIVS` + `setrlimit` + process-group kill, plus Bubblewrap (`bwrap`).
   - Windows: Job Object (`CREATE_SUSPENDED` atomic assignment, `KILL_ON_JOB_CLOSE`, active process & memory limits) + Restricted Token probe.
   - macOS: Seatbelt (`sandbox-exec` generated SBPL profiles) + process-group kill.
   - Optional hardened container (`docker`/`podman` with `--network=none --read-only --cap-drop=ALL --security-opt=no-new-privileges:true`) and MicroVM probe.
   - Never silently downgrades to `local_dev`; records executions in durable SQLite `sandbox-effects.sqlite3` (`EFFECT_UNKNOWN` on crash).
4. **Productized Computer-Use Plane (`deepseek-browser` + `/api/computer-use/*`)**:
   - Resolves ADR-0050's non-root container Chromium sandbox policy via runtime userns/`/dev/shm` probing and `packaging/browser/chromium-seccomp.json` (wired in `docker-compose.native.yml`).
   - Adds `GetAccessibilityTree`, `CaptureAnnotatedView` (Set-of-Mark PNG + element ref map with zero DOM overlay residue), `ClickRef`, `TypeRef`, `ClickAt`, `PressKey`, and `WaitForSelector`.
   - Enforces `browser_safety` SSRF/private-host denial, password/high-risk confirmation, and `UNTRUSTED_BROWSER` taint escalation on `/api/computer-use/*`.

## `deepseek-cli` Usage

```bash
# Inspect host OS sandbox capabilities
deepseek-cli sandbox-probe

# Start a durable coding session (isolated in a Git worktree)
deepseek-cli run "Fix failing unit test in parser" --workspace . --worktree --approval-mode interactive

# Approve or deny a pending mutating tool call
deepseek-cli approve <run_id> --actor alice
deepseek-cli approve <run_id> --deny --actor alice

# Resume after approval or process crash without duplicating settled tools
deepseek-cli resume <run_id> --workspace .

# Explicitly reconcile an EFFECT_UNKNOWN tool action before resuming
deepseek-cli reconcile <run_id> <tool_call_id> --outcome succeeded --actor alice --summary "verified on disk"

# Inspect run status or single-source Trace timeline
deepseek-cli status <run_id>
deepseek-cli trace <run_id>

# Manage isolated Git worktrees
deepseek-cli worktree create <run_id> --workspace . --base-ref HEAD
deepseek-cli worktree status <run_id> --workspace .
deepseek-cli worktree diff <run_id> --workspace .
deepseek-cli worktree remove <run_id> --workspace .

# Start the Headless Coding Agent HTTP + SSE Daemon (loopback by default)
deepseek-cli daemon --listen 127.0.0.1:8095 --workspace .

# Run the native offline Coding + Sandbox Security + Computer-Use eval suites
deepseek-cli eval --suite all --strict --out artifacts/coding-eval-report.json
```

## HTTP + SSE APIs

- **Coding Agent (`/api/coding/*`, served by both `deepseek-gateway` and `deepseek-cli daemon`)**:
  - `GET /api/coding/sandbox/probe`
  - `GET /api/coding/sessions` / `POST /api/coding/sessions`
  - `GET /api/coding/sessions/{run_id}`
  - `GET /api/coding/sessions/{run_id}/events?afterSeq=0` (SSE stream)
  - `POST /api/coding/sessions/{run_id}/approve`
  - `POST /api/coding/sessions/{run_id}/reconcile`
  - `POST /api/coding/sessions/{run_id}/cancel`
  - `GET /api/coding/sessions/{run_id}/trace`
- **Computer-Use (`/api/computer-use/*`, served by `deepseek-gateway`)**:
  - `GET /api/computer-use/status`
  - `POST /api/computer-use/sessions/{session_id}/ax-tree`
  - `POST /api/computer-use/sessions/{session_id}/observe`
  - `POST /api/computer-use/sessions/{session_id}/act`

## Security & Threat Model

See [THREAT_MODEL_AGENT_SANDBOX.md](THREAT_MODEL_AGENT_SANDBOX.md) for the complete trust boundary and attack-surface analysis covering path traversal, symlink escapes, SSRF/metadata blocking, secret env stripping, output redaction, indirect prompt injection taint escalation, and non-root Chromium container confinement.
