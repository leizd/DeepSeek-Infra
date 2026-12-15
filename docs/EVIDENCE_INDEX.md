# Release Evidence Index

<!-- docs-language-switcher:start -->
[中文](../README.md) / [English](../README.en.md)
<!-- docs-language-switcher:end -->


Applicable version: v5.0.0.

## 5.0.0 native Rust/Go release evidence

The ownership inventory assigns all 82 production and client domains to Rust, Go and TypeScript. The GA assessment reports `DELIVERED` for `v5.0.0` at `ebd3b5be` (15/15 gates, 7/7 zero-Python measurements, 0 blockers); all four workflows passed and 6/6 platform packages, including physical Android `arm64-v8a`, were verified. Exact-head GA artifacts live under `release/native-runtime-evidence-5.0/ga-v5.0.0/`. A later candidate qualifies with its own source revision, required CI, desktop and Android evidence, physical `arm64-v8a` device result and package checksums. [Ownership](../release/native_runtime_ownership_v1.json) · [GA assessment](../release/native_runtime_5_0_evidence_v1.json) · [5.0.0 release notes](releases/5.0.0.md)

| Evidence | Current entry |
| --- | --- |
| Native transport and recovery | `native-s3-transport` on real MinIO, including two-fleet signed federation and Go recovery |
| Native Docker, coverage and protocol parity | Main `ci.yml`, including evidence assembly and release package validation |
| Rust workspace and processes | `rust-cloud.yml` and its source-bound checks and coverage artifacts |
| Windows and Android | Platform workflow reports, with separate physical Android qualification |
| Offline references and evals | `evals/runners/run_offline_eval_suite.py`, security corpus and frozen protocol fixtures |

[Cloud reports](NATIVE_CLOUD_VERIFICATION.md) · [Release checklist](RELEASE_CHECKLIST.md) · [Evidence collector](../scripts/collect_native_cloud_evidence.py)

## Historical evidence

The following release evidence is retained at its original source revision. Replay its commands from the [pinned archive](../scripts/archive/README.md).

<details>
<summary>Earlier evidence contracts and reports</summary>

## 4.8.0 signed federation evidence boundary (candidate complete)

> Historical qualification record: 4.8.0 has since been released and 5.0.0 is the current GA. The candidate-evidence statements and the 4.7.6 baseline references below describe the 4.8.0 qualification point. The Python `storage-control-plane-minio-e2e` producer, its runner scripts and its Python test suites were archived in Wave 2 ([`archive/python-oracle-v5.0.0`](../scripts/archive/README.md)); the current native replacement is the `native-s3-transport` CI job.
Gate A now has provider-backed proof of immutable schedule identity, renewable
schedule/wave leases, and real two-process SIGKILL takeover with higher epochs and
one underlying MinIO effect. Federation writes were introduced only after that
barrier.

The `storage-control-plane-minio-e2e` producer owns three new exact
`evidence-proof-v2` artifacts:

- `docs/evidence/federation-trust-proof-v5.0.0.json` — 15 trust/identity/
  readiness/challenge checks, scenario
  `real-two-fleet-four-minio-signed-federation-trust`;
- `docs/evidence/federated-replica-proof-v5.0.0.json` — 37 ingress/transfer/
  Receipt/Commit/runtime checks, scenario
  `real-two-fleet-four-minio-signed-federation-replica`;
- `docs/evidence/federated-dr-proof-v5.0.0.json` — 10 custody/production restore/
  cleanup checks, scenario `real-two-fleet-four-minio-signed-federation-dr`.

The source scenario launches separate Fleet A and B roots, Authorities, SQLite
journals, HTTP processes, and storage principals. Federation uses four logical
provider-backed MinIO targets A1/A2/B1/B2. The shared producer starts a fifth
legacy MinIO target for existing single-Fleet scenarios; it is not counted as a
Federation replica. Actual cross-auth attempts prove that neither Fleet's
long-lived principal can access the other Fleet's MinIO domain.

The proof binds real randomized-Age Backup, operator-pinned roots, signer rotation
and revocation, challenge/readiness, Receiver-controlled ingress, immutable
transfer identity, Receiver SIGKILL/new-PID resume, one production Receipt v4/
Commit v4, replay/tamper/revocation rejection, unchanged local durability, and a
production isolated DR restore with successful cleanup. The report and Evidence
Assembly reload exact bytes and re-run each typed semantic validator; a bare HTTP
200, pytest exit code, or self-declared PASS cannot satisfy a claim.

Local real-MinIO generation and semantic validation are candidate evidence only.
Formal release PASS still requires these exact artifacts from the final PR
head/merge SHA, matching report SHA-256/byte size, and successful global Evidence
Assembly. Until then 4.7.6 remains the stable production baseline. Independent
verification commands are documented in
[SIGNED_FEDERATION_DR.md](runbooks/SIGNED_FEDERATION_DR.md).

