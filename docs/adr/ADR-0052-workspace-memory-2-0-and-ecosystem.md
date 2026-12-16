# ADR-0052: Workspace & Memory 2.0, Visual Workbench, Distribution & Reusable SDKs

<!-- docs-language-switcher:start -->
[中文](../../README.md) / [English](../../README.en.md)
<!-- docs-language-switcher:end -->

- Status: Accepted
- Date: 2026-12-16
- Applies to: `deepseek-policy`, `deepseek-gateway`, `deepseek-taint-firewall`, `frontend/`, `go/pkg/durableagent`, `sdks/durable-agent-ts`, `packaging/`, and `.github/workflows/`
- Related:
  - [ADR-0048: Signed Federation & Cross-Fleet DR](ADR-0048-signed-federation-cross-fleet-dr.md)
  - [ADR-0049: Native Runtime Ownership Inversion](ADR-0049-native-runtime-ownership-inversion.md)
  - [ADR-0051: Durable Coding & Computer-Use Agent Runtime](ADR-0051-durable-coding-computer-use-runtime.md)
  - [Specification: Workspace & Memory 2.0 and Developer Ecosystem](../specs/workspace-memory-2-0-and-ecosystem.md)

## Context

DeepSeek Infra v5.0.0 completed the zero-Python Rust + Go native production ownership inversion across all 82 production and client domains, and ADR-0051 added the durable Coding & Computer-Use Agent runtime. While the engine and control invariants are production-hardened, adoption and day-to-day operability face four concrete gaps:

1. **Flat memory without temporal evolution or structured provenance**: `.memory/memories.json` stores flat entries with 4 legacy categories and 5 regex preference conflict keys. There is no structured entity/fact graph, no time-decay scoring, no general triple/negation conflict detector, and no explainable traceback showing why a memory is trusted, how decayed it is, or what it superseded.
2. **Backend power hidden behind minimal UI**: The native gateway already exposes durable Agent Runs with DAG plans and single-node reruns, full Automation CRUD/templates/simulation/execution, Resilience/Federation readiness & peer trust invariants, and versioned Eval/Benchmark reports—yet the workbench UI exposes only a flat 75-line memory list, a 4-row plan editor, and the MCP/A2A interop drawer.
3. **High onboarding friction**: Users must clone and manually build or configure containers instead of installing the zero-Python native binaries in 30 seconds via Homebrew, Winget, Scoop, multi-arch GHCR images, or a GitHub-released Android APK.
4. **High-value internal modules locked inside the monorepo**: Battle-tested primitives—specifically the Context Taint Tracking & Prompt Injection Firewall (`deepseek-policy::context_taint`) and the fenced Durable Agent Run protocol—cannot be embedded by external Rust, Go, or TypeScript developers without taking on the entire runtime.

At the same time, all existing repository gates remain binding:

- `one_table_one_authoritative_writer` and `DEEPSEEK_RUNTIME_MODE=python_disabled` native write gates.
- Zero private keys (Ed25519 federation roots/signers, Age recovery identities) in HTTP payloads, Go heap, or frontend state.
- Frontend bundle budgets (`scripts/check_frontend_bundle.py`): initial JS `<= 390,000` bytes, initial CSS `<= 28,000` bytes, every lazy Workspace feature chunk `<= 90,000` bytes, and Paper Editorial visual consistency.
- Zero Python in production runtimes and `< 20,000` offline Python toolkit lines (`scripts/production_runtime_inventory.py --check`).
- Zero new third-party crates in `rust/Cargo.lock` or third-party runtime dependencies in `frontend/package.json`.

## Decision

### 1. Memory 2.0 Structured Knowledge Graph Engine (Backward-Compatible Rust Projection + Sidecar Store)

- Keep `.memory/memories.json` as the canonical backward-compatible memory record list so every existing memory parity probe and backup archive remains intact.
- Add `deepseek-policy::memory_graph` to deterministically extract structured entities (`person`, `project`, `technology`, `tool`, `preference`, `task`, `organization`, `location`, `concept`) and `(subject, predicate, object, polarity)` fact triples offline (bilingual Chinese + English patterns), compute exponential temporal decay (`strength = confidence * 0.5^(age_days / half_life_days)` with category-specific half-lives, pin immunity, and expiry clamp), detect three classes of conflicts (legacy preference/project keys, functional-predicate value contradictions, and polarity contradictions), and record explainable provenance and superseding edges in `.memory/graph.json` under the same `memory_store` native write gate and `.workspace-mutation.lock` fence.
- Expose additive gateway routes: `GET /api/memory/graph`, `POST /api/memory/graph/rebuild`, `POST /api/memory/graph/conflicts/resolve`, and `GET /api/memory/:memory_id/traceback`.

