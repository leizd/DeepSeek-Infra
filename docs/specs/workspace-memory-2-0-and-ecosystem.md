# Specification: Workspace & Memory 2.0 and Developer Ecosystem

<!-- docs-language-switcher:start -->
[中文](../../README.md) / [English](../../README.en.md)
<!-- docs-language-switcher:end -->

- Status: Implementing (v5.0.0 native line)
- Architecture Decision: [ADR-0052](../adr/ADR-0052-workspace-memory-2-0-and-ecosystem.md)
- Frontend Boundaries: [Frontend Modules](../FRONTEND_MODULES.md)
- Federation Security Invariants: [Signed Federation & DR Runbook](../runbooks/SIGNED_FEDERATION_DR.md)

## 1. Scope & Deliverables

| Workstream | Artifact / Module | Key Capabilities |
| :--- | :--- | :--- |
| **Memory 2.0 Engine** | `rust/crates/deepseek-policy/src/memory_graph.rs`, `rust/crates/deepseek-gateway/src/data_routes.rs` | Offline deterministic entity & triple extraction (EN/ZH), exponential temporal decay, multi-class conflict detection, superseding provenance & traceback APIs |
| **Federation & Eval APIs** | `rust/crates/deepseek-gateway/src/federation_topology_routes.rs`, `eval_dashboard_routes.rs` | Key-isolated Fleet peer trust & topology API (ADR-0048 state machine, no TOFU); read-only Eval/Benchmark baseline & trend aggregation API |
| **Workbench Visual UI** | `frontend/src/features/{memory,agent-run,automation,federation,eval-dashboard}/` | Interactive SVG Memory Knowledge Graph + Traceback + Conflict Center; Agent DAG Composer & per-node rerun; Automation Trigger->Condition->Action Studio; Fleet Federation Topology & Pairing; Eval Comparison Dashboard |
| **30s Distribution** | `packaging/{homebrew,winget,scoop}/`, `.github/workflows/release-distribution.yml`, `scripts/generate_distribution_manifests.mjs`, `docs/DISTRIBUTION.md` | One-click Homebrew, Winget, Scoop, multi-arch GHCR, and Android APK release manifests & automation |
| **Reusable SDKs** | `rust/crates/deepseek-taint-firewall/`, `go/pkg/durableagent/`, `sdks/durable-agent-ts/` | Standalone embeddable Context Taint Firewall Rust crate; Go & TypeScript Durable Agent SDKs with SSE cursor replay and epoch fencing |
| **Adoption Assets** | `docs/blog/5.0-native-architecture-evolution.md`, `docs/demo/5.0-e2e-demo-storyboard.md`, `scripts/record_e2e_demo.mjs` | Verified v2->v5 architecture evolution deep dive and reproducible Playwright E2E demo recorder |

## 2. Memory 2.0 Data & HTTP Contract

### 2.1 Temporal Decay Model

Each memory record `m` has base confidence `c in [0.05, 1.0]` (default `0.9`), category half-life `H(category)`:

- `todo`: `14` days
- `project`: `60` days
- `fact`: `90` days
- `summary`: `45` days
- `preference`: `180` days
- `instruction`: `365` days
- `artifact_ref`: `120` days

Decay factor and effective score:

- If `expiresAt` is in the past: `decayFactor = 0.0`, `effectiveStrength = 0.0`, `tier = "expired"`.
- Else if `pinned == true`: `decayFactor = 1.0`, `effectiveStrength = max(c, 0.95)`, `tier = "pinned"`.
- Else: `ageDays = max(0, (now - referenceTs) / 86400)`, `decayFactor = 0.5^(ageDays / H)`, `reinforcementBoost = min(0.15, 0.03 * accessCount)`, `effectiveStrength = clamp(c * decayFactor + reinforcementBoost, 0.0, 1.0)`.
- Tier classification: `>= 0.75 -> "fresh"`, `>= 0.45 -> "active"`, `>= 0.20 -> "fading"`, `< 0.20 -> "stale"`.