The following compatibility claims remain mandatory:

- `objectSetV1WireFormatUnchanged`
- `receiptV4Unchanged`
- `commitV4Unchanged`
- `fastCdcV3Unchanged`
- `randomizedAgeUnchanged`
- `controlAuthorityV1Unchanged`
- `authorityCheckpointV1Unchanged`
- `drReadinessProofV1Unchanged`
- `evidenceProofV2EnvelopeUnchanged`
- `predictivePlanningProofV1Unchanged`

## 4.7.6 production predictive control contract

> Historical contract. The three 4.7.6 artifacts and the Python producer/runner commands referenced below were archived in Wave 2; current native coverage is the `native-s3-transport` CI job and `scripts/run_native_s3_e2e.py`.

The `storage-control-plane-minio-e2e` exact-merge producer now owns a required
three-artifact set for 4.7.6:

- `docs/evidence/storage-control-plane-minio-v4.7.6.json`
- `docs/evidence/storage-control-plane-autonomous-proof-v4.7.6.json`
- `docs/evidence/storage-control-plane-predictive-proof-v4.7.6.json`

The predictive proof is generated by a real three-MinIO Backup → Repair →
Rebalance → provider-capacity-probe → Forecast Registry → automatic backtest →
write-deny What-If execution. Its `predictive-planning-proof-v1` typed payload
binds the exact capacity observation set, Forecast Record/backtest calibration,
versioned price catalog, fresh-state bundle, candidate plan, and independently
measured pre/post state and storage inventories. Legacy What-If zero-write and
optimizer binding claims are promoted from scenario-test provenance to this
same typed runtime proof.

The report's `proofArtifacts` map binds both proof paths, scenarios, SHA-256,
and byte sizes. Producer staging and global Assembly reload the exact bytes and
repeat every semantic validator. Missing predictive proof, a self-reported zero
mutation counter, a tampered digest, or a report/proof mismatch fails closed.

Operators can validate the historical predictive artifact with the archived `scripts/validate_evidence_proof.py` (replay from the [pinned archive](../scripts/archive/README.md)):

```powershell
python scripts/validate_evidence_proof.py `
  --proof docs/evidence/storage-control-plane-predictive-proof-v4.7.6.json `
  --scenario real-three-minio-predictive-planning
```

Local provider-backed success remains developer evidence only; formal PASS
requires the final merge SHA's CI artifact and successful Evidence Assembly.
Wire-format claims remain frozen:

- `objectSetV1WireFormatUnchanged`
- `receiptV4Unchanged`
- `commitV4Unchanged`
- `fastCdcV3Unchanged`
- `randomizedAgeUnchanged`
- `controlAuthorityV1Unchanged`
- `authorityCheckpointV1Unchanged`
- `drReadinessProofV1Unchanged`
- `evidenceProofV2EnvelopeUnchanged`

## 4.7.4 evidence-closed fleet operations contract

> Historical contract. The Python autonomous-remediation test suite and `scripts/run_storage_control_plane_minio_e2e.py` were archived in Wave 2; reproduce them from [`archive/python-oracle-v5.0.0`](../scripts/archive/README.md).

The `storage-control-plane-minio-e2e` exact-merge producer owns both of these
artifacts for 4.7.4:

- `docs/evidence/storage-control-plane-minio-v4.7.4.json`
- `docs/evidence/storage-control-plane-autonomous-proof-v4.7.4.json`

The first is the report; the second is the exact `evidence-proof-v2` JSON that
made the autonomous scenario eligible to PASS. The report's `proofArtifact`
object binds the proof path, SHA-256, byte size, and
`real-three-minio-autonomous-remediation` scenario. Producer staging and final
Evidence Assembly independently reload those same bytes, repeat every semantic
validator, and fail if the proof is absent, changed, or belongs to another
scenario. A report-only PASS is therefore insufficient.

The autonomous proof is generated by
`tests/test_backup_472_real_three_minio_remediation_e2e.py` through
`scripts/run_storage_control_plane_minio_e2e.py`. It must include:

- actual Receipt v4 and Commit v4 bytes read back from the resolved MinIO
  endpoint/bucket/object keys, with provider size, ETag, and byte digests;
- a recomputed Receipt SHA-256 equal to `Commit.receiptDigest`, plus the same
  `backupId` and `objectSetDigest` in both objects;
- a live Repair crash/takeover trace with distinct OS PIDs, a strictly higher
  execution epoch, `RECONCILING` before mutation, and one underlying Repair job;
- independent two-process global, target, policy, and failure-domain admission
  races; and
- monotonic copy/domain floors calculated with running effects included.

Operators can revalidate a downloaded historical proof with the archived CLI (replay from the [pinned archive](../scripts/archive/README.md)) without trusting report
status:

