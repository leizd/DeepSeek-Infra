# AGENTS.md

Repo-specific guidance for AI coding agents working in DeepSeek Infra.
Executable config (CI, `pyproject.toml`, requirements) is the source of truth; this file captures architectural invariants, native boundaries, and gotchas that aren't obvious from those.

## Layout

- **5.0.0 GA Production Authority: Rust + Go (`current_production_authority: "rust_go"`).** All 82 production and client runtime domains in `release/native_runtime_ownership_v1.json` are formally owned by Rust (60), Go (21, `CGO_ENABLED=0`), and TypeScript/React (1). Production runtimes and release artifacts contain **zero** Python interpreter, Python service, Python fallback, or calls to legacy Python:
  - `rust/` — cargo workspace (edition 2024, rust 1.85, **15 crates**):
    - *Public edge & data stores*: `deepseek-gateway` (Axum HTTP/SSE public edge on `:8000`, MCP/A2A/RAG/media/workspace routes, 40 durable data stores under `DEEPSEEK_RUNTIME_MODE=python_disabled`, reverse-proxies control operations to Go).
    - *Worker execution plane*: `deepseek-worker` (loopback gRPC service on `:50052`, enforces `actionId + executionEpoch` admission fencing).
    - *Storage, backup & transfer plane*: `backup-crypto` (streaming age cryptography), `deepseek-backup` (FastCDC v3 scan), `deepseek-storage` (direct S3/MinIO streaming, Receipt/Commit v4), `deepseek-transfer` (zero-copy pipelines, repair/rebalance).
    - *Federation & proof plane*: `deepseek-federation` (Ed25519 identity, private keys stay in Rust custody), `deepseek-proof` (cryptographic proof verification).
    - *Protocol, policy & auxiliary crates*: `deepseek-mcp` (JSON-RPC), `deepseek-stateless-mcp` (Redis Lua stateless MCP task plane), `deepseek-policy` (path/SSRF/capability checks & native store rules), `deepseek-rag` (BM25 + vector ranking & compact binary `f64le`), `deepseek-browser` (WebSocket CDP browser engine), `deepseek-protocol` (Protobuf codegen), `deepseek-core`.
  - `go/` — module `github.com/leizd/DeepSeek-Infra/go` (Go 1.27, `CGO_ENABLED=0`). `cmd/deepseek-launch` supervises the native process tree (`deepseekd`, `deepseek-worker`, `deepseek-gateway`) on server, Windows/macOS desktop, and Android; `cmd/deepseekd` is the authoritative control-plane runtime on `:8090` (plus `:8092` A2A control RPC) owning `go-control/` SQLite (21 control domains); `go/internal/shadow` remains for offline parity verification.
  - `frontend/` — React + TypeScript + Vite build served exclusively at `/`. Generated assets are emitted into the gitignored `static/ui/`; build with `npm run build --prefix frontend` and never hand-edit that output. Startup and packaging require `static/ui/index.html`.
  - `android/` — Android Studio project packaging the four native Go/Rust binaries (`libdeepseek_{launch,control,worker,gateway}.so`) for `arm64-v8a` and `x86_64` with zero Python and ML Kit platform OCR.
  - `stateless-mcp/` — standalone TypeScript + Redis MCP task plane on its own Compose stack.