### 2.2 Additive Memory Graph Endpoints

- `GET /api/memory/graph?scope=&includeDecayed=true`: projects & returns `{ ok, schemaVersion, generatedAt, summary, nodes, edges, triples, conflicts, memories }`. Read-only; never creates `.memory/` when absent.
- `POST /api/memory/graph/rebuild`: fenced by `memory_store` write ownership (`DEEPSEEK_RUNTIME_MODE=python_disabled`), persists `.memory/graph.json` with deterministic entity/triple/conflict extraction while preserving existing manual `supersedes` and `dismissedConflictIds` metadata.
- `POST /api/memory/graph/conflicts/resolve`: accepts `{ conflictId, strategy, keepMemoryId, replaceIds?, mergedContent? }`; applies atomic resolution against `.memory/memories.json` and records a `supersedes` provenance edge in `.memory/graph.json`.
- `GET /api/memory/:memory_id/traceback`: returns full explainable provenance for one memory: decay math terms, extracted entities & triples, source provenance ref, conflicting peers, and superseding/superseded chain.

## 3. Federation Topology & Pairing Contract (ADR-0048 Compliant)

- `GET /api/workspace/federation/topology`: read-only aggregation of local public fleet identity (`.federation/public-identity.json` if configured, or synthetic uninitialized descriptor with `configured: false`), pinned peers (`.federation/peers.json`), `build_federation_snapshot("local")` wire compatibility, and DR readiness summary.
- `POST /api/workspace/federation/peers`: pins a peer into `.federation/peers.json`. Enforces:
  - `expectedRootFingerprint` mandatory (SHA-256 hex `>= 16` chars); missing returns `400 FEDERATION_PEER_ROOT_PIN_REQUIRED`.
  - Duplicate `fleetId` with different root fingerprint returns `409 FEDERATION_FLEET_IDENTITY_COLLISION`.
  - Mandatory `failureDomainMetadata` (`provider`, `region`, `jurisdiction`, `siteClass`).
  - Rejects any payload key containing secret fragments (`privatekey`, `secret`, `passphrase`, `ageidentity`, `token`, `credential`).
- `POST /api/workspace/federation/peers/:fleet_id/transition`: validates ADR-0048 transitions:
  - `verify`: `PENDING -> VERIFIED` (requires `observedRootFingerprint == expectedRootFingerprint`, otherwise `409 FEDERATION_FINGERPRINT_MISMATCH`).
  - `activate`: `VERIFIED -> ACTIVE`.
  - `suspend`: `ACTIVE | VERIFIED -> SUSPENDED`.
  - `revoke`: `* -> REVOKED` (terminal).
  - `resume`: `SUSPENDED -> ACTIVE`.

## 4. Eval & Benchmark Dashboard Contract

- `GET /api/eval/dashboard`: read-only scan of `evals/reports/` and `evals/baselines/` returning:
  - Latest suite summary (`latest.json`: RAG, Tool Policy, Injection Adversarial)
  - Baseline comparison checks (`baseline-compare-latest.json`)
  - Agent eval summary (`agent-latest.json`)
  - Security corpus summary (`security-latest.json`)
  - Historical version trends parsed from `skills-v*.json`, `media-v*.json`, `browser-v*.json`, `automation-v*.json`

## 5. Frontend Bundle & Accessibility Constraints

- New Workspace features (`automation`, `federation`, `eval-dashboard`) MUST be registered as dynamic entries in `workspaceFeatureRegistry.ts`, `frontend/vite.config.ts`, `scripts/check_frontend_bundle.py`, and `tests/test_frontend_bundle_contract.py`.
- Each optional JS chunk MUST stay `<= 90,000` bytes; initial entry `<= 390,000` bytes; initial CSS `<= 28,000` bytes.
- Every drawer supports `Escape` close, focus management, ARIA roles (`dialog`, `tablist`, `tab`, `tabpanel`), keyboard tab navigation, and responsive layouts (`320px` to `1440px`).