```powershell
python scripts/validate_evidence_proof.py `
  --proof docs/evidence/storage-control-plane-autonomous-proof-v4.7.4.json `
  --scenario real-three-minio-autonomous-remediation
```

The command returns the exact byte count/SHA-256 and exits nonzero for any
schema, scenario, status, or semantic error. Locally generated real-MinIO proof
is developer evidence only; formal PASS still requires the final merge SHA's CI
artifact and successful Evidence Assembly.

## 4.6.8 development evidence contract

> Historical development contract. The Python DR test suites and MinIO setup runner were archived in Wave 2; reproduce them from [`archive/python-oracle-v5.0.0`](../scripts/archive/README.md).

4.6.8 closes end-to-end Backup DR Evidence: SIGKILL Process A holding real
Full+Incremental object-set backups on three MinIO replicas, wipe local control
DB, Process B production Authority store factory only, Formal Truth rebuild with
generation-bound attestation, production remote restore of pre-disaster Backup B2
(workspace digest match), and real post-recovery Backup B3 with Commit/Receipt
binding. Claims use `evidence-proof-v2` semantic validators — bare `status=PASS`
without required fields fails. Cross-replica valid forks report overall
`DIVERGENT`.

- Unit: `tests/test_backup_467_authority_fail_closed.py` (proof validators +
  Formal Truth gates + Gate L fork classify)
- Real three-MinIO SIGKILL DR:
  `tests/test_backup_468_real_backup_dr_sigkill_e2e.py`
  (scenario `real-three-minio-process-replacement-authority-recovery` on the
  storage-control-plane MinIO Evidence runner)

### Local Evidence environment (dev only)

> Historical development instructions: the Python runner scripts referenced here were archived in Wave 2. Current local/CI native S3 evidence uses `python scripts/run_native_s3_e2e.py`.

Formal PASS remains CI job `storage-control-plane-minio-e2e` on the exact merge
commit. The ordinary `pytest` gate no longer skips these scenarios: its session
fixture builds the two Rust backup helpers and provisions three independent
MinIO instances. It prefers `DEEPSEEK_TEST_MINIO_BINARY`, then `minio` on
`PATH`, and otherwise uses the pinned Docker image. The fixture proof remains
local development evidence only.

To invoke the dedicated Evidence runner manually:

```text
python -m pip install -r requirements.txt -r requirements-dev.txt
python scripts/build_backup_crypto.py
# requires Docker Desktop / engine on PATH
python scripts/setup_storage_control_plane_minio_e2e.py doctor
python scripts/setup_storage_control_plane_minio_e2e.py start
python scripts/setup_storage_control_plane_minio_e2e.py run --scenario process-replace
# full runner (includes docker stop/start in 458):
python scripts/setup_storage_control_plane_minio_e2e.py run --scenario all
python scripts/setup_storage_control_plane_minio_e2e.py stop
```

Compose topology: `docker-compose.storage-control-minio.yml` (ports 9000/9001/9002).
Shell env export: `python scripts/setup_storage_control_plane_minio_e2e.py env --shell pwsh`.

## 4.6.3 development evidence contract

> Historical development contract. Its Python test suites were archived in Wave 2 ([`archive/python-oracle-v5.0.0`](../scripts/archive/README.md)).

4.6.3 skeleton: secretless `control-authority-v1`, hash-chained authority
generations, control schema v7 boot/recovery state, and
`reconstruct_control_authority` after local control DB loss.
Unit contracts: `tests/test_backup_463_control_authority.py`.
Real three-MinIO disaster E2E:
`tests/test_backup_463_real_control_authority_disaster_e2e.py`
(scenario `real-three-minio-control-authority-disaster-recovery` on the
storage-control-plane MinIO Evidence runner).

## 4.6.2 development evidence contract

> Historical development contract; Python tests were archived in Wave 2.

4.6.2 is a stabilization patch on 4.6.0: incomplete-index GC fail-safe fallback,
placement/control test hygiene, Python matrix coverage restored to 95%, and
release-surface consistency. Unit contracts remain under `tests/test_backup_460_*.py`
and `tests/test_backup_462_*.py`. Real three-MinIO Evidence still requires the
exact-merge CI producer path (includes `real-three-minio-transactional-gc-fencing`).


## 4.6.0 development evidence contract

> Historical development contract; Python tests and the MinIO runner were archived in Wave 2.

4.6.0 upgrades the Storage Control Plane into an Autonomous Recovery SLO
Controller with scale-safe physical identity/GC, index coverage gates, rebuildable
lineage, RecoveryChainMigrationJob, recoveryPlacement decisions
(recoverability → lineage → topology → RTO → capacity → cost), and true
per-target maintenance sharding. Unit contracts live in
`tests/test_backup_460_scale_safe_correctness.py`,
`tests/test_backup_460_gates_bcd.py`, and `tests/test_backup_460_gates_ef.py`.
Real three-MinIO placement Evidence requires the exact-merge CI producer path:
`tests/test_backup_460_real_placement_control_e2e.py` via
`scripts/run_storage_control_plane_minio_e2e.py` (three independent MinIO
endpoints, boto3, `S3TargetStore`, production workers, real randomized Age).
Fake S3, stub crypto, or a previous-version artifact cannot be relabelled as PASS.