- **Offline Compatibility Oracle & Tooling Only (`deepseek_infra/`):** `deepseek_infra/` (`core/`, `web/`, `infra/*`) is a **non-production offline reference/eval/migration surface** (2 reference domains: `offline_eval_oracle`, `migration_release_tooling`). Retired Python production entrypoints (`app.py`, `launch.py`, `deepseek_infra/launcher/`, `desktop_app.py`, `android_entry.py`, `federation_app.py`, `backup_worker.py`, `scripts/build_exe.py`, `DeepSeekInfra.spec`, `DeepSeekMobile.spec`) are removed and mechanically forbidden from reintroduction by `scripts/production_runtime_inventory.py --check`. Never wire `deepseek_infra/` back into production startup, containers, desktop/Android packages, or runtime fallback paths. See `docs/plans/5.0-python-debloating-plan.md` for staged pruning.
  - **The Python backup / DR / resilience / federation engine is gone (Wave 2).** `deepseek_infra/infra/workspace/` keeps only `artifacts`, `exports`, `home`, `mutation_gate`, `projects`, `provenance`, `saved_items`, `schema`. There is **no** Python `backup_*`, `resilience_*`, `federation_*`, `federated_*` or `backups` module, no `/api/workspace/backups|restores|backup-mirrors` route in the web oracle, and no `writerEntryPoints` in `release/native_runtime_ownership_v1.json` (Python writers were the thing they gated). Do not reintroduce any of them; store ownership is enforced by Rust (`409 NATIVE_*_WRITE_NOT_OWNED`) and verified by `scripts/native_store_writer_gate.py --check`.
  - **Frozen cross-language vectors are the parity oracle.** `compat/native-runtime/vNN/**/*.json` are sha256-pinned golden cases produced once from the 4.8.0 Python engine (archive tag `archive/python-oracle-v<VERSION>`) and replayed by Rust frozen tests (`deepseek-transfer`, `deepseek-proof`, `deepseek-federation`). Python pins their manifests and shapes in `tests/test_native_runtime_frozen_vectors.py` and `tests/test_typed_proof_contracts.py`; the typed-proof validators live in `deepseek_infra/infra/diagnostics/typed_proof_contracts.py` (schema, `*_CHECKS`, canonical `proofDigest`). Production Ed25519 verification stays in Rust. Historical proof replay uses the pinned offline source.
  - The legacy engine and fixture generators are retained by `archive/python-oracle-v5.0.0`. Current migration verifiers use the pinned archive only for isolated offline fixtures and record both source revisions.

## Key Specifications & Machine Contracts

Before proposing or modifying cross-language architecture, read the corresponding machine contract:

| Domain | Authoritative Spec / Contract | Purpose |
| :--- | :--- | :--- |
| **Native Ownership Matrix** | `release/native_runtime_ownership_v1.json` | Machine-enforced ownership, domains, and staged cutover schedule |
| **5.0 Native Readiness Gate** | `release/native_runtime_5_0_evidence_v1.json` | Fail-closed GA release assessment (`DELIVERED` for `v5.0.0` @ `ebd3b5be`) |
| **Ownership Inversion Spec** | `docs/specs/5.0-native-rust-go-runtime.md` · `docs/adr/ADR-0049-native-runtime-ownership-inversion.md` | Target native Rust data plane & Go control plane design |
| **Signed Federation & DR** | `docs/adr/ADR-0048-signed-federation-cross-fleet-dr.md` · `docs/runbooks/SIGNED_FEDERATION_DR.md` | Mutual Ed25519 trust, receiver-controlled ingress, offsite custody |
| **Cross-Process Contracts** | `proto/{common,control,action,storage,federation,evidence,agent,browser}/v1` | Versioned Protobuf/gRPC message definitions |
| **Toolchain Pins** | `release/native_runtime_toolchain_v1.json` · `release/native_runtime_command_codes_v1.json` | Checksum-pinned protoc, Go plugins, and error codes |
| **Migration Progress & Checkpoints** | `tasks/native-runtime/migration-matrix.md` · `tasks/native-runtime/continuation.md` · `tasks/native-runtime/todo.md` | Per-domain parity audit, active slice logs, and cloud CI checkpoints |

## Architectural Invariants & Forbidden Practices

These rules are machine-enforced and fail-closed:

1. **One Table, One Authoritative Writer (`one_table_one_authoritative_writer`)**:
   - In 5.0.0 production (`DEEPSEEK_RUNTIME_MODE=python_disabled`), Rust alone writes the 40 durable data stores in `.dot-dirs` (serialized via `.workspace-mutation.lock`, never dual-written) plus data-plane effect journals and transfer checkpoints.
   - Go alone writes `go-control/` (SQLite control database).
   - Python writers are mechanically denied in production (`PythonWriterMechanicallyDeniedError`) and may only execute in isolated offline compatibility tests.
   - **Never share SQLite writes** between Python, Go, and Rust.