### 2. Interactive Visual Workbench Upgrades (Zero Heavy Frontend Dependencies)

- Preserve the Paper Editorial design language (`--paper`, `--ink`, `--green`, `--hl`, `--quote`, zero border-radius) and build all graphs, DAGs, pipelines, topology maps, and trend charts with lightweight, accessible SVG + HTML React components—adding zero third-party npm dependencies.
- Upgrade existing surfaces:
  - **Memory 2.0 Studio** (`frontend/src/features/memory/`): tabbed List+Decay view (add/filter/pin/decay bars), Interactive Knowledge Graph with 1-hop neighborhood highlight & Explainable Traceback inspector, and Conflict Resolution center.
  - **Agent DAG Orchestrator & Single-Node Rerun** (`frontend/src/features/agent-run/`): visual topological DAG dependency editor in `AgentPlanEditor` and live DAG execution strip with direct per-node rerun actions in `AgentTimeline`.
- Add three demand-loaded Workspace feature drawers (each isolated in `workspaceFeatureRegistry.ts` with deferred CSS and strictly `<= 90 KB` per chunk):
  - **Automation Flow Studio** (`frontend/src/features/automation/`): Trigger -> Condition -> Action visual pipeline, built-in template instantiation, dry-run simulation, manual execution, enable/disable, and run history with single-run rerun.
  - **Fleet & Federation Topology Console** (`frontend/src/features/federation/`): interactive Fleet + failure-domain + A2A peer topology map and ADR-0048 out-of-band pairing console enforcing mandatory `expectedRootFingerprint` pinning (no TOFU), explicit `PENDING -> VERIFIED -> ACTIVE -> SUSPENDED -> REVOKED` transitions, and strict private-key isolation.
  - **Eval & Benchmark Comparison Dashboard** (`frontend/src/features/eval-dashboard/`): unified view over `GET /api/eval/dashboard` (reading `evals/reports/*.json` & baselines), baseline-vs-current delta tables, SVG multi-version trend curves, and live offline RAG recall evaluation (`POST /api/rag/eval`).

### 3. 30-Second Native Distribution Channels

- Ship version-synchronized (`5.0.0`) zero-Python package definitions under `packaging/`:
  - Homebrew Formula (`packaging/homebrew/deepseek-infra.rb`) with `brew services` support.
  - Winget v1.6 manifests (`packaging/winget/manifests/l/leizd/DeepSeekInfra/5.0.0/`).
  - Scoop portable manifest (`packaging/scoop/deepseek-infra.json`).
- Add `.github/workflows/release-distribution.yml` and `scripts/generate_distribution_manifests.mjs` (Node.js, zero Python toolkit lines) to publish multi-arch GHCR images (`linux/amd64`, `linux/arm64`), native desktop/server archives, Android APKs, and checksum-pinned manifests on tagged releases.

### 4. Standalone Reusable SDKs & Open-Source Adoption Assets

- Extract the zero-I/O Context Taint Tracking & Prompt Injection Firewall core into a standalone Rust workspace crate `rust/crates/deepseek-taint-firewall/` (depending solely on `regex`, `serde`, `serde_json` already pinned in `rust/Cargo.lock`) with a clean builder API, documentation, and runnable example, while `deepseek-policy::context_taint` reuses its core pattern/scanner tables without breaking any parity probe.
- Ship zero-external-dependency **Durable Agent SDKs** for Go (`go/pkg/durableagent`) and TypeScript (`sdks/durable-agent-ts`) wrapping durable Agent Runs, DAG plans, single-node reruns, cursor-resumable SSE streams, and `executionEpoch` fences.
- Publish the verified 5.0 architecture evolution article (`docs/blog/5.0-native-architecture-evolution.md`) and a reproducible Playwright E2E demo recorder & storyboard (`scripts/record_e2e_demo.mjs`, `docs/demo/5.0-e2e-demo-storyboard.md`).

## Consequences

- **Zero lockfile/dependency bloat**: `deepseek-taint-firewall` reuses already-locked workspace crates; the Go and TypeScript SDKs and all 5 frontend visualizations add zero runtime third-party packages.
- **Strict compatibility**: Existing `.memory/memories.json`, `/api/memory`, `/api/agent-runs`, `/api/automation`, and `/api/workspace/resilience/federation` contracts remain 100% additive and backward-compatible.
- **Verifiable delivery**: Frontend typecheck, Vitest suites, bundle budget check, TypeScript SDK tests, Python static/inventory/link/version checks, `rustfmt`, and `gofmt` run locally; Rust/Go compilation and test execution qualify on GitHub Actions per host policy.