## 4.5.9 development evidence contract (baseline)

> Historical baseline contract; Python tests were archived in Wave 2.

4.5.9 upgrades the Storage Control Plane with a Lifecycle Transaction Journal,
rebuildable Ciphertext Reference Index, physical capacity accounting,
elapsed-time growth forecasts, honest operator cost provenance, recovery-chain
tiering, and sharded maintenance leases. Unit contracts live in
`tests/test_backup_459_lifecycle_economics.py`. Real three-MinIO tiering and
control-recovery Evidence still require the exact-merge CI producer path (same
ownership model as 4.5.8): three independent MinIO endpoints, boto3,
`S3TargetStore`, production Scheduler/BackupExecutor/Maintenance paths, and the
real randomized Age helper. Fake S3, stub crypto, or a previous-version
artifact cannot be relabelled as PASS.

## 4.5.8 development evidence contract (baseline)

> Historical baseline contract; the Python runner referenced below was archived in Wave 2.

4.5.8 converges Repair, Replication, Rebalance, Drain, Retirement, Capacity,
and Transfer QoS into a durable Storage Control Plane. Local tests and legacy
contract runners validate deterministic behavior, but they cannot satisfy the
real-infrastructure Gate. `scripts/run_storage_control_plane_minio_e2e.py`
is owned by the `storage-control-plane-minio-e2e` exact-merge CI producer and
requires three independent MinIO endpoints, boto3, `S3TargetStore`, production
Scheduler/BackupExecutor/Maintenance Supervisor paths, and the real randomized
Age helper. Missing prerequisites produce a FAIL report; fake S3, stub crypto,
or a previous-version artifact cannot be relabelled as PASS.

The typed source of truth is
`deepseek_infra/infra/diagnostics/evidence_inventory.py`. Exact-merge reports are
generated, provenance-validated, and assembled by their owning CI producers;
they are not committed or claimed as locally verified before that workflow
succeeds. For development setup and quality gates, see [AGENTS.md](../AGENTS.md).

## Required Evidence inventory

The typed source of truth is `deepseek_infra/infra/diagnostics/evidence_inventory.py`. For `VERSION=5.0.0`, `evidence_specs()` currently reports 15 required-for-GA paths and 11 optional paths. Of the required paths, 11 are CI-generated on the exact head and are not committed to the working tree; the four committed inputs are `evals/reports/latest.json`, `evals/reports/agent-latest.json`, `evals/reports/baseline-compare-latest.json`, and `evals/reports/security-latest.json`. Their absence from a clean checkout is expected, not a broken link. Optional paths include archived/historical producers kept so earlier references stay resolvable; replay their commands from the [pinned archive](../scripts/archive/README.md).

### Required-for-GA (15 paths)

- `docs/evidence/frontend-bundle-v5.0.0.json`
- `evals/reports/latest.json`
- `evals/reports/agent-latest.json`
- `evals/reports/baseline-compare-latest.json`
- `evals/reports/security-latest.json`
- `docs/evidence/rust-sidecar-image-v5.0.0.json`
- `docs/evidence/gateway-request-parity-v5.0.0.json`
- `docs/evidence/mcp-protocol-parity-v5.0.0.json`
- `docs/evidence/rag-parity-v5.0.0.json`
- `docs/evidence/rag-document-preparation-parity-v5.0.0.json`
- `docs/evidence/rag-vector-binary-parity-v5.0.0.json`
- `docs/evidence/rust-coverage-v5.0.0.json`
- `docs/evidence/rust-sidecar-performance-v5.0.0.json`
- `docs/evidence/native-s3-provider-recovery-v5.0.0.json`
- `docs/evidence/native-docker-v5.0.0.json`

### Optional paths (11 paths, not required for GA)

- `docs/evidence/packed-delta-s3-v5.0.0.json`
- `docs/evidence/object-set-s3-v5.0.0.json`
- `docs/evidence/recovery-faults-v5.0.0.json`
- `docs/evidence/replica-healing-s3-v5.0.0.json`
- `docs/evidence/storage-control-plane-minio-v5.0.0.json`
- `docs/evidence/storage-control-plane-autonomous-proof-v5.0.0.json`
- `docs/evidence/storage-control-plane-predictive-proof-v5.0.0.json`
- `docs/evidence/federation-trust-proof-v5.0.0.json`
- `docs/evidence/federated-replica-proof-v5.0.0.json`
- `docs/evidence/federated-dr-proof-v5.0.0.json`
- `docs/evidence/python-coverage-stability-v5.0.0.json`