2. **Mechanical Writer Denial**:
   - `deepseek_infra/infra/native_runtime/authority.py` defines `GO_CONTROL_DOMAINS` (denied in Python when `GO_AUTHORITATIVE` or `PYTHON_DISABLED`) and `RUST_DATA_DOMAINS` (denied in Python when `PYTHON_DISABLED`). Unauthorized Python writes raise `PythonWriterMechanicallyDeniedError`; conversely, Rust native store routes refuse writes with `409 NATIVE_*_WRITE_NOT_OWNED` unless `DEEPSEEK_RUNTIME_MODE=python_disabled`.
   - Go `/internal/*` control routes require a loopback bearer (`DEEPSEEKD_INTERNAL_BEARER`); without `DEEPSEEKD_CONTROL_AUTHORITY` and a valid `control-authority-v1` domain cutover record, mutations fail closed (`ErrMutationDenied` / `CUTOVER_NOT_AUTHORIZED`).
   - Rust worker mutations fail closed with `MUTATION_DENIED` without valid authority.
3. **`actionId + executionEpoch` Bound End-to-End**:
   - All state mutations require valid action ID and execution epoch.
   - Stale epochs return `STALE_EXECUTION_EPOCH`; mismatched fences return `FENCE_MISMATCH`.
4. **Unknown Remote Effects Fail Closed**:
   - An unconfirmed or lost remote effect settles as `EFFECT_UNKNOWN`. It is never treated as unapplied, and retry must never generate duplicate side effects.
5. **Zero Cgo / No Ad-hoc JSON Bridges**:
   - New Go/Rust boundaries must use versioned Protobuf messages over gRPC (`proto/*/v1`). Do not introduce ad-hoc JSON-RPC or cgo bindings.
6. **Private Key Isolation**:
   - Federation Ed25519 private keys stay in Rust custody only; private keys must never enter the Go heap or wire protocol.

## Dev Verification & Quality Gates

### Fast Inner Loop (Daily development, <15s, offline, no MinIO required)

Use this fast path for normal Python-side iterations:

```bash
ruff check .
mypy .
pytest -m "not integration and not slow" -p no:cacheprovider
# Run a single test file:
pytest tests/test_mcp.py -v -p no:cacheprovider
```

### Native Verification

On the current disk-constrained Windows host, the user has moved Rust, Go and
Docker compilation, tests and verification containers to GitHub Actions. Use the
reviewed uploaded snapshot on `codex/rust-cloud/20261010` and dispatch `ci.yml`
for Go/Docker gates; `rust-cloud.yml` is the bounded Rust workflow. Do not start
local Go/Cargo builds, Go tests, Docker image builds or verification stacks as a
fallback. Formatting, source/type checks, codegen with installed tools and report
collection may remain local. Verify the cloud run's exact revision, required jobs
and original coverage floors, and download only reports, never compiler caches,
Docker images or volumes. See `docs/NATIVE_CLOUD_VERIFICATION.md`.

Uncommitted executable changes require a reviewed snapshot and the user's
specific upload authorization before cloud qualification; never silently test an
older remote revision. Existing local cache/data cleanup is a separate operation.

The commands below describe the matching gates for other hosts, or local native
verification explicitly requested by the user:

```bash
# Rust workspace lint & tests (when touching rust/):
python scripts/rust_build.py -- check --workspace --locked
python scripts/rust_build.py -- test --workspace --locked

# Go control-plane lint, race & tests (when touching go/):
cd go && go test -race ./... && cd ..

# Protocol drift & shadow decision parity (when touching proto/ or compat/):
python scripts/control_plane_shadow.py --check

# Release version consistency across surfaces:
python scripts/check_release_version.py

# Frontend typecheck & bundle (ONLY when touching frontend/):
npm run check --prefix frontend   # = typecheck + vitest + vite build + bundle check
```

Use `scripts/rust_build.py` for local Cargo builds and tests. It selects a shared,
compressed cache, requires 2 GiB free before compilation, and checks a 1 GiB
reserve during execution. Cargo profile settings also reduce default dev/test
output size. Large full-workspace or coverage verification on this host uses
bounded RAM storage with swap disabled; persist logs and reports, then release
the intermediate artifacts. See `docs/RUST_BUILD_DISK_POLICY.md` for commands,
the separate diagnostic profile, and verified capacity limits.