### Historical 5.0.0 candidate evidence paths (superseded)

The following candidate paths remain documented for provenance and compatibility; they are not part of the current required contract.

- `docs/evidence/headless-mcp-bridge.json`
- `docs/evidence/a2a-external-peer.json`
- `docs/evidence/ga-v5.0.0.json`
- `docs/evidence/workspace-v5.0.0.json`
- `docs/evidence/edge-router-v5.0.0.json`
- `docs/evidence/media-v5.0.0.json`
- `docs/evidence/browser-v5.0.0.json`
- `docs/evidence/automation-v5.0.0.json`
- `docs/evidence/skills-v5.0.0.json`
- `docs/evidence/skills-ui-v5.0.0.json`
- `docs/evidence/skill-builder-v5.0.0.json`
- `docs/evidence/skill-packs-v5.0.0.json`
- `docs/evidence/skill-eval-dashboard-v5.0.0.json`
- `docs/evidence/skill-versioning-v5.0.0.json`
- `docs/evidence/skill-analytics-v5.0.0.json`
- `docs/evidence/skill-security-v5.0.0.json`
- `docs/evidence/skill-catalog-v5.0.0.json`
- `docs/evidence/context-taint-v5.0.0.json`
- `docs/evidence/semantic-cache-onnx-v5.0.0.json`
- `docs/evidence/upgrade-rollback-v5.0.0.json`
- `docs/evidence/protocol-contract-v5.0.0.json`
- `docs/evidence/frontend-browser-v5.0.0.json`
- `evals/reports/skills-v5.0.0.json`
- `evals/reports/media-v5.0.0.json`
- `evals/reports/browser-v5.0.0.json`
- `evals/reports/automation-v5.0.0.json`
- `docs/evidence/hybrid-runtime-e2e-v5.0.0.json`

## Historical 4.4.15 evidence contract

The following paths are the required CI output contract for 4.4.15. Files that depend on
exact-merge, Chromium, Rust Docker, or release packaging are produced by their owning
workflow and are not represented as locally verified until that workflow succeeds.

- `docs/evidence/headless-mcp-bridge.json`
- `docs/evidence/a2a-external-peer.json`
- `docs/evidence/ga-v4.4.15.json`
- `docs/evidence/workspace-v4.4.15.json`
- `docs/evidence/edge-router-v4.4.15.json`
- `docs/evidence/media-v4.4.15.json`
- `docs/evidence/browser-v4.4.15.json`
- `docs/evidence/automation-v4.4.15.json`
- `docs/evidence/skills-v4.4.15.json`
- `docs/evidence/skills-ui-v4.4.15.json`
- `docs/evidence/skill-builder-v4.4.15.json`
- `docs/evidence/skill-packs-v4.4.15.json`
- `docs/evidence/skill-eval-dashboard-v4.4.15.json`
- `docs/evidence/skill-versioning-v4.4.15.json`
- `docs/evidence/skill-analytics-v4.4.15.json`
- `docs/evidence/skill-security-v4.4.15.json`
- `docs/evidence/skill-catalog-v4.4.15.json`
- `docs/evidence/context-taint-v4.4.15.json`
- `docs/evidence/semantic-cache-onnx-v4.4.15.json`
- `docs/evidence/upgrade-rollback-v4.4.15.json`
- `docs/evidence/protocol-contract-v4.4.15.json`
- `docs/evidence/frontend-bundle-v4.4.15.json`
- `docs/evidence/frontend-browser-v4.4.15.json`
- `evals/reports/latest.json`
- `evals/reports/agent-latest.json`
- `evals/reports/baseline-compare-latest.json`
- `evals/reports/security-latest.json`
- `evals/reports/skills-v4.4.15.json`
- `evals/reports/media-v4.4.15.json`
- `evals/reports/browser-v4.4.15.json`
- `evals/reports/automation-v4.4.15.json`
- `docs/evidence/rust-sidecar-image-v4.4.15.json`
- `docs/evidence/hybrid-runtime-e2e-v4.4.15.json`
- `docs/evidence/gateway-request-parity-v4.4.15.json`
- `docs/evidence/mcp-protocol-parity-v4.4.15.json`
- `docs/evidence/rag-parity-v4.4.15.json`
- `docs/evidence/rag-document-preparation-parity-v4.4.15.json`
- `docs/evidence/rag-vector-binary-parity-v4.4.15.json`
- `docs/evidence/rust-coverage-v4.4.15.json`
- `docs/evidence/rust-sidecar-performance-v4.4.15.json`
- `docs/evidence/packed-delta-s3-v4.4.15.json`
- `docs/evidence/object-set-s3-v4.4.15.json`

4.4.15 is the encrypted-object-set and true-selective-fetch release. Full and Incremental snapshots share one projection pipeline; selection is validated against the verified final snapshot; adaptive deltas use bounded temporary archives and stop before encryption when oversized. New object-set lineages fetch independently encrypted controls first and only GET payload components in the Merkle-verified dependency closure. Receipt/Commit v4 exposes ciphertext digests and sizes without plaintext identity, while real process restart, holds, retention/GC and legacy Whole-Age v2-v5 compatibility remain hard gates. It retains the 4.4.13 projected-recovery contracts, 4.4.12 packed-delta index/container contracts, earlier fenced backup/restore and portability contracts, all 4.3.7 convergence contracts, and the frozen 4.0 protocol surface. The root `VERSION` file is canonical, and CI derives candidate/exact-merge evidence names and Docker tags from `RELEASE_VERSION`.

The typed source of truth is `deepseek_infra/infra/diagnostics/evidence_inventory.py`.
The current required contract is listed above. The detailed matrices below are
retained as historical ownership and reproduction references; their older
versioned paths are not 4.5.0 PASS Evidence. The optional Python stability
report remains informative.

## Historical workflow-only stateless MCP reliability gates

> **5.0.0 note:** The `backup-*` rows in the table below document the archived Python backup engine's historical contract; their `pytest tests/test_backup_*.py` reproduction commands are archived in [`archive/python-oracle-v5.0.0`](../scripts/archive/README.md). Current native coverage is `cargo test --locked --manifest-path rust/Cargo.toml -p backup-crypto -p deepseek-backup -p deepseek-storage -p deepseek-transfer` plus the `native-s3-transport` CI job.

> Historical reproduction commands below reference Python tests/scripts that were archived in Wave 2; replay them from [`archive/python-oracle-v5.0.0`](../scripts/archive/README.md). The native contract lives in the Rust crates and `ci.yml`.

The stateless MCP service is validated by workflow checks rather than a committed release-evidence JSON. Do not treat these rows as exact-merge artifacts; the authoritative result is the GitHub check suite for the commit being evaluated.

| Check | Contract | Reproduction |
| --- | --- | --- |
| `stateless-mcp` | Official TypeScript SDK build, strict typecheck, unit tests for request isolation, auth/Host, workspace containment, idempotency, lease/fencing, retry client, and telemetry | `npm ci --prefix stateless-mcp` then `npm run check --prefix stateless-mcp` |
| `docker` | Stateless MCP image builds and `docker-compose.stateless-mcp.yml` resolves in addition to the default image/Compose | `docker build -f stateless-mcp/Dockerfile -t deepseek-stateless-mcp:test .` and `docker compose -f docker-compose.stateless-mcp.yml config` |
| `stateless-mcp-failover` | Two-instance round robin, owner termination, cross-instance client retry, expired-lease recovery, and idempotent replay convergence; stale-owner fencing is fixed by the unit gate | `npm run smoke:failover --prefix stateless-mcp` |
| `backup-crypto` | Secret-slot lifecycle, age locked inspect/unlock, wrong-secret rejection, no plaintext metadata leakage, encrypted Safety Backup inheritance, strict/best-effort coverage, and plaintext v1 compatibility | `pytest tests/test_backup_crypto.py tests/test_workspace_backups.py tests/test_web_workspace_routes.py` |
| `backup-crypto-rust` | Standard age v1 passphrase/X25519 streaming round trips, tamper rejection, recipient derivation and header inspection; helper build is locked and packaged with release artifacts | `cargo test --locked --manifest-path rust/Cargo.toml -p backup-crypto` |
| `backup-governance-4.4.4` | Scheduled policies, sealed frontend mirrors, unattended age round-trip, target markers, GFS retention, catalog rebuild, unlock drill | `pytest tests/test_backup_governance_contracts.py` |
| `backup-fenced-commit-4.4.5` | One formal commit per schedule slot, expired-lease rejection, target writer lease, crash orphan invisibility, blocked/superseded phases, catalog projection CAS, target lineage, retention snapshot CAS, mirror generation/epoch/sequence fences, recipient-variant isolation, client replica/sequence | `pytest tests/test_backup_fenced_commit_contracts.py` |
| `backup-remote-target-4.4.6` | Filesystem adapter parity, S3 conditional create/CAS writer lease, stale remote writer cannot commit, multipart checksum + resume, verified spool reuse, remote single slot commit, catalog head CAS, logical trash/GC reference protection, range restore resume, no cloud credentials in persistence, remote failure never falls back local | `pytest tests/test_backup_remote_target_contracts.py` |
| `backup-incremental-4.4.9` | Verified spool survives scheduler retry, remote commit crash reconcile, remote restore resume survives restart, target-session governance, incremental put/delete with coverage-safe tombstones, Merkle chain, missing parent fail-closed, pinned descendant protects ancestors, recipient rotation / index loss force full, adaptive checkpoint, payload reference dedupe | `pytest tests/test_backup_447_contracts.py` |
| `backup-streaming-delta-4.4.10` | Public remote materialize into federated restore, bounded parent/payload reads, v2/v3 protocol compatibility, Python/Rust parity, indexed parent lookup, actual-ratio plan freeze, bounded scan concurrency and fenced multipart resume | `pytest tests/test_backup_4410_contracts.py` + `cargo test --locked --manifest-path rust/Cargo.toml -p deepseek-backup` |
| `backup-effective-dedup-4.4.11` | Effective Chunk Ref inheritance, transactional immutable maps, immediate-parent cross-file/whole-file reuse, local Bloom plus exact batched lookup, v4 Parent Ranges, immutable-parent restore, batch helper telemetry, legacy migration/GC and strict multipart convergence | `pytest tests/test_backup_4411_contracts.py tests/test_backup_448_contracts.py tests/test_backup_4410_contracts.py` + `cargo test --locked --manifest-path rust/Cargo.toml -p deepseek-backup` |
| `backup-packed-delta-4.4.13` | Index v3 delta ops/current head, shared File Versions, PackWriter/typed refs, Pack/Blob/File/Merkle checks, persistent bounded scanner, GC/compaction, 100k-file scale and real HTTP S3 multipart restart/restore | `python scripts/run_packed_delta_s3_e2e.py --out docs/evidence/packed-delta-s3-v4.4.13.json` in the dedicated MinIO CI job |
| `stateless-mcp-portability` | Generation-fenced logical JSONL, no deployment secrets, running/queued to interrupted conversion, deterministic collision remap and retry convergence | `npm run check --prefix stateless-mcp` |