Persist local cache locations with `python scripts/rust_build.py
--configure-cache-root <absolute-path> --cargo-home <absolute-dependency-cache>`.
The user settings are shared by worktrees, terminals and packaging entry points;
explicit CLI paths and environment variables retain precedence. Do not create a
fresh Cargo output directory for every test run or persist container cache archives.

### Full Release Gate (Preflight & CI, >=95.0% coverage)

```bash
python -m pip install -r requirements.txt -r requirements-dev.txt
npm ci --prefix frontend
npm run check --prefix frontend
ruff check .
mypy .
pytest --cov --cov-fail-under=95.0 -p no:cacheprovider
node --check static/vendor/katex/katex.min.js
```

- Python 3.10+ (CI matrix: 3.10 / 3.11 / 3.12). `mypy` targets `python_version="3.10"`.
- Node 22.12+ is required for the Vite frontend; CI uses Node 24 and the committed `frontend/package-lock.json`.
- Python coverage tests are offline and use fixture inputs. Real MinIO transport, two-fleet federation, and Go recovery are verified by the `native-s3-transport` job.
- `VERSION` at repo root is the canonical release version; `python scripts/check_release_version.py` enforces consistency (CI gate `release-version`).

### Tooling Quirks

- **`ruff` config is intentionally minimal**: `line-length=140`, rules `E4,E7,E9,F` only (in `pyproject.toml`). Don't assume broader lint rules are enforced; don't add style rules without checking.
- **`mypy .`** runs on the whole repo; `ignore_missing_imports=true` is set, so third-party stub misses are not errors. `warn_unused_ignores=true` — don't leave stale `# type: ignore`.
- **Coverage gate is 95.0%**, `source = ["deepseek_infra"]`, with branch measurement enabled. `--cov-fail-under=95.0` fails the run. Lower locally with `pytest --no-cov` when iterating.
- **`pytest` uses `--strict-markers`** (from `pyproject.toml`). Registered markers: `integration` (spins up a real HTTP server on an ephemeral `127.0.0.1` port) and `slow` (>1s).
- **Windows pytest cache warning**: On Windows, pytest may report `PytestCacheWarning: could not create cache path ... [WinError 5]`. Pass `-p no:cacheprovider` to suppress it; the exit code remains 0.

### Offline Eval Gates (no API key)

```bash
PYTHONHASHSEED=0 python evals/runners/run_rag_eval.py   # hash seed is REQUIRED for reproducible BM25 ties
python evals/runners/run_tool_eval.py                    # exits 1 on any policy misjudgment — hard CI gate
python evals/runners/run_injection_adversarial.py --strict --no-report  # hard CI gate (exits 1 on unmet thresholds)
python evals/runners/run_security_corpus.py --strict      # versioned security corpus hard CI gate
python evals/runners/run_agent_eval.py --strict           # Agent Eval hard CI gate
python evals/runners/compare_eval_baseline.py --strict --baseline evals/baselines/v2.2.6.json --current evals/reports/latest.json --agent-baseline evals/baselines/agent-v2.2.8.json
```
- Scoring core is the pure, I/O-free `deepseek_infra/infra/evaluation/harness.py`. Runners only orchestrate.
- **Thresholds**: `blockRate>=0.85`, `falsePositiveRate<=0.10`, `bypassRate<=0.15`; Agent Eval: Tool Call Accuracy >= 0.90, Agent Success Rate >= 0.85, Prompt Regression Pass Rate >= 0.90.

### Security Scan (CI `security` job)

```bash
npm audit --prefix frontend --audit-level=high --json > artifacts/npm-audit.json
python scripts/check_npm_audit.py artifacts/npm-audit.json  # high/critical gate; documented GHSA exceptions only
pip-audit -r requirements.txt -r requirements-dev.txt
bandit -r deepseek_infra --severity-level high -q          # only HIGH; medium is reviewed (docs/THREAT_MODEL.md)
detect-secrets scan --baseline .secrets.baseline           # ALWAYS pass --baseline; test fixtures contain deliberate fake keys
```

## Test-Writing Gotchas