## Historical candidate tier

| Capability | Producer | Evidence / reproduction |
| --- | --- | --- |
| Headless MCP bridge | `release-readiness` | `docs/evidence/headless-mcp-bridge.json`; `scripts/smoke_mcp_headless_bridge.py` |
| A2A external peer | `release-readiness` | `docs/evidence/a2a-external-peer.json`; `scripts/smoke_a2a_external_peer.py` |
| Personal AI Runtime GA | `release-readiness` | `docs/evidence/ga-v4.5.6.json`; `scripts/smoke_ga.py` |
| Workspace Core | `release-readiness` | `docs/evidence/workspace-v4.5.6.json`; `scripts/smoke_workspace.py` |
| Edge Router stabilization | `release-readiness` | `docs/evidence/edge-router-v4.5.6.json`; `scripts/smoke_edge_router.py` |
| Media Layer | `release-readiness` / `eval` | `docs/evidence/media-v4.5.6.json`; `evals/reports/media-v4.5.6.json`; `scripts/smoke_media.py`; `run_media_eval.py` |
| Browser Control | `release-readiness` / `eval` | `docs/evidence/browser-v4.5.6.json`; `evals/reports/browser-v4.5.6.json`; `scripts/smoke_browser.py`; `run_browser_eval.py` |
| Automation Runtime | `release-readiness` / `eval` | `docs/evidence/automation-v4.5.6.json`; `evals/reports/automation-v4.5.6.json`; `scripts/smoke_automation.py`; `run_automation_eval.py` |
| Skill System | `release-readiness` | `docs/evidence/skills-v4.5.6.json`; `scripts/smoke_skills.py` |
| Skill Workbench UI | `release-readiness` | `docs/evidence/skills-ui-v4.5.6.json`; `scripts/smoke_skills_ui.py` |
| Skill Builder | `release-readiness` | `docs/evidence/skill-builder-v4.5.6.json`; `scripts/smoke_skill_builder.py` |
| Skill Packs | `release-readiness` | `docs/evidence/skill-packs-v4.5.6.json`; `scripts/smoke_skill_packs.py` |
| Skill Eval Dashboard | `release-readiness` / `eval` | `docs/evidence/skill-eval-dashboard-v4.5.6.json`; `evals/reports/skills-v4.5.6.json`; `scripts/smoke_skill_eval_dashboard.py` |
| Skill Versioning | `release-readiness` | `docs/evidence/skill-versioning-v4.5.6.json`; `scripts/smoke_skill_versioning.py` |
| Skill Analytics | `release-readiness` | `docs/evidence/skill-analytics-v4.5.6.json`; `scripts/smoke_skill_analytics.py` |
| Skill Security | `release-readiness` | `docs/evidence/skill-security-v4.5.6.json`; `scripts/smoke_skill_security.py` |
| Skill Catalog | `release-readiness` | `docs/evidence/skill-catalog-v4.5.6.json`; `scripts/smoke_skill_catalog.py` |
| Context Taint | `release-readiness` | `docs/evidence/context-taint-v4.5.6.json`; `scripts/smoke_context_taint.py` |
| Semantic Cache ONNX | `release-readiness` | `docs/evidence/semantic-cache-onnx-v4.5.6.json`; `benchmarks/bench_semantic_cache.py`; `docs/RUST_CANDIDATE_AUDIT_3_4.md` |
| Upgrade / rollback | `release-readiness` | `docs/evidence/upgrade-rollback-v4.5.6.json`; `scripts/generate_4_0_contract_evidence.py` |
| Protocol freeze | `release-readiness` | `docs/evidence/protocol-contract-v4.5.6.json`; `scripts/generate_4_0_contract_evidence.py` |
| Frontend bundle | `frontend` | `docs/evidence/frontend-bundle-v4.5.6.json`; `scripts/check_frontend_bundle.py`; Vite manifest |
| Frontend browser | `frontend-browser` | `docs/evidence/frontend-browser-v4.5.6.json`; `scripts/smoke_frontend_browser.py`; real Chromium |
| Offline eval suite | `eval` | `evals/reports/latest.json`; `evals/reports/agent-latest.json`; `evals/reports/baseline-compare-latest.json`; `evals/reports/security-latest.json` |