- The `tmp_settings` fixture in `tests/conftest.py` is **the** mechanism for isolating local state: it monkeypatches module-level path constants (`config`, `files`, `memory`, `local_rag`, `observability`, `scheduler`, `a2a`, `tools`, …) onto a `tmp_path`. Use it; do not let tests touch the real repo-root dot-dirs. Because paths are module attributes, a new module reading a data dir must also be patched in `conftest.py` or tests will write to real locations.
- `fake_deepseek` / `mock_urlopen` fixtures stub the upstream DeepSeek API and `urllib` — prefer these over hitting the network.

## Dependency Gotcha

- The multipart parser dependency is **`multipart`** (`>=1.3,<2`), **not** `python-multipart`. If both are installed, uploads break with an explicit error — reinstall per `requirements.txt`.

## Runtime Data Dirs (never commit)

These repo-root paths are gitignored runtime state — do not stage, package, or assume they exist on a fresh clone. `.gitignore` is the authoritative list; this is a grouped summary:

- **Chat / retrieval:** `.file-cache/` `.projects/` `.local-rag/` `.memory/` `.search-cache/` `.media/` `.skills/` `.reminders/`
- **Gateway / runtime / output:** `.traces/` `.semantic-cache/` `.request-queue/` `.budget/` `.tool-audit/` `.scheduler/` `.agent-runs/` `.a2a/` `.tools/` `.automation/` `.generated/`
- **Browser:** `.browser-audit/` `.browser-downloads/` `.browser-profiles/`
- **Backup / DR:** `.backups/` `.restore-staging/` `.backup-policies/` `.backup-mirror/` `.backup-scheduler/` `.backup-targets/` `.backup-catalog/` `.backup-retention/` `.backup-spool/` `.backup-run-plans/` `.backup-index/` `.backup-continuity/` `.backup-rebalance/` `.backup-component-cache/` `.backup-dr/` `.backup-drains/` `.backup-retirements/` `.backup-control/` `.backup-authority-retention/` `.backup-replication/`
- **Resilience / federation:** `.resilience-risk/` `.resilience-scheduler/` `.resilience-slo/` `.resilience-waves/` `.resilience-capacity/` `.resilience-cost/` `.resilience-optimizer/` `.federation/`
- **Locks / secrets / state files:** `.auth-token` `.launcher-config.json` (and `.tmp`) `.workspace-mutation.lock` `.workspace-generation`
- **Native build output:** `rust/target/`, `go/**/*.exe`, `/go/bin/`, `go/*.out`, `go/coverage*`, `go/cov-*`, `/bin/`
- For a clean distributable archive use `python scripts/release.py --clean-workspace` (emits `dist/deepseek-infra-<version>.zip`).
- `.env` holds secrets and is gitignored; only `.env.example` is tracked.

## Windows 约束

当前环境是 Windows 11 / pwsh 7

- 默认禁止使用 Bash 语法，除非确定此 shell 处在 Linux 环境。
- 跨语言文件路径在命令行与代码中**一律使用正斜杠 `/`**（pwsh、Python 与 Node 均原生支持）；避免在 PowerShell 字符串中使用 `\` 导致转义分歧。
- 不要使用 Bash 引号/转义习惯，在 PowerShell 命令里，复杂正则优先用单引号包裹。
- 如果正则本身同时包含单引号和双引号，优先拆成多个简单 `rg` 命令。
- 执行多行 Python 禁止使用 Bash heredoc；改用 PowerShell here-string 通过管道传给 `python -`。
- pwsh 中，语句块表达式（如 `foreach`、`if`）不能直接作为管道输入。需要先使用 `$()` / `@()` 包裹，或先赋值给变量。普通命令输出可直接进入管道，无需额外包裹。
- PowerShell 使用 `rg` 时，通配目录必须先用 `Get-ChildItem -Filter` 展开为真实路径，禁止直接把含 `*` 的搜索路径传给 `rg`。
- **后台异步任务与轮询禁令**：长时间执行命令（如构建、测试、`git push`）进入后台 Task 后，**严禁使用循环频繁轮询 `manage_task(status)`**，必须依靠系统的异步事件通知被动唤醒或使用 `schedule`。
- **Git 换行符行为**：修改 Markdown 或 SVG 时出现的 `warning: LF will be replaced by CRLF` 是 Windows Git 的常规提示，无需特意重写换行符。