## Historical exact-merge tier

| Contract | Producer | Evidence / reproduction |
| --- | --- | --- |
| Rust sidecar image | `rust-docker` | `docs/evidence/rust-sidecar-image-v4.5.6.json`; immutable digest from the exact merge job |
| Hybrid runtime E2E | `hybrid-runtime-e2e` | `docs/evidence/hybrid-runtime-e2e-v4.5.6.json`; `scripts/smoke_hybrid_runtime.py` |
| Gateway request preparation | `gateway-request-parity` | `docs/evidence/gateway-request-parity-v4.5.6.json`; `docs/GATEWAY_REQUEST_PREPARATION_PARITY.md`; `fixtures/gateway/request_preparation_cases.json`; `scripts/check_gateway_request_parity.py` |
| MCP protocol preparation | `mcp-protocol-parity` | `docs/evidence/mcp-protocol-parity-v4.5.6.json`; `docs/MCP_PROTOCOL_PREPARATION_PARITY.md`; `scripts/check_mcp_protocol_parity.py` |
| RAG parity | `rag-parity` | `docs/evidence/rag-parity-v4.5.6.json`; `docs/RAG_PARITY_BASELINE.md`; `scripts/check_rag_parity.py` |
| RAG document preparation | `rag-document-preparation-parity` | `docs/evidence/rag-document-preparation-parity-v4.5.6.json`; `docs/RAG_DOCUMENT_PREPARATION_PARITY.md`; `fixtures/rag/document_preparation_cases.json`; `scripts/check_rag_document_preparation_parity.py` |
| RAG vector binary transport | `rag-vector-binary-parity` | `docs/evidence/rag-vector-binary-parity-v4.5.6.json`; `scripts/check_rag_vector_binary_parity.py`; `docs/RAG_VECTOR_BINARY_TRANSPORT.md` |
| Rust coverage | `rust-coverage` | `docs/evidence/rust-coverage-v4.5.6.json`; `scripts/run_rust_coverage.py`; line coverage >= 80% |
| Rust sidecar performance | `rust-sidecar-performance` | `docs/evidence/rust-sidecar-performance-v4.5.6.json`; `scripts/run_rust_sidecar_benchmarks.py`; `docs/RUST_SIDECAR_PERFORMANCE.md` |
| Packed Delta real S3 | `packed-delta-s3-e2e` | `docs/evidence/packed-delta-s3-v4.5.6.json`; pinned MinIO HTTP service; 100k-file scale + Multipart restart + v5 byte-exact restore |

## Historical optional and frozen compatibility evidence

- Optional test-producer report: `docs/evidence/python-coverage-stability-v4.4.13.json`.
- Python-owned semantic-cache binary embeddings remain covered by `docs/SEMANTIC_CACHE_BINARY_EMBEDDINGS.md`, `tests/test_semantic_cache_binary_embeddings.py` and `tests/test_semantic_cache_embedding_migration.py`, including direct BLOB assembly.
- GUI interoperability remains documented for Claude Desktop and Cursor. Third-party A2A ecosystem checks remain optional compatibility submissions and are not silently promoted into the GA inventory.

## Historical assembly and package outputs

- Source context: `docs/evidence/evidence-source-context-v4.4.13.json`.
- Manifest: `docs/evidence/evidence-manifest-v4.4.13.json`.
- Detached manifest checksum: `docs/evidence/evidence-manifest-v4.4.13.json.sha256`.
- Final CI Artifact: `release-evidence-v4.4.13`.
- Release archive: `dist/deepseek-infra-4.4.13.zip`, its `.sha256`, `.manifest.json` and final preflight report.

No 4.4.13 Evidence is generated or committed from a dirty working tree. Formal PASS claims belong to the exact-merge CI assembly and its downloadable artifacts.

</details>
