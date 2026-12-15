> **5.0.0 outcome.** The [ownership inventory](../../release/native_runtime_ownership_v1.json) records Rust/Go production authority and the [GA assessment](../../release/native_runtime_5_0_evidence_v1.json) records delivery on the v5.0.0 release revision. The entries below are historical checkpoints. Use the [current architecture](../../docs/ARCHITECTURE.md) and revision-bound reports for subsequent work.

<!-- native checkpoint 2026-11-20 whole-branch green: S5-S8 route slices first qualified end to end -->

**Whole-branch green, first time for the S5-S8 slices.** Both workflows passed on
exact commit `1e90e9e3b596529a1fe4e52955758dfde6366798` (the commit immediately
below is `57733adc`, which was green before the diagnostic cleanup; the cleanup
itself is `1e90e9e3`):

- `ci.yml` run [44687684156](https://github.com/leizd/DeepSeek-Infra/actions/runs/44687684156)
  completed **40/40 jobs `success`**, `0` failure, `0` skipped, and assembled
  `release-evidence-v4.8.0` with `sourceTreeDirty: false`.
- `Native Android cloud verification` run
  [44687684163](https://github.com/leizd/DeepSeek-Infra/actions/runs/44687684163)
  completed **6/6 `success`** (`package` + five `device` emulators).
- Read from the downloaded artifacts, not from job conclusions:
  - `rust-coverage`: `PASS` - **80.27%** lines (`137932/171837`, unchanged 80.0%
    floor), `1992` tests.
  - `rust`: the whole gateway test corpus now runs, including every
    `resilience_*`, `backup_*` and `rag_action_routes` module added by S5-S8.
  - Go statement coverage and the Android floor are enforced by `native-go`,
    `native-go-race` (1h27m) and `native-go-android` (1h21m), all `success`.

This is the first run in which the S5-S8 route slices have ever executed green.
They could not have before: `rust` was blocked by an `E0308` compile error in
`backup_policy_run_routes.rs`, and a crate that does not compile produces no test
results at all. Fixing that error exposed, one layer at a time, the defects below.

**Six real implementation defects were found and fixed** (the rest of the work
was fixture and assertion corrections):

1. `hex_digest` used as a hash in five places in `backup_policy_run_routes.rs`.
   It only hex-encodes its input, so `commitHash`, `receiptDigest`, `slotDigest`,
   `runPlanDigest` and the control `checksums.sha256` map were all hex dumps of
   their inputs rather than digests. `valid_commit_markers_by_backup` therefore
   discarded every marker as uncommitted.
2. A projected restore plan read `extracted/manifest.json` from disk
   (`backup_archive_routes.rs`). The projection branch of
   `backup_incremental_restore.materialize_chain` writes only
   `projection.output_files`; the manifest stays in memory, which is what the
   oracle's `_inspect_verified_tree(manifest, ...)` consumes.
3. `observe_risk_snapshot_and_slo` had no branch for an unchanged snapshot key
   (`resilience_state_support.rs`), so a repeated assess/plan in the same second
   incremented `observationCount` where the oracle returns the stored row.
4. `action_target_ids` rendered a JSON null as the literal string `"None"`
   because it used `value_str` directly (`resilience_state_support.rs`). The
   oracle's `str(value or "")` collapses null to the empty string and drops it.
   The stray id made the capacity snapshot empty and the wave admit fail closed.
5. The persisted capacity observation was only consulted inside the
   `quotaBytes`/`kind == "s3"` branch (`backup_capacity_routes.rs`), while
   `backup_capacity.get_target_capacity(probe=False)` reads it before either.
6. `TestSettlementEntryPointsRefuseAMismatchedPhase` called `t.Skipf` when its
   fixture lacked a `plan`-phase action (`agent_settlement_phase_test.go`), so
   none of its three assertions ever ran. The race gate reported it correctly as
   `UNREVIEWED_TEST_SKIP`; each direction now uses the fixture that owns that
   phase and all three subtests execute.

Coverage rose from **79.91%** to **80.27%** without lowering the floor, adding
`#[ignore]` or touching any readiness string: the two previously untested
Unicode tables (`deepseek-policy/src/python_casefold.rs` at 2.63% and
`deepseek-proof/src/legacy_values/unicode.rs` at 6.09%) now walk every scalar
value. Those tests assert fold *stability* rather than "no uppercase in the
result", because Cherokee is an uppercase-first script and CPython folds
`U+13A0` to itself.

Prior-failure evidence retained for this stretch:

- `44672165757` at `57733adc`: green before the cleanup; superseded by
  `1e90e9e3` once the temporary diagnostics were removed.
- `44672165712` at `57733adc`: `Native Android cloud verification` `package`
  failed while Gradle could not resolve its plugin classpath from
  `repo.maven.apache.org` (asm, javapoet, protobuf-java-util, guava, netty,
  jcommander, ...). The commit changed only
  `go/internal/store/agent_settlement_phase_test.go`; a re-run of the same
  commit and workflow passed 6/6. The same transient failed again at
  `44687684163` and passed on re-run.
- Repeated `Install ...` / `playwright install` apt failures at
  `native-protocol`, `stateless-mcp`, `release-readiness` and
  `native-browser-engine` across earlier runs, all network-transient and all
  green after re-dispatch.

**Still `NOT_READY`.** CI green means the repository is self-consistent under its
current gates; it is not release evidence. `release/native_runtime_5_0_evidence_v1.json`
keeps `status: NOT_READY`, `exact_head: null`, empty `measurements` and `gates`,
with all six blockers open: `PUBLIC_EDGE_AUTHORITY_INCOMPLETE`,
`CONTROL_CUTOVER_INCOMPLETE`, `EFFECT_RECONCILIATION_UNPROVEN`,
`PROVIDER_EVIDENCE_MISSING`, `EXACT_HEAD_CI_MISSING`,
`ZERO_PYTHON_MEASUREMENTS_MISSING`. This checkpoint deliberately does not
change them.

<!-- native checkpoint 2026-11-17 S4 cloud-verified: policies, targets, drain, continuity, rebalances, recovery-identities -->

**S4 (`backup-policies/{policy_id}` PATCH/DELETE/promote-primary/continuity, `backup-targets/register-new`, `backup-targets/{target_id}` probe/adopt/drain/drain-cancel/activate/DELETE, `backup-rebalances` GET/POST, `backups/recovery-identities`, `authority/retention/policy` POST) is now cloud-verified on exact remote commit `28ec08c80bdef22152379550e64238f4ea5ab6ca` (local `70557f5b55b82792d7a274b186bbe42a3e261146` after `9fa23a36`, tree `698bffaaab86da3d3a3e975d6f33d847db33f18e`):**

- `ci.yml` run [44043989640](https://github.com/leizd/DeepSeek-Infra/actions/runs/44043989640) completed **40/40 jobs `success`** (`0` failure, `0` skipped) and assembled `release-evidence-v4.8.0` (`testedRevision: 28ec08c80bdef22152379550e64238f4ea5ab6ca`) + `4-0-rc-readiness` (`29` passed, `0` blocked, `2` advisories, `31` total).
- Exact numbers read from downloaded artifacts (`D:/deepseek-worktree-evidence/44043989640`):
  - `rust` (`133905167875`): `tests/backup_continuity_routes.rs`, `tests/backup_drain_routes.rs` (`2 passed; 0 failed`), `tests/backup_rebalance_routes.rs` (`2 passed; 0 failed`), `tests/backup_recovery_identity_routes.rs`, and `tests/backup_target_routes.rs` all passed.
  - `rust-coverage`: `PASS` — **82.687277%** lines (`110304/133399`, floor `80.0%`), `75.3980%` functions (`9424/12499`), `73.3227%` regions (`59156/80679`), `rustTestCount: 1913`.
  - Go statement coverage: default **95.085714%** (`17472/18375`, floor `95.0%`), Android **95.078288%** (`17792/18713`, floor `95.0%`).
  - Python 3.12 coverage: **95.60%** (`95.596708%`, `63292/65318` statements, `91.76%` branch `20336/22162`, floor `95.0%`).
  - `rust-fuzz` (`133905167802`): `35,449,919` executions across three libFuzzer targets (`10,593,271 + 20,164,453 + 4,692,195`), `0` findings.
- Inventory progress at `70557f5b`: `http_routes_only_on_python` decreased `88 -> 72` (`16` routes migrated, incl. removing `authority/retention/policy` from `NATIVE_METHOD_LIMITS`).
- Prior-failure evidence retained for S4:
  - `44039343974` at `6af88c9f` (`9fa23a36`): failed `rust` (`cargo clippy --all-targets -- -D warnings` on type alias in `backup_target_routes` test) and `native-go` (`Go coverage` below `95.0%`); superseded by `70557f5b` -> `28ec08c8`.

<!-- native checkpoint 2026-11-17 S3 cloud-verified: scheduled backup retention + authority retention -->

**S3 (`retention/preview`, `retention/apply`, `authority/history-snapshot`, `authority/retention/{policy POST,explain,plan,compact}`) is now cloud-verified on exact remote commit `2c59f4a11975ba90c9de087857f6c21ffb5f8bef` (local `30b5f44e` tip after `20cfe0f7`/`9aa62de1`/`30b5f44e`, tree `eef06467`):**

- `ci.yml` run [44008118056](https://github.com/leizd/DeepSeek-Infra/actions/runs/44008118056) completed **40/40 jobs `success`** (`0` failure, `0` skipped) and assembled `release-evidence-v4.8.0` (`testedRevision: 2c59f4a11975ba90c9de087857f6c21ffb5f8bef`) + `4-0-rc-readiness` (`29` passed, `0` blocked, `2` advisories, `31` total).
- Exact numbers read from downloaded artifacts (`D:/deepseek-worktree-evidence/44008118056`):
  - `rust` (`133788400325`): `tests/backup_retention_routes.rs` (`6 passed; 0 failed`), `tests/authority_retention_routes.rs` (`6 passed; 0 failed`), `tests/backup_catalog_write_routes.rs` (`5 passed; 0 failed`), `tests/backup_catalog_routes.rs` (`3 passed; 0 failed`), `deepseek-policy` (`tzif`, `backup_retention`, `authority_retention` included in `322 passed; 0 failed`).
  - `rust-coverage`: `PASS` — **82.761341%** lines (`109120/131849`, floor `80.0%`), `75.6345%` functions (`9328/12333`), `73.4318%` regions (`58440/79584`), `rustTestCount: 1905`.
  - Go statement coverage: default **95.010592%** (`17043/17938`, floor `95.0%`), Android **95.004377%** (`17363/18276`, floor `95.0%`).
  - Python 3.12 coverage: **95.59%** (`95.588706%`, `63290/65318` statements, `91.74%` branch `20331/22162`, floor `95.0%`).
  - `rust-fuzz` (`133788400314`): `22,983,438` executions across three libFuzzer targets (`6,389,414 + 12,557,898 + 4,036,126`), `0` findings.
- Native store ownership & remaining gaps for S3:
  - `backup_retention_store` and `authority_retention_store` added to `DECLARED_NATIVE_DATA_DOMAINS` (`9 -> 11` domains in `rust/crates/deepseek-gateway/src/lib.rs`) with Python-vs-Rust symmetric `python_disabled` refusal (`tests/test_native_retention_parity.py`).
  - Remote S3 registered targets in `backup_retention_routes.rs` stay fail-closed `503 NATIVE_BACKUP_CATALOG_TARGET_STORE_UNMIGRATED`.
  - Follow-up note for S4: `POST /api/workspace/authority/retention/policy` is now implemented natively in `authority_retention_routes.rs`, while `scripts/production_runtime_inventory.py` (`NATIVE_METHOD_LIMITS`) still caps `/api/workspace/authority/retention/policy` to `{"get"}` until removed alongside S4 inventory refresh.
- Prior-failure evidence retained for S3:
  - `44002866423` at `08e175fa` (tree `5918dde4`): failed `deepseek-gateway` compile (`IntoResponse` import, `HashMap<String, CommitMarker>` annotation, `HeaderMap` argument to `read_json_object`); superseded/cancelled.
  - `44004145697` at `fcb1a55d` (tree `b3223ec1`): failed `clippy::type_complexity` on 3-tuple in `authority_retention_routes.rs` (`rust`) and `EnvGuard::set_extra` `&'static str` mismatch (`rust-coverage`), while `gateway-request-parity`, `native-s3-transport`, `rust-docker`, and RAG parity passed; superseded/cancelled.
  - `44005712495` at `9738e036` (tree `c2a81ee9`): failed `tests/authority_retention_routes.rs` (`5` failed due to missing `Content-Length` header in `call_json` and missing `EnvLock::acquire()` in `s3_authority_tests`), while `deepseek-policy` (`322/322`), `native-go`, and `rust-fuzz` passed; superseded/cancelled.

<!-- native checkpoint 2026-11-17 S2 cloud-verified: S2a read + S2 writes + Go race timing fixes -->

Whole product Rust/Go migration remains ACTIVE / **NOT_READY**.

**S2 (`GET /api/workspace/backup-catalog`, writer lease, `pin`, `scrub`, `verify-unlock`) is now cloud-verified on exact remote commit `c5c92165cb03bc9c712764d81495303b634259f9` (local `88cf877bd8c3bfeef92ae2cd02d884767d9e8417`, tree `b0d3be456ddef4e8b30d10b46de83fb41bafd1c6`):**

- `ci.yml` run [43985425796](https://github.com/leizd/DeepSeek-Infra/actions/runs/43985425796) completed **40/40 jobs `success`** (`0` failure, `0` skipped) and assembled `release-evidence-v4.8.0` (`testedRevision: c5c92165cb03bc9c712764d81495303b634259f9`) + `4-0-rc-readiness` (`29` passed, `0` blocked, `2` advisories, `31` total).
- Verified artifact measurements at `c5c92165`:
  - `rust` (`133712403759`): S2a `tests/backup_catalog_routes.rs` (`3 passed; 0 failed`), S2 writes `tests/backup_catalog_write_routes.rs` (`5 passed; 0 failed`), plus `backup_writer_lease::tests::*` and `backup_unlock::tests::*` all passed.
  - `rust-coverage`: `PASS` — **83.022321%** lines (`106154/127862`, floor `80.0%`), `76.0020%` functions (`9083/11951`), `73.7610%` regions (`56658/76813`), `rustTestCount: 1888`.
  - Go statement coverage: default **95.010592%** (`17043/17938`), Android **95.004377%** (`17363/18276`, floor `95.0%`).
  - Python 3.12 coverage: **95.59%** (`95.592135%`, floor `95.0%`).
  - `rust-fuzz`: `25,822,880` executions across three libFuzzer targets (`7,963,657 + 14,250,229 + 3,608,994`), `0` findings.
- Load-sensitive Go `-race` fixes included in `88cf877b` -> `c5c92165`: `go/internal/api/agent_run_driver.go` (skip `waiting: AGENT_DRIVER_CANCELLED` log when `ctx.Err() != nil`, zero extra Go statements), `go/internal/action/storage_dispatch_process_test.go` (`10s -> 45s` child barrier wait inside existing `75s` ctx), `go/internal/api/control_rpc_test.go` (`10s -> 30s` RPC test ctx timeout), `go/internal/lifecycle/internal_rpc_tls_test.go` (ephemeral-port collision retry).
- Prior-failure evidence retained for S2:
  - `43844682012` at `74d864af` (tree `f7e60271`): cancelled on `rustc 1.85.0` unstable `let_chains` (`E0658`).
  - `43846640221` at `c1004e44` (tree `2c956ac0`): cancelled on `clippy::type_complexity` / `clippy::format_collect` `-D warnings` and `E0502` borrow conflict in `backup_catalog_write_routes.rs`.
  - `43848284080` at `a1e492da` (tree `9e7e57aa`): `rust` (`1888` tests, `83.0223%` line coverage), `rust-coverage`, `native-go`, `test (3.10/3.11/3.12)`, `docker`, `hybrid-runtime-e2e`, and `native-go-android` (attempt 2, `95.004377%`) passed; `native-go-race` hit pre-existing `-race` load timeouts in `other.jsonl`.
- Registered remote S3 target catalog stores remain `503 NATIVE_BACKUP_CATALOG_TARGET_STORE_UNMIGRATED` fail-closed; S3–S8 backup/DR/resilience workflows, ownership cutover, and production deployment remain open.

<!-- native checkpoint 2026-11-16 S2 writes: writer lease, pin, scrub, and native verify-unlock -->

Whole product Rust/Go migration remains ACTIVE / **NOT_READY**.

**S2 remaining slices implemented (`9446056f`, cloud-verified at `c5c92165` above):**

- `rust/crates/backup-crypto/src/lib.rs`: exposed bounded `inspect_age_header` alongside `decrypt_identity`.
- `rust/crates/deepseek-policy/src/backup_writer_lease.rs`: native `TargetWriterLease`, `probe_atomic_target`, and `active_writer_lease` (`O_EXCL` create, fencing token comparison, same-run & expired takeover, 423 busy/token refusal, 409 lost/expired ownership assertions, `Drop` release cleanup); Python oracle parity checks in `tests/test_native_backup_writer_lease_parity.py`.
- `rust/crates/deepseek-policy/src/backup_unlock.rs`: native in-process Age decrypt + archive verification (`verify_control_metadata`, `extract_component_archive`, `verify_manifest_tree` incl. incremental pack/delta validation, `unlock_sealed_frontend`, `verify_unlock_object_set`, `verify_unlock_legacy`, zero-scrubbing staging cleanup).
- `rust/crates/deepseek-gateway/src/backup_catalog_write_routes.rs`: native handlers for `POST|DELETE /api/workspace/backup-catalog/:backup_id/pin`, `POST /api/workspace/backups/:backup_id/scrub`, and `POST /api/workspace/backups/:backup_id/verify-unlock`, stamping `targetGeneration` from `backup_commit`, writing `events/<p>/<hash>.json` via `create_new` + `catalog-v1.jsonl` via default-separators `sort_keys`, persisting `scrub_evidence` to `.backup-dr/evidence.sqlite3` under `backup_dr_ledger_store` (`DECLARED_NATIVE_DATA_DOMAINS` 8 -> 9), and gating mutations behind `DEEPSEEK_RUNTIME_MODE=python_disabled` (`409` otherwise without touching disk).
- **Still outstanding in backup/DR & full migration**: remote S3 registered-target catalog read/write stores (`503 NATIVE_BACKUP_CATALOG_TARGET_STORE_UNMIGRATED` fail-closed), S3–S8 backup workflows (retention, restore, recovery drills, DR proof), and cloud Rust CI execution (`cargo check`/`cargo test` disabled locally on Windows host per `docs/RUST_BUILD_DISK_POLICY.md`).

<!-- native checkpoint 2026-11-16 S2-prep: native commit-marker reader -->

**S2-prep landed: `rust/crates/deepseek-gateway/src/backup_commit.rs`.**

Every catalog append records the target generation it was written at, and that value
comes from the newest published commit under `<root>/commits/`. The native reader that
decides "newest" is now in place, and it is the shared prerequisite for the S2 writes
and for S3-S8: retention, restores, drills and DR all read the commit chain before
they write.

Three behaviours are reproduced exactly rather than approximated, because getting any
of them wrong would stamp a different `targetGeneration` into a new entry and diverge
the two chains permanently:

1. **Discovery order** - `sorted(commits/*/*.json)`, lexicographic by full path.
2. **Tie-break** - Python's `max()` keeps the *first* maximal element, so a tie at the
   highest generation resolves to the lexicographically smallest path. A `>=` scan
   picks the other one; verified that the parity test distinguishes them
   (`aa/bbb.json` vs `zz/aaa.json`).
3. **Tolerant reads** - unparsable, non-object, or empty-`commitHash` files are
   skipped rather than fatal, and `int(marker.get("targetGeneration") or 0)` treats
   `"7"` as 7 while `null`/`0`/`""` collapse to 0.

`tests/test_native_backup_commit_parity.py` drives the real Python functions over
generated layouts (17 cases) so the oracle itself is the reference, not a transcription
of it. Rust-side unit tests in the module cover the same invariants natively.

**Still not done in S2, stated plainly:**

- `POST|DELETE /api/workspace/backup-catalog/{backup_id}/pin` - the write needs a
  writer lease (`backup_writer_lease`, 396 lines: O_EXCL acquisition, fencing token,
  expiry, takeover) and `backup_publish._create_exclusive` for the event file. The
  commit reader above is one prerequisite; the lease is the other, and it is not
  implemented natively yet.
- `POST /api/workspace/backups/{backup_id}/scrub` - `backup_scrub.scrub_backup` reads
  every committed ciphertext member, rejects reparse points, compares sizes and
  recomputes per-member sha256 (`_managed_ciphertext_sha256`). Needs the object layout,
  not just the catalog.
- `POST /api/workspace/backups/{backup_id}/verify-unlock` - requires an
  `AGE-SECRET-KEY-` recovery identity and runs a real `verify_unlock_drill` against
  `RESTORE_DIR/drills`. Native Age decryption plus drill staging do not exist.

`backup_catalog_store` was added to `DECLARED_NATIVE_DATA_DOMAINS` (7 -> 8). The gate
is symmetric with Python's, which was verified by driving all three runtime modes
through both sides: Python writes the domain under `python_authoritative` and
`go_authoritative`, and is mechanically denied under `python_disabled` - the same
condition `may_write_native_store` checks. Neither side can write it alone.

<!-- native checkpoint 2026-11-10 full ci.yml runs green except a pre-existing Go floor -->

Whole product Rust/Go migration remains ACTIVE / **NOT_READY**.

The full 37-job `ci.yml` was dispatched against this branch for the first time in
this workstream and it exposed four real defects that the bounded `rust-cloud.yml`
workflow could not see. All four are fixed and the corresponding jobs are green.

**Discovering the gap mattered more than the individual fixes.** `ci.yml`'s `rust`
and `rust-coverage` jobs installed `requirements.txt` and `requirements-ocr.txt`
but not `requirements-dev.txt`, and `httpx2` — required by starlette's
`TestClient` — lives only in `requirements-dev.txt`. Every Rust test that spawns
the real Python application therefore failed with "requires the httpx2 package",
and it did so *regardless of the change under test*. `rust-cloud.yml` already
installed the dev requirements, which is exactly why the bounded workflow stayed
green while the full gate could never pass. The two jobs disagreed about their own
toolchain.

The other three: two macOS source-pipeline tests pin a `native-windows-cloud.yml`
step's SHA-256 and commit `0965937fb` changed that step (two corpus cases,
`@(1,3,3,4,7,12)` -> `@(1,3,3,4,9,12)`) without updating the pin;
`proc_state` read `/proc/<pid>/stat` with `read_text` while `process_identity` had
been switched to `read_bytes` for byte safety, so six `identity` cases exercised a
nonexistent pid instead of their stub; and the S0 cutover tool imported `fcntl`
and `msvcrt` statically behind a platform branch, which `mypy` rejects on the
branch it is not running.

**Final run `42756315885` at `b05f2ad7`: 34 of 37 jobs succeed**, including
`rust`, `rust-coverage`, `docs` and all three `test (3.10/3.11/3.12)` jobs — the
six that this slice fixed. The three remaining failures are one cause and two
consequences:

- `native-go`: Go statement coverage **94.625934%** (16974/17938) against the
  95.0% floor. This is unchanged from the measurement taken *before* this slice.
  The coverage script lists only `./internal/...` and `./pkg/...`, so the new
  `cmd/` packages cannot affect it. Diffing the profile against the last fully
  green run (`41826868421`, 95.030198%) puts the drop in the six earlier media
  commits: `media_patch_result.go` 100% -> 82.76%, `values.go` 98.67% -> 96.38%
  with 50 statements added, `media_upload.go` 92.68% -> 91.67% with 45 added — 453
  statements newly covered but 553 added.
- `evidence-assembly` and `rc-readiness` fail because they require every upstream
  evidence gate, so they inherit the `native-go` failure.

Closing that last gap is the next task: either add the missing media-branch tests
or record a justified floor change, and in both cases with the profile diff
preserved. Nothing in this slice lowered it.

<!-- native checkpoint 2026-11-10 executable ownership-transfer tooling -->

Whole product Rust/Go migration remains ACTIVE / **NOT_READY**.

The runbook's own admission — "an isolated export/import and ownership-transfer
recovery procedure still needs evidence" — is now answered by executable tooling
rather than prose. Two offline commands complete the operator side that previously
existed only inside tests:

- `go/cmd/control-domain-promotion` signs the canonical
  `control-domain-promotion-v1` artifact. The promotion private key is read from
  `DEEPSEEK_PROMOTION_PRIVATE_KEY_FILE` (absolute path, base64url), never a flag.
  It refuses a request that disagrees with the live cutover record, any target
  other than `go_authoritative`, and any internally inconsistent authority
  checkpoint; it never opens the store and cannot change ownership.
- `go/cmd/control-transfer-verify` runs the whole handover on isolated copies and
  reports ten steps: open a fresh Go store, attest the copied Python source, claim
  the checkpoint, enter `dual_evaluate`, import the attested inventory, sign and
  apply the promotion, confirm `IsGoAuthoritative`, then roll back to `shadow`
  **without any promotion artifact** and confirm Go is no longer authoritative.

Three contract facts surfaced while making it work, and each was a real trap:

- the frozen lifecycle reverses `go_authoritative -> shadow`, not back to
  `dual_evaluate`; that reversal is deliberately unauthenticated, which is what
  makes ownership always recoverable;
- the authoritative hop must carry the *import's* transfer ID, because the store
  binds a promotion to the attested import that produced the records and refuses
  any other ID as unproven provenance;
- the claimed checkpoint has to be the one the export was taken under, so a
  verifier cannot synthesise it.

Both `policy` and `target` complete the full sequence, evidenced by real binary
runs against the Python-sourced fixtures. Local Go gates: `go vet ./...` PASS,
both new command directories gofmt-clean, `./cmd/...` and `./internal/api/` PASS,
and `./internal/store/` passes except one pre-existing Windows-only temp-dir
cleanup race reproduced on a clean tree.

What this does **not** prove: production. The runs use copies, a per-run
generated signer and no live Python service, provider or public listener, and the
slice has no exact-commit cloud qualification yet. The ownership contract still
says `current_production_authority: python`.

<!-- native checkpoint 2026-11-09 S0 store ownership declared, gated and reversible -->

Whole product Rust/Go migration remains ACTIVE / **NOT_READY**.

S0 advanced from a plan to working state, in three parts.

**Declared.** Fifteen workspace backup/restore/DR/resilience stores are now
`python -> rust` at 4.9.4 with `durable_store: rust_data` in
`release/native_runtime_ownership_v1.json`, each with a measured `storePath`,
`writerEntryPoints` and `cutoverGate`. The contract grew 52 -> 67 domains and
16 -> 31 `rust_data` stores. `RUST_DATA_DOMAINS` lists the same fifteen, so
contract/gate drift is a test failure.

**Gated.** `scripts/native_store_writer_gate.py` installed
`assert_python_writer_allowed("<store>")` at 81 declared write entry points; the
gate is inert in the default mode and raises
`PythonWriterMechanicallyDeniedError` under `python_disabled`, and `--check` is
idempotent. The tool refuses frozen-AST functions, so `backup_replication_store`
is gated at its `_atomic_write` choke point rather than at nine frozen job/phase
functions that `tests/test_native_runtime_*.py` compares by full `ast.dump`
equality.

**Movable and reversible.** `scripts/native_workspace_store_cutover.py` provides
`export`/`verify`/`snapshot`/`import`/`rollback` over explicit paths with a
content-addressed inventory, a store-level `entryDigest`, a manifest-covering
`exportDigest`, a named operation lock, an import that refuses a non-empty
destination, and a verified-snapshot rollback.
`tests/test_native_workspace_store_cutover.py` exercises real stores (catalog
JSONL, retention policy files, a WAL-mode SQLite database) plus the tamper,
changed-source, non-empty-destination and rollback refusals.

**Still open in S0:** the Go control authority path — a `control-authority-v1`
checkpoint with `DEEPSEEKD_CONTROL_AUTHORITY` promoted per domain, takeover/lease
rules and export/import evidence. That is what blocks porting the writer-shaped
routes (`backup-capacity/summary`, `authority/history-snapshot`, retention apply,
pin/unpin, restores).

<!-- native checkpoint 2026-11-07 S1a exact-source qualification -->

Whole product Rust/Go migration remains ACTIVE / **NOT_READY**. The first S1
read-only backup-control route is now exact-source cloud-qualified:
`rust-cloud.yml` run [42357942244](https://github.com/leizd/DeepSeek-Infra/actions/runs/42357942244)
at revision `e3aa9e22` (tree `fc54f077`) completed success for both `Rust checks`
(rustfmt, clippy with `-D warnings`, full workspace tests and the native process
verifications) and `Rust coverage` (PASS, 101912/122624 = 83.1093% lines over the
unchanged 80% floor, `sourceTreeDirty: false`, 1837 tests). The new
`backup_target_capabilities_match_the_s3_enabled_oracle` test is observed in the
coverage log, so `GET /api/workspace/backup-target-capabilities` (native runtime
target capability body, GET/HEAD, shared OPTIONS/405 fallbacks) is qualified at
this commit. The earlier stale-inventory failure in run `42357826574` is retained
as prior-failure evidence.

Above this qualified source, S1b (`GET /api/workspace/backups/capabilities`,
`2a0f1ef9`) and S1c (read-only `/api/traces*` routes, `8a2b4c76`) are pushed but
still unqualified — their runs failed first on a missing `regex` dependency and
then on a stale `Cargo.lock`, both fixed and redispatched. The remaining 71
`/api/workspace/*` backup/DR/resilience routes, ownership inversion, platform
packages, zero-Python workloads, full 37-job CI and Evidence Assembly stay open.
**NOT_READY.**

<!-- native checkpoint 2026-11-07 S1 native trace reads -->

Whole product Rust/Go migration remains ACTIVE / NOT_READY.

The three JSON trace routes are now served by the Rust edge as a read-only port
of the Python-authoritative store: `GET /api/traces` (Python limit parsing and
store clamp, newest-first list plus `tracing` status), `GET /api/traces/{trace_id}`
(run + spans + summary, 404 `Trace not found`) and
`GET /api/traces/{trace_id}/export.json` (redacted trace, `trace-export.v1`
block, original attachment filename). Redaction ports the original key rules
(sensitive exact keys, token-count exceptions, Bearer/`sk-`/query/header regexes,
1200/2000 character clipping) and the span offset/duration/token mapping. The
store is opened read-only; the directory/schema is never created. Method routing
matches the original POST-404 / OPTIONS-204 / 405 fallbacks, and `/trace/{id}`
now requires authentication while keeping the SPA shell.

`tests/trace_routes.rs` seeds the real WAL-mode store through the Python writer
(two traces incl. sensitive metadata, `sk-` key, Bearer header, long clipped
output and an error span), then compares byte-exact list/detail/export bodies
(normalising only the export timestamp), missing-trace 404s, POST/PUT/OPTIONS
routing, the 401 and an unchanged workspace.

Recorded narrowings: Python remains the authoritative trace writer until that
store's cutover; `/trace/{id}` lacks the original trace-existence 404; read-only
WAL opens may create `-shm`/`-wal` companions. Local rustfmt and inventory checks
pass; exact-source `rust-cloud.yml` is pending a push. Full migration
**NOT_READY**.

<!-- native checkpoint 2026-11-08 S1c trace routes cloud-qualified -->

Whole product Rust/Go migration remains ACTIVE / **NOT_READY**. The read-only
trace slice is exact-source cloud-qualified: `rust-cloud.yml` run
[42459534356](https://github.com/leizd/DeepSeek-Infra/actions/runs/42459534356)
at revision `aed5d99f24800e7963038362cb7ea84dca5254d5` completed **success** for
both `Rust checks` and `Rust coverage` (102647/123408 = 83.1769% lines over the
unchanged 80% floor, 1844 tests, `sourceTreeDirty: false`, `workflow_dispatch` on
`codex/native-workspace-traces-20261107`, no failed step). That source contains
and therefore re-qualifies S1a (`e3aa9e22`), S1b (`2a0f1ef9`) and the earlier
download-save slice. Evidence is sealed under
`artifacts/native-20261107-trace-routes/`. The two earlier failures on the same
slice — a missing `regex` dependency in the lock file and then two clippy errors
(`redundant closure`, out-of-range `i32` literal) — are retained as
prior-failure evidence.

Above this qualified source, S2a (`GET /api/workspace/backup-catalog` for the
local `managed-local` catalog) is now cloud-verified together with S2 writes in
`ci.yml` run [43985425796](https://github.com/leizd/DeepSeek-Infra/actions/runs/43985425796)
at `c5c92165` (40/40 success). Full migration **NOT_READY**.

<!-- native checkpoint 2026-11-08 S2a backup catalog read -->

Whole product Rust/Go migration remains ACTIVE / NOT_READY.

Native `GET /api/workspace/backup-catalog` now serves the local filesystem
catalog (`targetId` absent, empty or `managed-local`): the governance fold of the
append-only chain (`catalog_state`), the chain recomputation over
`sort_keys=True` compact JSON (`_entry_hash`), the stable descending
`state_sorted` order, the `find_orphans_and_missing` scan (object-set-v1
commitment members validated by `deepseek_storage::object_inventory_digest`,
legacy `objectPath`/`backups/<filename>` candidates, `Path.glob` dot semantics)
and `backup_health` (`scrub-failed`, `unlock-verification-missing`,
`unlock-verification-overdue` with the 30-day window and worst-status fold). A
`policyId` filter narrows `backups` only; the health block always folds the whole
catalog, matching the original. An unregistered `targetId` keeps the original 404.

`tests/backup_catalog_routes.rs` seeds the real catalog through the Python
writers (legacy receipt, object-set receipt, a broken object-set receipt, a
trashed and a deleted backup, pin/scrub/unlock/unlock-overdue/trash/delete
events, object files, an orphan package and `receipts/bk-legacy.json`) and then
compares 12 measured cases byte-for-byte — status, body, `Allow` and
`Access-Control-Allow-Methods` — normalising only `health.evaluatedAt`. A second
test proves the read-only contract in both directions: an unused workspace keeps
no `.backups` directory while the original oracle root does get one and answers
the same body, and a third test proves a registered target is refused by name
without touching the control database.

Recorded narrowings: a *registered* target (filesystem marker target or S3
catalog store) answers `503 NATIVE_BACKUP_CATALOG_TARGET_STORE_UNMIGRATED`
because those stores are not declared Rust data domains yet, so pin/unpin,
retention, capacity/QoS, authority retention, DR and resilience routes stay open.
Python remains the authoritative catalog writer until its cutover. Local rustfmt,
`cargo metadata --locked --offline`, the Python catalog tests and
`scripts/production_runtime_inventory.py --check` pass; exact-source
`rust-cloud.yml` is pending a push. Full migration **NOT_READY**.

<!-- native checkpoint 2026-11-07 S1 backups capabilities -->

Whole product Rust/Go migration remains ACTIVE / NOT_READY.

Native `GET /api/workspace/backups/capabilities` now returns the original
restorable-backup capability body from the Rust runtime: built-in encryption
(`age-v1`, all protection modes), the static schema/modes/contributors/
projection/limits description, and the external stateless-MCP contributor probed
over HTTP exactly like the original 2-second request (URL/token env, contributor
id + schema validation, "service unavailable" fallback). A Python-oracle test
covers both probe states against a real local contributor endpoint with
byte-exact bodies, crypto-helper stub parity, method routing, 401 and an unchanged
workspace. The committed machine inventory was regenerated and now shows one
fewer route only on Python (`--check` passes). Parent is the S1a native
backup-target capabilities source. Local rustfmt clean; exact-source
`rust-cloud.yml` is pending a push. Full migration **NOT_READY**.

<!-- native checkpoint 2026-11-07 S1 backup-target capabilities -->

Whole product Rust/Go migration remains ACTIVE / NOT_READY.

The first S1 read-only control route is implemented: native
`GET /api/workspace/backup-target-capabilities` answers the original capability
body from the native runtime's real target support (`s3TargetAvailable: true`,
`webdavTargetAvailable: false`, `supportedKinds: ["filesystem","s3"]`,
`reservedKinds: ["webdav"]`) with GET/HEAD and the shared OPTIONS/405 fallbacks.
An oracle test gives the Python subprocess a stub `boto3` module so both sides
advertise S3, then compares the byte-exact body, PUT 405 + `Allow: OPTIONS`,
OPTIONS 204 + allow list, unauthenticated 401 and an unchanged workspace; HEAD
is native-only because the Python TestClient path reaches the static catch-all.
The route reads no durable store, so it precedes the S0 ownership declarations.
Parent is the cloud-qualified source `9a74dc56`; exact-source `rust-cloud.yml`
for this commit is pending a push. Full migration **NOT_READY**: the rest of the
89 unmigrated native paths, the backup/restore/DR/resilience surface, ownership
inversion, platform packages, zero-Python workloads, full CI and Evidence
Assembly remain open.

<!-- native checkpoint 2026-11-07 exact-source cloud qualification -->

Whole product Rust/Go migration remains ACTIVE / **NOT_READY**. The first
exact-source cloud qualification of the migrated native-edge route slices is now
sealed: `rust-cloud.yml` run [42346115402](https://github.com/leizd/DeepSeek-Infra/actions/runs/42346115402) at revision `9a74dc56557b474eeef2990a6d032c788ba588ee` (tree
`29b0c5d4ae5eb15dea446ffa51f829730c520b08`) completed **success** for `Rust checks` (formatting, clippy with
`-D warnings`, complete workspace tests and the repository's native process
verifications) and `Rust coverage` (status PASS, 101877/122589 = 83.1045% lines
over the unchanged 80% floor, `sourceTreeDirty: false`). That source contains and
therefore re-qualifies four slices: public auth host/refusal semantics,
`POST /api/fetch-url`, `POST /api/auth/logout`, and `POST /api/download-save`
with the shared `route_support` module. Evidence is sealed under
`artifacts/native-20261107-download-save-route/` and the per-slice
`cloud-qualification.json` files.

Route coverage is unchanged in scope: 209 Python app routes, 99 Rust route
declarations, 103 Python routes without an explicit native route (14 of them
Go-served control/media families), leaving 89 genuinely unmigrated native paths:
71 `/api/workspace/*` backup/DR/resilience routes, 7 `/api/traces*|/trace/*`, and
11 top-level routes. The backup/DR workstream plan (S0-S8) is in
`workspace-backup-dr-migration-plan.md`.

Still open before any completion claim: the full 37-job CI and Evidence Assembly,
Go/Android-Go 95% coverage floors, desktop/Android/launcher packaging, zero-Python
clean-environment workloads, provider/persistence/fault matrices, the entire
backup/restore/DR/resilience surface, and removal of the Python production chain.
**NOT_READY.**

<!-- native checkpoint 2026-11-07 native download-save route -->

Whole product Rust/Go migration remains ACTIVE / NOT_READY.

`POST /api/download-save` now runs on the Rust edge: it resolves a generated
file through the shared `deepseek_policy::generated_files` id rule, cleans the
client name with the original rules (disk extension wins, doc-extension and
`下载`/`点击下载` removal, 60-char safe base, `document` fallback), finds the
next `name (2).ext` collision slot in `Path.home()/Downloads`, copies the bytes
and returns the original `{"ok","filename","path","downloadUrl"}` envelope.
Non-POST verbs keep the original catch-all / global-OPTIONS / FastAPI-405
behavior. A new `route_support` module now owns the shared `read_json_body`
contract, the `AppError.to_response()` / unhandled-500 envelopes and the three
routing fallbacks; `fetch_url_route` and `auth_logout_route` were refactored
onto it with no behavior change.

`tests/download_save_route.rs` runs the oracle and the native edge in separate
home directories under the same workspace root and compares fifteen cases
(six saves including the `(2)` collision sequence, both id refusals, body
errors, GET/PUT/OPTIONS routing, unauthenticated 401), every downloaded byte,
the complete Downloads tree and the unchanged workspace.

The previous combined source `6d7edf2d` (run `42343126498`) failed only the
Rust-formatting step because `cargo fmt --check` reorders `mod` declarations and
`auth_logout_route` was in the wrong group; this commit fixes the ordering,
adds the two new modules in sorted positions, and keeps `lib.rs` and every new
file `rustfmt --check` clean. The failure and fix are retained as prior-failure
evidence. Exact-source `rust-cloud.yml` for this commit is pending a push.
Full 37-job CI, Go/Android-Go floors, launcher/platform packages, zero-Python
workloads and Evidence Assembly remain open. **NOT_READY.**

<!-- native checkpoint 2026-11-07 native auth logout route -->

Whole product Rust/Go migration remains ACTIVE / NOT_READY.

`POST /api/auth/logout` is now served by the Rust edge: the original
`{"ok": true}` body plus the Python `SimpleCookie`-rendered expired token
(`auth_token=""; HttpOnly; Max-Age=0; Path=/; SameSite=Strict`), with GET/HEAD
answering the `/api/{path:path}` catch-all's flat 404, OPTIONS answering the
global 204 with both access-control allow lists, and other verbs answering
FastAPI's 405 with `Allow: OPTIONS`. Authentication stays in the shared edge
middleware. A five-case Python-oracle integration test compares the exact
statuses, bodies, `Set-Cookie` bytes, `Allow` header and OPTIONS
access-control header, and asserts an empty workspace. `rustfmt` is clean.
Exact-source `rust-cloud.yml` is pending a pushed commit.

A full Python-route audit (209 routes, recursive through included routers)
shows the remaining unmigrated top-level routes: `/api/semantic-cache`,
`/api/semantic-cache/status`, `/api/share-target`, `/api/traces*`,
`/api/compress-context`, `/api/download-save`, `/api/edge/reload`,
`/api/edge/route-preview`, `/api/mcp/external/tools`, `/api/rag/*` write routes,
`/share-target`, plus the whole `/api/workspace/*` backup/DR surface (~100
routes: restores, resilience, backups, backup-targets, disaster-recovery,
authority, catalog, capacity, exports, retention, rebalances). Go currently
serves only `/api/config`, `/api/mcp`, `/api/a2a`, `/api/cutover/status`,
`/api/control/status`, `/api/workspace/backup-policies*`, `backup-targets` and
`/api/media*`; every other unmatched `/api/*` request still reaches Go's
`GO_API_NOT_IMPLEMENTED` 501. Full 37-job CI, Go/Android-Go floors,
launcher/platform packages, zero-Python workloads and Evidence Assembly remain
open. **NOT_READY.**

<!-- native checkpoint 2026-11-07 native fetch-url route -->

`POST /api/fetch-url` is served by the Rust edge with the original `read_json_body` contract, Python URL coercion and original error envelopes; URL handling reuses the probe-verified `deepseek_policy::fetch_url` via `fetch_provider`. Non-POST verbs mirror the original catch-all/global-OPTIONS/method-refusal responses. A seventeen-case Python-oracle test seeds the real fetch cache and compares offline responses, method semantics and a single-file workspace. Reviewed local snapshot commit `573f4166b21edfce78be273761e44dfb5322132f`, tree `6bf07a2b36f4bc0e9602a08f55811fd5ce0a88aa`, parent `2a4f84b149d6f2e5e6ec4e86188bf151e0b33cc8`; rustfmt clean; **CLOUD_PENDING** a pushed `rust-cloud.yml`. Follow-ups: Python JSON diagnostics, global OPTIONS/CORS before auth, real-network route evidence. Full migration **NOT_READY.**

<!-- native checkpoint 2026-11-07 native fetch-url route -->

Whole product Rust/Go migration remains ACTIVE / NOT_READY.

`POST /api/fetch-url` is now served by the Rust edge. The route reproduces the
original `read_json_body` contract (declared `Content-Length` with Python
`int()` parsing and the `Invalid Content-Length` refusal, the 2,000,000-byte
bound, empty-body and non-object errors), Python's `str(url or "")` coercion and
the `AppError.to_response()` / unhandled-500 envelopes, then calls the already
probe-verified `deepseek_policy::fetch_url` through `fetch_provider` (SSRF
check, DNS-pinned connection, redirect revalidation, cache, readable-text
extraction). Non-POST verbs mirror the original routing: GET/HEAD answer the
`/api/{path:path}` catch-all's flat 404, OPTIONS answers the global 204 with both
access-control allow lists, and other verbs get FastAPI's 405 with
`Allow: OPTIONS`. A seventeen-case Python-oracle test seeds the real
`fetch-url-<sha>.json` cache and runs offline under a shared workspace root,
covering the cache-hit success envelope, all URL/body refusals, method
semantics, the unauthenticated 401 and the 2,000,001-byte 413; it also asserts
the root gains exactly the cache file. `rustfmt` is clean. Exact-source
`rust-cloud.yml` is pending a pushed commit.

Recorded narrowings: Python JSON syntax-error messages are not byte-ported
(status/code compared), real-network success for a public host is covered by the
existing policy parity probe, and unauthenticated OPTIONS/PUT still pass through
the auth middleware before routing. Full 37-job CI, Go/Android-Go floors,
launcher/platform packages, zero-Python workloads and Evidence Assembly remain
open. **NOT_READY.**

<!-- native checkpoint 2026-11-07 public auth semantics -->

Public-route auth Host allow-list and flat refusals now match the original contract (`require_api_auth`): Host checked before the token on `/api/*`, `/v1/*`, `/mcp` and `/a2a*`; `allowed_auth_hosts` includes a ported `local_ip()` (UDP probe with the oracle's `is_lan_ip` rules and a 30-second cache; Windows `ipconfig` scan recorded as a narrowing). A twenty-case Python `TestClient` oracle test compares statuses, refusal bodies and content types; local model-vs-oracle crosscheck 20/20 PASS and rustfmt clean. Reviewed local snapshot commit `2a4f84b149d6f2e5e6ec4e86188bf151e0b33cc8`, tree `c72ed31f7c89f601d0498969ca7b3acc54d5018f`, parent `4394329d760eacf34656dc7d464f24e783c8565b`; **CLOUD_PENDING** a pushed `rust-cloud.yml`. Follow-ups: `/rag/*` sidecar auth, unknown `/api/*` catch-all parity, route-vs-auth ordering. Full migration **NOT_READY.**

<!-- native checkpoint 2026-11-07 public auth host and refusal semantics -->

Whole product Rust/Go migration remains ACTIVE / NOT_READY.

Public-route authentication now matches the original contract: the caller's
`Host` is validated against the oracle allow-list before the token on every
`/api/*`, `/v1/*`, `/mcp` and `/a2a*` route, both refusals are the flat
`{"error": ..., "code": ...}` documents, and `allowed_auth_hosts` includes the
machine's LAN address via a ported `local_ip()` (UDP probe, oracle `is_lan_ip`
rules, 30-second cache; the Windows `ipconfig` scan is recorded as a narrowing).
Missing `Host` headers are treated as internal because real HTTP/1.1 and HTTP/2
requests always carry one. A twenty-case Python `TestClient` oracle integration
test compares statuses, refusal bodies and content types, including localhost,
host-with-port, foreign hosts with and without a valid token, the oracle-detected
LAN address, wrong-method ordering, `/mcp`/`/a2a`/`/v1` and valid-token success
statuses; the local model-vs-oracle crosscheck passed all twenty cases and
`rustfmt` is clean. Exact-source `rust-cloud.yml` is pending a pushed commit.

Recorded divergences for follow-up: the `/rag/*` sidecar endpoints stay
unauthenticated on the native edge, unknown `/api/*` paths proxy to Go 501
instead of the original catch-all, and auth still runs before route matching for
wrong-method/unknown paths (which the oracle's catch-all happens to mirror for
`/api/*` but not for every method). Full 37-job CI, Go/Android-Go floors,
launcher/platform packages, zero-Python workloads and Evidence Assembly remain
open. **NOT_READY.**

Exact-source rust-cloud qualification of the native `/api/mcp` status route: run `42331664556` success (checks + coverage) at commit `4394329d760eacf34656dc7d464f24e783c8565b`, tree `b4d799698efeb73fcafbf46325dcdac86e3f9650` — 1825 Rust tests, 101520/122241 = 83.0490588264167% against the unchanged 80% floor, `sourceTreeDirty=false`, and `mcp_status_matches_the_oracle_without_creating_a_store ... ok` in both job logs. Full 37-job CI, Go/Android-Go 95% floors, native launcher multipart process acceptance, auth error-envelope parity, OCR credential custody, processing recovery, eval engine, launcher packages, zero-Python workloads and Evidence Assembly remain open. **NOT_READY.**

<!-- native checkpoint 2026-11-07 native mcp status route -->

Native `GET /api/mcp` implements the original `mcp_status()` document in the Rust gateway (environment precedence, capability validation with unknown→full fallback, native tool-catalog counts, expose flags, ordered client servers, Python int/float parsing and clamps), ahead of the Go catch-all under the existing `/api/` auth, with HEAD 200 / 405 `Allow: GET, HEAD` and no workspace writes. A Rust integration test replays ten environment families against a fresh Python `mcp_status()` oracle and asserts the full body plus 401, query invariance and an empty tree. Reviewed local snapshot commit `4394329d760eacf34656dc7d464f24e783c8565b`, tree `b4d799698efeb73fcafbf46325dcdac86e3f9650`, parent `eec2853f653594289951790fb8b93b91f62a7fd0`: rustfmt clean, oracle cross-check 10/10 PASS, no local Rust compilation; **CLOUD_PENDING** a pushed `rust-cloud.yml` at the exact commit. Remaining status block `/api/semantic-cache/status`; the ordered chain otherwise unchanged. **NOT_READY.**

<!-- native checkpoint 2026-11-07 native mcp status route -->

Whole product Rust/Go migration remains ACTIVE / NOT_READY. All original server,
desktop, Android, background, retained-function, unique-writer, recovery,
zero-production-Python/server-TypeScript and original MCP requirements remain in
scope.

Base is the three-workflow-qualified commit `eec2853f653594289951790fb8b93b91f62a7fd0`
(tree `094d9a047669b13922db019f37d07f4dd9ff23be`).

The diagnostics status block for the MCP hub is now implemented natively:
`GET /api/mcp` returns the original `mcp_status()` document from the same
environment inputs (enabled, capability with unknown→full fallback, native
tool-catalog tool count scoped to that profile and zero when disabled, expose
flags, and the complete outbound client configuration with Python's integer/float
parsing, clamps, ordered server list and per-server timeout overrides). The route
sits ahead of the Go `/api/*` catch-all under the existing `/api/` auth layer;
HEAD is an empty 200, other methods are 405 with `Allow: GET, HEAD`, and no store
is created. A Rust integration test replays ten environment families against a
fresh Python `mcp_status()` oracle and asserts the full body plus 401, query
invariance, 405/HEAD and an empty workspace tree.

Local: rustfmt clean; the ported algorithm matched the real oracle on every case;
oracle runs created no files. Native compilation remains cloud-only, so this
checkpoint claims no compiled result. Exact-source `rust-cloud.yml` (workspace
tests, clippy, unchanged 80% coverage floor) is pending a pushed commit.

Remaining status block: `/api/semantic-cache/status`. The ordered chain still
requires request-bound OCR credential custody, processing process-kill and
intermediate recovery, eval report engine, launcher/platform packages,
zero-Python workloads, full 37-job CI, platform/provider acceptance and Evidence
Assembly. **NOT_READY.**

<!-- native checkpoint 2026-11-07 multipart process parity -->

Whole product Rust/Go migration remains ACTIVE / NOT_READY. All original
server, desktop, Android, background, retained-function, unique-writer,
recovery, zero-production-Python/server-TypeScript and original MCP
requirements remain in scope.

Exact-source base is branch `codex/native-media-patch-json-diagnostics-20261106`
tip `5548113da591238c34047fcf4a9f35197e99ed76`, tree `074eb417c1d679d385840609e5061982bae8a9d2`, whose three cloud workflows are green (Rust
`42187574976`, media development `42187591554`, Windows `42187607273`). The
preserved root checkout is unchanged.

This slice closes the permanent multipart `503 MEDIA_PROCESSING_NOT_READY`
refusal. Multipart ingestion now runs the original `process`/`ocrEnabled`
options over the existing Go-admitted CREATE followed by the same explicit
PROCESS effect as `POST /api/media/{id}/process`: original query/form
precedence, per-file ordering with retained earlier effects, one derived OCR
correlation identifier per stored file, processed response record, original
success correlation header, and `EFFECT_UNKNOWN` for uncertain effects. A
caller-supplied OCR key override for image/PDF is refused before storage until
request-bound native credential custody exists; webpage/audio/video keep the
original ignore-the-key behavior.

Local: gofmt clean, `go vet` PASS, full `go test ./internal/api
./internal/media ./internal/worker` PASS (api 237s), 207 Python media/verifier
cases PASS including the original ASGI process=true observation, Ruff and
targeted mypy PASS. The new cloud verifier cases compare exact processed
records, stored media, source hashes and segment read-back on both real routes.
`./internal/store` full local run timed out at 603s on this constrained host
and is not changed by this slice.

No native compilation, Docker, provider or device workload ran locally and no
cloud result is claimed.
The reviewed local snapshot is recorded in
`artifacts/native-20261107-multipart-process/manifest.json` (local only, not
pushed, cloud pending). Exact-source Go race/95% floors, Rust 80%, Windows,
real launcher HTTP process cases, recovery/process-kill, OCR credential
custody, aggregate capacity/backup interactions, launchers/platforms,
zero-Python workload and Evidence Assembly remain required. Exact-source cloud qualification: Rust `42323068395` (checks+coverage success, 83.0374704956727%, 1822 tests), media development `42323075782` (media-go `-race` PASS, 115 tests incl. eight new multipart process subcases), Windows `42323082715` (windows-app PASS) are green at commit `eec2853f653594289951790fb8b93b91f62a7fd0`, tree `094d9a047669b13922db019f37d07f4dd9ff23be`. Full 37-job CI, original Go/Android-Go 95% floors, native launcher multipart process=true HTTP acceptance and all remaining chain items stay open. **NOT_READY.**

<!-- native checkpoint 2026-11-05 retained media values -->

Whole product migration remains ACTIVE / NOT_READY. All original server,
desktop, Android, background, retained functions, unique writer, recovery,
production runtime and original MCP acceptance requirements remain in scope.

The original selected-public-normalization commit f842fce5 passed that case in
both Rust modes of run 41961153815. Each mode still observed 26 retained-value
failures among 35 cases. The exact logs and named results are preserved.

Gateway reads now use an iterative lossless arena before selecting or encoding
media. Decimal integers remain exact, floats undergo IEEE parsing, and UTF-16
units survive until business normalization and strict response construction.
Private stored/public spools retain source ordinals and digest-checked bytes.
Collections complete selected public normalization in source order then sort by
Python scalar order. Home normalizes the whole collection, loads its remaining
sections, and encodes the selected window. Segments require the public lookup. Media and home read denials preserve the
original 401 response, and the stream verifies its final chunk before delivery.

A separate original TCP proof adds 16 authenticated requests and two auth denials for output boundaries, including
unencodable off-window records, a legal segments read for the same record,
stable scalar sorting, and normalization errors preceding response encoding.
The cloud process probe retains the prior 26 generations and adds 37 cases,
152 authenticated GETs, 152 HEADs and 304 auth denials. Home success compares
its media window/count and ok flag; other results compare complete bodies.
Windows includes 61 parser and 43 spool cases across the existing graphs.

Repr printability and lowercase mappings use the cloud Python 3.12 oracle's
Unicode 15.0.0. Float parsing handles balanced long exponents and uses the
already locked Ryu formatter for ties to even. The wire probe rejects redirects,
checks HEAD bytes directly, and compares exact numeric response tokens. The
existing process corpus retains its 15 minute limit and the extended corpus
has its own time allowance for the real writer lease waits. Per-interpreter and host MIME database variation remains open.
Worker mutations, durable images/recovery and wider native protocol support for
retained values require separate qualification. Current-source standalone Rust,
coverage, actual sockets, source CI, controlled platforms, Rust/browser push,
PR candidate, and the full release remain pending until observed on this source.

<!-- native checkpoint 2026-11-05 original selected public normalization -->

Whole product migration remains ACTIVE / NOT_READY. All original server, desktop,
Android, background, retained features, unique-writer/recovery, zero-production-
Python/server-TypeScript and original MCP requirements remain required.

A real isolated original TCP replay of13 requests proves that later stored path
./C:/x.png is accepted by first normalization, but fails public normalization as
C:/x.png. Full list and that item's detail/segments fail400; selecting an earlier
legal item or filtering the later row out succeeds200. The earlier native-only
helper incorrectly made find(first) fail. This correction retains that regression
with the original selected outcomes and complete-list/window errors, including
limit0; no test is removed. Windows spool43/parser49, prebuild and original
10minute validation remain required with only the renamed case/step hash rebound.

The gateway now completes first normalization for all raw rows, then public
normalization for the selected detail/filter results. Home windows still validate
the entire public collection before selecting their limit. Collection public
normalization completes before response construction. Segment reads require the
same public get_media lookup as the original route. Source bytes remain read-only.
The real default-launcher process probe also replays both original variants,
checking11 authenticated GETs+11 HEADs+22 auth refusals and unchanged media/auth
bytes with two additional writer generations. These actual native probes are
unqualified until this exact source really executes them; all previous probes stay.

Parent6278f3a0 has34 original-value regressions plus a lossless numeric-comparison
control in the existing full Rust run41952489148. Retained numeric/UTF-16 handling,
all-width memory, actual media processing/GUI, authority/recovery and physical/end-
user platform acceptance remain incomplete. Parent c56bb3ca's full Rust, CI37+
Evidence50 and controlled Windows/Mac/Android reports apply only to that parent.
No original coverage floor or effect-recovery invariant is relaxed. Original dirty
source/data remain preserved, native builds/caches stay in cloud, and only reports
return. This is not a release, production switch or full migration completion.

The read probe also compares401 GET bodies and JSON boolean/number types,
retains arbitrary integers in offline comparisons, and waits for identity-fenced
children plus native guardian completion even after a launcher timeout or failed
process discovery. Native guardians keep their own pidfd/subreaper custody;
process-group checks use signal0 only. These verifier changes remain cloud-only.

<!-- native checkpoint 2026-11-04 complete retained HTTP oracle regressions -->

Whole product Rust/Go migration remains ACTIVE / NOT_READY. Every original
server, desktop, Android, background, retained feature, unique writer, recovery,
zero-production-Python/server-TypeScript and original MCP requirement stays open
until its own exact-source evidence proves completion.

Parent c56bb3ca now has a complete standalone Rust workflow:1763 passes, sole
original Redis ignore,82.803445% lines,49 checks and11 coverage gates. Its actual
144182145-byte library PATCH completed in8.142351seconds under the unchanged
10second deadline and retained610 records after restart. Windows/Mac controlled
smoke6/6 and Android controlled emulator6/6 (70 instrumentation+25 AppUID custody)
are verified for that parent only. Older f264e381 full CI passed37/37 and Evidence50
with original Go/Python95 and Rust80 floors; current parent CI has its own run.
These proofs do not qualify this changed source or a PR merge candidate.

This source adds34 distinct native GET-renderer regressions from170 real isolated
original TCP HTTP observations, with full expected bodies and source/digest binding.
All34 cases check four native roles:full collection, selected detail, an independent
legal detail and a filtered legal collection. Original401 auth refusals remain in
the frozen fixture and original socket replay; these private renderer unit tests
are not a full authenticated native socket or browser qualification. Existing
Windows spool inventory extends8 to43 (34 original cases plus a lossless-number
comparison control) with every original test retained; parser49,
all five prebuild graphs, original10minute validation and all other gates stay.
The two separately pinned Windows additions remain excluded from the unchanged
original job hash8108d2be...ac537. Production Rust/Go and Proto are unchanged.

Fixtures include the local original2048-depth observations; this does not prove
all supported original interpreter boundaries. No blanket new depth/number/Unicode
admission cap, fixture reduction or production Python fallback is authorized.
New native regressions are not yet qualified and may expose real retained-value
failures. Full winning numeric/UTF-16 normalization and actual process parity,
all-width memory, media processing/GUI, authority/recovery and physical/end-user
platform acceptance remain required. The original dirty checkout/data stay intact.
Native builds/caches stay in cloud and only reports return. No release or cutover.

<!-- native checkpoint 2026-11-04 raw capture result type -->

Full product migration remains ACTIVE / NOT_READY. Source35680c0c run41822512132
checks job126548906137 reached the unchanged pinned Clippy gate and failed only
on the private Capture::finish complex tuple type. This source names the same
writer/offset/length/hash result CapturedRecord. Buffer/sink flushes, digest
finalization, writer restoration and SQLite index ordering stay identical.
All production/test/gate bytes except that type spelling and this checkpoint
remain unchanged. The source uses no lint suppression or skipped case. Parent
coverage keeps its original run handle and is not borrowed for current-source
qualification. Current cloud native compilation/runtime is still required.
All earlier raw/lossless normalization, product/platform/recovery/authority,
zero-production-Python and original MCP obligations remain required. Original
dirty checkout/data stay intact; all native builds/caches remain cloud-only.

<!-- native checkpoint 2026-11-04 raw media read-spool separation -->

Whole server/desktop/Android/background Rust+Go production migration remains
ACTIVE / NOT_READY; every original capability, gate, floor and recovery obligation
stays required. Source904bfadc actual cloud run41798478357 fixed the original
clock/MIME assertions in both test modes (six new passes, five remaining duplicate
failures), with no ignored or removed tests. This source targets those remaining
original duplicate-media/record/nested-key semantics.

Initial media validation now writes only raw known-field spans to a temporary
opaque read-only RawRecords facade. It validates full syntax/UTF-8/I/O and resolves
the final media array before decoding any winning record. Capture occurs only on
logical byte consumption with a fallible sink, preserves raw escape/number spelling,
avoids read-ahead and negative replay, and flushes buffer/sink before indexing or
truncation. Only normalized Records expose mutation/emission. Raw and normalized
record reads keep length/digest verification. Deferred iterative dictionary
selection uses Python UTF-16 key equality and first-insertion/last-value order,
including literal non-BMP versus escaped surrogate-pair names. Three explicit
node-selection cases extend the retained Windows parser inventory in both graphs.
Existing source/normalized failures, flush-only failures before index publication,
and changed raw bytes remain hard failures.

A separately replayed original boundary also proves read_text UTF-8 decode errors
propagate rather than produce an empty store. Worker invalid UTF-8 is now an error;
malformed JSON keeps its original empty result, gateway typed behavior is retained.
The original native empty assertion was contradicted by real original-reader
outputs and corrected, not preserved as a legacy-native oracle.

Parent f264 standalone Rust workflow is qualified at1749 passes, sole original
Redis ignore,82.777530% lines,49 checks and11 coverage gates. Its144MB controlled
PATCH completed in7.097155seconds under the original deadline. Full CI was still
running Go race; Android passed6/6; Windows timed out while compiling a caller-graph
test binary. A new bounded20minute no-run prebuild covers all five exact feature
graphs before the unchanged10minute real validation. The original Windows job hash
stays8108d2be...ac537 after removing only the two separately pinned additions.
No runtime case, deadline, dependency, profile, Proto or original floor is relaxed.
Those parent reports never qualify this changed source.

Fresh scoped read-only code/CI reviews found no concrete issues; cross-model CLI
was skipped in autonomous continuation. Native compilation/runtime and current
platform acceptance still require this exact snapshot. Winning nonfinite/surrogate
normalization beyond the explicit fixtures, all-width memory, full media processing,
authority/recovery, physical/end-user platform acceptance, zero production Python/
server TypeScript and the original MCP test engine remain required and incomplete.
Original dirty checkout/data are preserved. Native builds/caches stay in cloud;
only reports are retrieved. This checkpoint is not a release or production switch.

<!-- native checkpoint 2026-11-04 original MIME and clock correction -->

Full product migration remains ACTIVE / NOT_READY. Source4e29505c cloud run
41794728527 compiled and passed Clippy, then its coverage-mode policy tests
exposed10 failures among11 new original-Python regressions. The checks-mode
handle is preserved and observed separately; no uncertain run is restarted.

This source corrects two normalizer expressions: original timestamps are
calculated before invalid-path rejection, and MIME fallback reads the original
raw path before normalization. No other production expression, test, fixture,
workflow, profile, dependency, Proto, timeout or coverage floor changes. The
clock and four raw-path MIME assertions stay mandatory. Five other duplicate-
selection inputs still require raw/lossless record spooling; this source does
not claim those solved and does not suppress or ignore their regressions.

Fresh scoped adversarial review found no issue in the two-line unit. External
model review was skipped for autonomous continuation. Native qualification must
be re-established at this exact source; inherited offline393/mypy1020 evidence
is limited to byte-identical Python/test/fixture sources. Parent f264 coverage
and controlled media HTTP reports are not child qualification. All original
server/desktop/Android/background, authority/recovery, zero-production-Python
and MCP test-engine obligations stay open. Original dirty checkout and real
data stay intact; all native compilation and caches remain cloud-only.

<!-- native checkpoint 2026-11-04 original winning-field and clock diagnostics -->

Full server/desktop/Android/background Rust+Go production migration remains
ACTIVE / NOT_READY, with every retained function and original gate still required.
This source adds 11 independent native regressions against actual unchanged
original Python behavior: four raw-path MIME cases, three final media-array cases,
three duplicate-field cases and one fake-clock ordering case. The original reader
accepts all ten documents; after skipping an invalid-path row, the next valid row
uses the second clock value. The deep losing-array fixture uses500 levels already
covered in the original supported Python CI range, without imposing a native cap.

Only a clock dependency was extracted from the existing Rust normalizer for this
diagnostic snapshot. Its production clock, expression order and body tokens are
unchanged; the source does not yet fix the exposed behavior. Both worker and
gateway results are evaluated before assertions. Every existing native test stays
in the inventory. The added Windows parser group includes the new11 names in
both caller graphs; the original Windows job bytes, CI, profiles, dependencies,
coverage floors, deadlines, Proto and authoritative writer boundaries stay intact.

Parent f264e381b5c7980281d013f95d94e1fc10eed4a8 has a separately verified
coverage job:1749 passed, sole original Redis ignore,15 crates and82.777530%
lines at the unchanged80% floor. Parent full Rust HTTP gates were still pending
when this diagnostic checkpoint was prepared. Ancestor f000759b fullCI37/37 and
Evidence50 are not current-source qualification. The new regressions need actual
cloud execution, then repair and exact-source original verification. Raw/lossless
spooling must preserve escapes, separate raw from emission-capable normalized
records, resolve duplicate keys and preserve actual clock ordering; the reviewed
four design findings remain actionable. Full media processing/recovery/authority,
remaining JSON domains, platforms, zero production Python/server TypeScript and
original MCP test-engine requirements remain open. All native builds/caches stay
cloud-only; original dirty checkout and real data are preserved.

<!-- native checkpoint 2026-11-04 pinned Clippy correction -->

Whole product migration remains ACTIVE / NOT_READY. At source
`8aa6721d7610cf31599f9f450b1383cb4633c317`, Rust cloud run 41788650911
checks job 126436577030 failed its unchanged pinned Clippy gate on
`nonminimal_bool` and `explicit_auto_deref` in document-key recognition.
This source changes only those two equivalent expressions and this checkpoint.
Original tests (including the 23 individual regressions and 328-case actual
Python matrix), production behavior, dependencies, profiles, workflows, deadlines
and floors remain unchanged. The previous coverage job retains its original
handle; it is not restarted or borrowed to qualify this source. Current native
compilation/runtime verification is required at this exact new commit.

The original dirty checkout and real data remain intact. All native builds and
caches stay cloud-side; only reports are retrieved. All earlier unfinished full
product, retained JSON domain, authority/recovery, platform, zero-production-
Python and MCP test-engine obligations remain required.

<!-- native checkpoint 2026-11-04 ordinary Python media JSON -->

The full server/desktop/Android/background Rust+Go production migration remains
**ACTIVE / NOT_READY**. This checkpoint does not waive any retained function,
original gate, original coverage floor, authority/recovery obligation, or platform
acceptance. Original MCP `start_test_run` compatibility is still incomplete under
the unchanged zero-production-Python requirement.

This source replaces serde-private dictionary interpretation with ordinary JSON
object semantics in the temporary media reader, digest-checked record spool and
native after-image reader. Only the original schema's 11 record fields are
materialized; all other values are fully validated with iterative heap frames.
Ignored NaN/Infinity/-Infinity, valid large exponent spellings, escaped surrogate
code units and deep ignored containers do not acquire serde-specific rejections.
Complete document/EOF, last duplicate media key, deferred normalization, source
I/O/UTF-8 precedence and private-spool failure/digest checks remain mandatory.

The diagnostic parent `2eebc140c77b9ddeeb3aa5e053da0d76ecea13c8`
freezes 23 actual-original-Python regressions. Cloud run 41786250876
confirmed 19/23 failures in both checks and coverage, after successful compilation
and Clippy. A further 328-case original-reader
matrix replaces the old serde oracle in four existing named tests. It includes
every original depth 0..133 and added 140/200/500 cases, ordinary private-tag keys
inside retained source/metadata, and duplicate projected fields. Local Python
oracle/flow checks passed (381). Fresh read-only parser/value/test reviews found
no remaining actionable issues; cross-model CLI was skipped in this autonomous
continuation. Native compilation/runtime acceptance is still required on cloud.

Ancestor `f000759b44d5fb939c84e652866fca82cf47f517` independently passed
37/37 full CI jobs and 50 Evidence artifacts: default Go 95.030198%, Android Go
95.017774%, Python branch 95.580477%, Rust lines 82.718282%. Those reports do not
qualify this changed source, Rust/browser push or a PR merge candidate. Retained
non-finite numbers, unpaired surrogates and other original JSON-domain gaps,
all-width memory, full media processing/authority/recovery and complete product
acceptance remain open. All Rust/Go/container/platform builds stay in cloud;
only reports are retrieved. The dirty original checkout and real data stay intact.

## 2026-11-04: original-reader JSON regressions before native repair

This diagnostic source snapshot adds23 independent Rust cases backed by actual
original Python `_load_store` / `list_media` observations:22 retain a media row,
and one ordinary private-tag object used as `media` remains a non-array and
returns empty. Both worker and gateway observations run before each assertion.
The fixtures cover discarded numeric domains, ordinary private dictionary
keys, original admitted nesting and schema-ignored surrogate fields. The old
native Value decoder is not the acceptance oracle. None of these tests is
ignored or marked as an expected failure. Existing assertions remain intact.

Production Rust/Go/Python, Proto, Cargo profiles/dependencies/lock, original
coverage floors and Rust cloud commands remain byte-identical to parentf000759b.
Only the additional Windows parser corpus grows by23 names; all original
Windows steps remain frozen. Local offline/source checks do not establish
native compatibility. Execute the reviewed exact snapshot in GitHub Actions,
preserve actual regression evidence, and then repair the reader in a later
source snapshot. Do not relabel compiler errors or older-source passes as
these required original-function cases passing.

Parentf000759b has completed standalone Rust and controlled Windows/macOS /
Android qualification; its original complete CI41766346063 remains separate.
No parent result qualifies this new diagnostic source. The original workspace
HEAD/index and163 guarded entries remain preserved. Native compilation/tests,
Docker and platform builds stay in the cloud; only reports return locally.
No main merge, product release, PR operation or production-data change is
included. Full migration stays ACTIVE/NOT_READY. All original retained JSON
and domain behavior, MCP test-engine, unique signed writers/cutover/Fleet/proof,
unknown effects, complete recovery/rollback/width/power-loss and actual full
product/provider/model/physical-platform/zero-Python acceptance remain required.

---

## 2026-11-04: discarded Unicode escapes use the original Python oracle

The latest exact-source Rust cloud run for `c2b00a2a` failed a newly added
test that incorrectly treated the previous native reader as the compatibility
oracle. Actual original Python `_load_store` and `list_media` retain a legal
record when unused document keys, values or non-object media items contain
escaped lone UTF-16 surrogates. The new fixed fixture executes those original
functions on 21 isolated documents: 17 retained results and four malformed
escape/control inputs with empty results. No production data is used.

The bounded shared reader now accepts these code-unit escapes only in strings
that it discards. Captured/retained strings still use strict UTF-8 decoding;
hex-digit validation, JSON grammar, raw UTF-8 and complete-source/error checks
remain. Regression coverage compares gateway raw rows, worker normalized rows,
normalized-image re-read, sorted windows, detail, raw membership and complete
streamed responses with the actual Python fixture. The cloud process probe
keeps every original case and adds actual authenticated list/detail/filter GET
and HEAD requests for all 21 inputs, with stopped-process seeding, writer-fence
advance and unchanged source/auth across restarts. The additional Windows case
inventory grows by one; every original Windows step and original coverage
floor remains. Native execution is PENDING for this new source, not implied
by the offline oracle, Rust formatting or historical cloud passes.

The original workspace HEAD and all 163 guarded entries remain unchanged.
Rust/Go compilation, tests and Docker verification stay in GitHub Actions;
only reports return locally. No main merge, release, production-data operation
or PR action is included. The full product migration remains ACTIVE/NOT_READY.
Full original-Python JSON parity is still required for retained/schema-ignored
surrogates, private JSON tag objects, non-finite numeric domains and nesting;
this slice does not close those gaps. All retained functionality, the original
MCP test engine, unique writers, signed custody/cutover/Fleet/proofs, unknown
remote effects, full recovery/rollback/power-loss/width/cancellation, all actual
server/desktop/Android/browser/provider/model paths and exact-source original
CI/Evidence/platform/coverage/performance/release gates remain mandatory.

---

<!-- native-20261104-media-valid-fixtures:start -->
## Current checkpoint: make new positive media fixtures valid, 2026-11-04

Working branch: `codex/native-media-valid-fixtures-20261104`, based on exact source
`cf315d10c5b68d910b010a402227949e6861a69f`.
Historical source d3b06946 run 41744758477 coverage job 126294859284 reached actual
gateway tests: 250 passed, one new streamed-collection test failed because fixture
IDs a/b were rejected by the existing 4-character minimum. The base source retains
that identical fixture file. Original Python normalization independently rejects
a/b/one/two and accepts media_alpha/media_beta/media_one/media_two. This is invalid
positive test data; production admission rules remain unchanged.

Use legal IDs in streaming, cancellation and corruption fixtures, require the
positive row factory to normalize successfully, and require the original collection
oracle to retain both rows. Correct the worker comparison's one/two IDs and require
its independent original normalizer to retain all three rows; these were likewise
short invalid fixtures. Preserve every existing case name and behavioral assertion,
including filtering, exact bytes/headers, status-only HEAD, cancellation cleanup,
corrupt-spool failure and duplicate-first semantics. No production Rust changes.

Only two Rust test files and three append-preserving task checkpoints change.
All production code, three digest tests, dependencies/lock, profiles, workflows,
thresholds, features, admitted inputs, deadlines and protocols are unchanged.
Native results on this exact source are still pending; historical or base results
do not qualify it. Keep observing the original base run 41746583402 without restart
until each job is terminal. Whole-product readiness remains **NOT_READY**, and all
preceding retained-function/ownership/recovery/platform/browser/provider/release
gates remain required. Preserve original HEAD and163 guarded entries; no local
native build, cache/image/volume download, main merge/release/production-data or
out-of-schedule PR action is included.
<!-- native-20261104-media-valid-fixtures:end -->

<!-- native-20261104-media-worker-imports:start -->
## Current checkpoint: worker imports after shared record relocation, 2026-11-04

Working branch: `codex/native-media-worker-imports-20261104`, based on exact source
`d3b06946cdd5cfe29916b82578063b0af7c20cde`.
Checks job 126294859469 in run 41744758477 reached the worker and failed the
unchanged `-D warnings` gate on unused imports left by record relocation. Its
terminal raw log and source/run/job/hash receipt are retained. Coverage job
126294859284 was independently verified live at the recorded observation; keep
that exact handle and collect its eventual result, without restart or treating
an observation timeout as termination. No parent result qualifies this source.

Retain the production DigestWriter re-export, import DigestReader only for the
existing tests, remove the unused WriteSeek re-export and redundant parent SHA2
import (the test module already imports SHA2). The common streaming digest code,
worker image identities, all three original digest tests and every other test,
profile, dependency/lock, feature, workflow, threshold and deadline are unchanged.
An exact inverse rewrite restores the parent worker file. Only this import file
and three append-preserving task checkpoints change; no lint suppression is added.

Native compilation/tests/coverage and controlled HTTP capacity/memory are pending
for this source. Full product readiness remains **NOT_READY** and all earlier
retained functionality, ownership, recovery, platform/browser/provider and release
gates remain required. Preserve original HEAD and163 guarded entries; no local
native build, compiler cache/image/volume download, main merge/release/production
data or out-of-schedule PR action is included.
<!-- native-20261104-media-worker-imports:end -->

<!-- native-20261104-media-parser-build-fixes:start -->
## Current checkpoint: combine three observed cloud compilation corrections, 2026-11-04

Working branch: `codex/native-media-parser-build-fixes-20261103`, based on exact
source `7c97e6dd76c279a70a79f4ebe1b4352ea28ce739`.
Parent run 41642403830 is terminal: checks job 125938966298 failed on two Clippy
lints, and coverage job 125938966754 failed compiling one new fixture format
string (two placeholders, one argument). The prior byte-reader signature errors
were absent. Both terminal raw logs and source/run/job/hash receipts are retained;
no native tests, coverage score, capacity or memory were qualified or restarted.

This direct child combines the two prepared production lint cleanups with the
fixture escaping correction. Elide the Numeric visitor lifetime and retain the
early Storage failure return with an explicit if-let before source/UTF8 fallback.
Escape the literal empty object in the existing mixed media-array fixture;
retain its real row placeholder, all assertions and every case name. The already
frozen lint-only prototype dbc652d71b73e8576d51e95b323dc39b82bdd90f remains in
artifacts but was never uploaded or dispatched. No native tests are removed.

Only those two Rust files and three append-preserving task checkpoints change.
Profiles, dependencies/lock, workflows, features, thresholds, input domains,
protocols, deadlines and runtime data remain unchanged. Source scope, formatting
and doc links precede a new exact-source cloud run. All new native results are
pending; full product readiness remains **NOT_READY** with every earlier retained
functionality/ownership/recovery/platform/browser/provider gate still required.
Original HEAD and163 guarded entries are retained; no local native compilation,
compiler cache/image/volume download, main merge/release/production-data or
out-of-schedule PR action is included.
<!-- native-20261104-media-parser-build-fixes:end -->

<!-- native-20261103-media-byte-reader-fix:start -->
## Current checkpoint: cloud compilation correction, 2026-11-03

Working branch: `codex/native-media-byte-reader-fix-20261103`, based on exact
source `996115f40276e5e317f4aab84228d19f3dfeaac0`.
The parent Rust source-dispatch run 41640268529 failed compilation in both checks
and coverage: the owned `Input` field selected `std::io::Read::take(self, u64)`
instead of its identically named byte-consumption helper. The raw logs and
source/job/run/hash receipts are preserved; no tests, capacity or memory results
were qualified, and the failed run was not restarted.

This correction renames only that helper and its 25 call sites to `next_byte`;
all Option::take calls, parsing branches, features, limits, deadlines, profiles,
interfaces and tests remain unchanged. An exact inverse rewrite reconstructs
the parent Rust file. The existing twelve parser and seven gateway cases plus
all original tests still require exact-source cloud execution. Native compilation
is pending; no parent result qualifies this new source. Full readiness remains
**NOT_READY**, with the entire preceding checkpoint and all whole-product gates
retained below. Original HEAD/163 guarded entries and runtime data are preserved;
no local native build, cache/image/volume download, main merge/release/production
data or out-of-schedule PR action is included.
<!-- native-20261103-media-byte-reader-fix:end -->

<!-- native-20261103-media-gateway-streaming:start -->
## Current checkpoint: bounded gateway media reads, 2026-11-03

Working branch: `codex/native-media-gateway-streaming-20261103`, based on exact
source `00a11f3d1c387c49709ce4554eb2cec5496c3ac8`.
This checkpoint is source-reviewed and awaiting compilation and cloud results.
No parent result qualifies this changed source. Full readiness remains **NOT_READY**.
Earlier dated checkpoints below are historical and retained byte for byte.

The parent independently passed all 37 original CI jobs and 50 Evidence Assembly
artifacts. Go default coverage was 16521/17385 (95.030198%), Go Android
16840/17723 (95.017774%), Python branch 83524/87385 (95.581622%), and CI Rust
96964/117325 (82.645642%); original 95%/80% floors were retained. Its unchanged
10-second controlled PATCH succeeded in 8.587913 seconds against a 144182145-byte
library with all 600 large metadata rows retained after a full restart. The HTTP
request itself was 76 bytes. These are parent source-dispatch results, neither
push/browser validation nor a PR merge-candidate qualification. The measured
parent gateway high-water memory was 458576 KiB; whole-library gateway decoding
and collection allocation therefore remained open despite the successful PATCH.

This increment replaces gateway library aggregation for collection, detail,
segment membership, and workspace-home media with private bounded snapshots.
Full source/UTF8/JSON validation precedes normalization. Raw membership keeps
its original acceptance rules; public rows retain first-normalization skip and
second-normalization propagation before filtering, first-match selection, or
home windowing. A separate SQLite order index preserves descending sort keys
and source-order ties. Collection JSON is completed in a private temporary file
and then streamed through one bounded channel; cancellation closes its owner.
One individual media/segment width, other domains, and all-product peak memory
remain unqualified. No new library/record limits, HTTP deadlines, truncation,
shared authoritative writer, or protocol change is introduced.

The existing record-spool implementation and original seven tests move from
worker into policy, preserving worker digest and journal tests. The worker gains
one integration comparison against its old normalizer. Twelve parser tests cover
complete documents, IO/UTF8/Interrupted precedence, ignored token widths, depth,
last keys, caller numeric features, and Value's existing private Number/RawValue
wrappers; seven gateway tests cover ordering, errors, headers, filtering,
window/counts, cancellation and changed private response bytes. Native execution
is pending. Caller feature graphs are not changed. Dev/test policy and gateway
code use opt-level 3 for the moved concrete work, retaining assertions and
overflow checks; coverage and diagnostic overrides remain explicitly 0.
The original Windows job remains frozen; its separately bound additional gate
retains all original 29 cases and adds the worker comparison and both new parser
feature graphs plus gateway tests. Full original CI and coverage gates remain.

No local native compilation, cache/image/volume download, main merge, release,
production-data operation or out-of-schedule PR action is included. The original
163 guarded dirty-root entries and HEAD are retained. Whole-product ownership,
all retained MCP test-engine functions, Fleet/proofs/risk/cutover, arbitrary-width
memory, historical unsignable APPLYING recovery, full processing/crash/power-loss,
export/import/downgrade/rollback and all affected product/platform/provider/browser
qualification remain required; this is not release readiness.
<!-- native-20261103-media-gateway-streaming:end -->

<!-- native-20261103-media-worker-optimized:start -->
## Current measured media and CI slices, 2026-11-03

Measured parent: `2dde10d72e7bd87b0a1103bc5602f406892633be`. The new worker
optimization/contract-repair batch awaits its own cloud evidence. Earlier dated
checkpoints are historical. The complete ownership matrix remains NOT_READY.

| Capability slice | Exact observed parent scope | Current state and remaining gap |
|---|---|---|
| Streamed media, typed spool and compact PATCH | 1705 Rust passes; raw LCOV 96968/117325 = 82.649052%; same 144182145-byte request still timed out at 10.010559 s | Component proof only; legal request success, all-width memory and full recovery remain open |
| Worker development workload | Capture 0.187387 s; raw validation/spooling 9.093471 s with optimization 1 | Measure optimization 3 in the same HTTP gate; checks stay enabled, coverage/diagnostic stay 0, release unchanged |
| Windows media corpus | 35 original plus 29 added cases independently parsed from exact-source successful runtime logs | Controlled corpus only; full directory/power-loss and all desktop workflows remain open |
| Windows/Mac controlled product | Six exact-source jobs passed, actual owned windows/file requests/retained restart reports independently verified | Controlled subset, not all product workflows, authority or complete OS qualification |
| Android controlled workload | 70 instrumentation and 25 app-UID custody observations on five x86_64 emulator APIs | arm64 execution, all product features, authority and zero-Python workloads remain open |
| Full source CI contracts | Python 3.12 failed two Windows-job hash assertions; 3.10/3.11 pytest failed; Go job still live at checkpoint | Bind only the approved additional step separately and preserve the original complete Windows-job hash; full CI/Evidence must pass on this new source |
| Production migration and original MCP engine | Full scope retained without new exception | NOT_READY: all domains/providers/Fleet, export/downgrade/rollback, old unsignable effects, authority/cutover and original test engine remain unfinished |
<!-- native-20261103-media-worker-optimized:end -->

<!-- native-20261103-media-worker-profile:start -->
## Current measured media slices, 2026-11-03

Measured parent:6f3603c0. The worker-profile/Windows-corpus batch is pending its
own cloud evidence. Earlier dated checkpoints below retain historical status.
The existing domain ownership matrix and full NOT_READY scope remain in force.

| Capability slice | Exact observed scope | Current state and remaining gap |
|---|---|---|
| Streamed media images, typed record spool and compact PATCH | Parent1705 Rust passes;82.649052% original workspace coverage; actual144182145-byte request still timed out at10.010306s | Unit/component proof only; original legal request must succeed without new limits, lost metadata or uncertain-effect retries |
| Media worker development workload | Capture/hash7.233857s to0.194434s; raw document/spool phase remained open | Basic worker dev/test optimization pending actual remeasurement; coverage/diagnostic stay unoptimized and release defaults stay unchanged |
| Windows media corpus | Parent controlled platform jobs passed;35 original journal cases actually ran, including10 nested cases | Add29 mandatory image/record/compact-result/digest cases and verify each name; complete directory/power-loss and all desktop workflows remain open |
| Android retained controlled workload | Parent70 instrumentation and25 app-UID custody observations across five x86_64 emulator APIs | Controlled integration subset; arm64 execution, full authority, all product features and zero-Python workload qualification remain open |
| Source CI and Evidence | Historical71661484:37/37 original CI jobs,50 bound Evidence reports; parent6f3603c0 CI still in Go race at checkpoint time | Complete this batch's exact-source gates; no historical source, push or PR candidate substitution |

Image export/downgrade/cross-version rollback, historical unsignable APPLYING,
universal memory/durability, all retained domains/providers/Fleet/proofs/authority/
cutover and original MCP engine requirements remain unfinished. No full media
cutover or full product/platform acceptance is claimed by this slice.
<!-- native-20261103-media-worker-profile:end -->

<!-- native-20261102-compact-patch-result:start -->
## 2026-11-02 media record parent proof and bulk-streaming candidate

Parent `52da66155658891ea2c4355de7f4bc05a46b609e`/run41434727285 actually passed
original/native/retained HTTP200 for a4321460-byte typed record with a447-byte
v2 signed envelope, full metadata, original claim and complete launcher restart.
Clippy,1679Rust tests (one original Redis ignore),15crates, independent raw LCOV
95108/115208=82.55329491007569% (original80%floor) and8targeted Go tests passed.
Its mandatory144MB library case still returned503/EFFECT_UNKNOWN; the workflow
failed. This is not fullGo95%/race/Android, current-source CI or promotion proof.

The unqualified candidate streams raw images/publication and uses a disk offset/
digest record spool, preserving full EOF/last-key parsing, first match/delete-all,
clock ordering and post-mutation1000 retention. Private schema2 validates old
schema1+identity before additive migration; old rows/receipts remain byte-identical.
RETAINING ownership precedes copies, PREPARED/SEALED commit atomically, and bounded
fair retries persist progress across restarts and retire failed private preparations.
Separate-connection startup/periodic maintenance retires idle images; terminal
RPCs perform no cleanup or maintenance-gate wait. Signed terminal loading has no
image filesystem dependency; raw-image retirement requires the original signed
receipt and retained result custody, and GC errors never hide terminal outcomes.
New tests cover these boundaries and100updates, but execution is pending. All
original PROCESS/index crash and signability tests and actual capacity gate remain.

Explicit export/downgrade/cross-version rollback, arbitrary record-width memory,
Windows directory/power-loss behavior, old unsignable APPLYING recovery, current
actual144MB success and full exact-source originalCI/coverage/platform/Evidence
remain required. [Detailed boundaries](../../docs/NATIVE_MEDIA_CAPACITY_COMPATIBILITY.md).
Original MCP pytest behavior remains unfinished under the unchanged no-production-
Python requirement. All product/server/desktop/Android/background, authority,
provider/Fleet/proof, zeroPython/serverTypeScript, security/performance/upgrade
and complete cutover requirements remain ACTIVE/**NOT_READY**. No local native
build, main merge, PR update, release or production-data operation is performed.

<!-- native-20261102-compact-patch-result:end -->

# Current checkpoint: validate the final receipt before media publication, 2026-11-02

Parent70df's actual legal large-library HTTP200-versus-native503/EFFECT_UNKNOWN
RED is preserved. A fresh-context review identified a second boundary: plans
permit4MiB but the original signer permits2MiB and was called after publication.
Parente6a76058/run41402282756/job125136509045 actually reaches the real-journal
regression: the original signer rejects the plan and publication returns error,
but library SHA changes16be32c0to72a46e69. The original raw log and exact
source are preserved; this is physical-write runtimeRED, not a compile failure.

This child extracts the exact existing signer validation/message builder and
uses it before APPLYING, workspace generation or library publication. The
original validation block,2MiB bound, signing domain, signed bytes, protobuf,
identity/fence checks and final post-effect signing remain. Validation returns
no signature. The regression is byte-unchanged; all old tests/corpora and the
mandatory large-library process case remain. Native proof is still pending.

This is a required safety prerequisite, not large-record or whole-library
capacity completion. Strict compact-result custody/typed reads must restore
legal large-record success; bounded images, explicit reversible legacy-journal
migration, sealed chunks, deterministic PROCESSING recovery, parser/retention
parity and measured storage/memory/disk-full/lease-expiry behavior remain open.
All original full server/desktop/Android/background features, authority/recovery/
cutover/provider/Fleet, originalMCP, zeroPython/serverTypeScript, platform/
upgrade/backup/security/performance and exactCI/Evidence remain ACTIVE/NOT_READY.
No native build runs locally; original163dirtyentries/HEAD/index/data are
preserved. NoPR/mainmerge/release or realproduction operation is performed.

# Current checkpoint: reproduce unsignable media publication before repair, 2026-11-02

The actual large-library process RED70df4d57/run41390652958 preserves original
HTTP200/610normalized records but native503/EFFECT_UNKNOWN for144182145bytes;
native read/auth/control prerequisites pass. This failure stays recorded.

Independent source review also finds planning permits4MiBoutcomes while the
unchanged original signer accepts2MiB; publication currently precedes signing.
This test-only child constructs18legal120000character metadata fields, calls
the actual journal/unchanged signer and requires that an unsignable result
cannot change library bytes or generation, stays PREPARED and can be closed by
the original signed query. Until an actual run fails this guard, this new
publication counterexample is UNPROVEN. Production code and every existing
case/timeout/coverage floor stay unchanged. No local native build runs.

Required follow-up: prevent publish-before-signability using the same original
validator without signing early or weakening it; implement large-record legal
success via strict compact-result custody/typed reads, bounded full-library
images, explicit reversible journal migration, sealed chunk integrity and the
PROCESSING recovery image, preserving complete parser/retention semantics.
Neither refusal nor600record bulk success completes these requirements.
All full server/desktop/Android/background features, authority/recovery/cutover,
provider/Fleet, originalMCP, zeroPython/serverTypeScript, platform/upgrade/backup,
security/performance and exactCI/Evidence remain ACTIVE/NOT_READY. Original
worktree/index/data remain preserved; noPR/mainmerge/release/production action.

# Current checkpoint: prove retained media capacity through real native HTTP, 2026-11-02

Parent a28f238e has independently qualified full Rust1674 tests/82.53991798272402%
against the original80% floor, online Skill/oracle cases, and six controlled
Windows/IntelMac/ARMMac app/profile/modal/lifecycle jobs. Complete37jobCI
41387158014 remains separately observed. Those results do not qualify a child.

The original media normalizer permits multiple120000character metadata fields
and its writer retains1000records. Native worker reads/publications are bounded
at128MiB. This test-only child keeps the original18record fixture and every
existing case, appends600legal records only in a new cloud-only case, and
requires original authenticatedHTTP success plus real retained metadata before
actual authenticated Go/Rust PATCH, generation/effect checks and full restart.
Small source tests never serialize/write its144MB data locally. Actual HTTP,
request duration, process-bound RSS/high-water and raw replies are saved. The
original timeouts, ownership/proof/fence/recovery checks and coverage floors
remain; no production Rust/Go/Proto implementation changes.

This counterexample remains UNPROVEN until its exact cloud run reaches the
actual native request. All original34checks/7coverage remain plus the mandatory
capacity process step; no existing case is removed. Full retained server,
desktop, Android and background features, original MCP engine, capacity,
authority/recovery/cutover/provider/Fleet, zeroPython/serverTypeScript, installer,
upgrade/backup/security/performance and exactCI/Evidence remain ACTIVE/NOT_READY.
Original163dirtyentries/HEAD/index/data are preserved. NoPR/mainmerge/release
or realproduction operation is performed.

# Current checkpoint: retain original Skill failure trace status, 2026-11-02

Sourcec178badb passed strict Clippy and all-feature tests, but its new Skill
process probe failed: it expected trace status failed. The original Python
runner and unchanged Rust trace writer both specify error; the separate Skill
run status remains failed. The actual report contains HTTP502, exactly one
real provider request, one failed run, traceerror, no persisted key, no seeded
SQL, and all20offline comparisons plus owner/recovery/restart guards passing.
This child changes only that single probe expectation to the original contract.
No production code, accepted state set, workflow, case or threshold changes.

The complete34check/7coverage Rust workflow must pass on this frozen source,
then complete37job CI and actual Windows/both-Mac product gates must qualify
the same source. Parent tests or coverage never qualify this child. All original
full-product, authority/recovery/cutover, zero-Python/server-TypeScript, original
MCP, platform/upgrade/backup/capacity/security/performance and exact CI/Evidence
requirements remain ACTIVE/NOT_READY. Build caches stay in Actions; original
worktree/index/data stay preserved. No PR, main merge or release is performed.

# Current checkpoint: retain strict Rust lint for online Skill execution, 2026-11-02

Parente59b7143's complete CI and full Rust checks both stop at the original
Clippy-Dwarnings gate. Exact logs identify only two question_mark suggestions
in the extracted native chat preparation. This child replaces those two
identity error matches with? propagation; validation order, error values and
all shared Skill/chat behavior remain. No lint allowance or gate is removed.

The actual c45a9c9d online HTTP501 functional RED remains the baseline. The
original33Rust checks plus the new mandatory Skill/oracle step, all-feature
tests,15crate80floor,20offline HTTP cases, original-callable fixtures and real
provider success/rejection cases all remain required. First qualify the full
bounded Rust workflow; then run complete CI and both-Mac/Windows product gates
on this same immutable source. These later gates are staged, never waived.

No native compilation runs locally. Python executable inputs match the parent
whose original Linux/Win32 mypy each passed1014files; formatting, source inventory
and docs are checked on this child. Parent source results do not qualify this
Rust edit. Every original retained server/desktop/Android/background feature,
ownership/recovery/cutover, zero-Python/server-TypeScript, original MCP engine,
platform/upgrade/backup/capacity/security/performance and exact CI/Evidence
requirement stays ACTIVE/NOT_READY. Original worktree/index/data are preserved.

# Current checkpoint: implement retained online Skill execution, 2026-11-02

Baselinec45a9c9d actually compiles and fails the new legal online request:
run41370273799/job125039048704 reaches the expected HTTP501 instead of200,
after authentication/owner checks. The original raw log and exact source are
retained. This is functional RED, not a compile or fixture failure.

The candidate reuses one native chat preparation and non-streaming cascade/tool
execution path, makes Skill dispatch asynchronous, and retains every existing
pre-execution owner check and terminal artifact/project/run/trace path. It keeps
the original four output fields and fixes compare_search_results search policy.
Six offline original-callable fixtures protect tool/memory/model/request shape.
All20offline HTTP oracle cases and restart/owner/restore checks remain. The old
extra501gap check becomes a separate real provider401/failed-journal/no-retry
case on an empty fixture. Original33Rust checks remain plus one mandatory Skill
step; no original80/95floor, test timeout or coverage omission is weakened.

This changed Rust source is not qualified by parent6ff's actual platform proof
or its independently verified1672tests/82.41997percent Rust result. Actual new
native compilation/tests and complete CI/Evidence/platform acceptance stay in
Actions. The original worktree/index/data remain preserved. Full retained
server/desktop/Android/background ownership/recovery, original MCP test engine,
zero-Python/server-TypeScript, provider/Fleet/capacity/security/performance and
all remaining platform/upgrade/backup requirements stay ACTIVE/NOT_READY.
See [the online Skill contract](../../docs/NATIVE_SKILLS_ONLINE_EXECUTION.md).

# Current checkpoint: actual retained online Skill request baseline, 2026-11-02

Parent6ff4b8ab independently passes both actual Mac CPUs and Windows lifecycle
regressions, including8real modal-cancellation cases. Its complete CI and full
Rust gates are still separate pending exact-source qualifications.

The current production Skill run accepts offline requests but refuses every
valid-key online request with501. A new test-only real provider-socket case
requires legal online success through the production authenticated router,
original content/model/usage/diagnostics and actual artifact/project/trace/run
records. It also checks owner denial before effects, restart, environment key,
path-ID precedence, persist=false, restore fence and conclusive upstream denial.
Production implementation is unchanged; actual runtime RED is not assumed from
the source assertions. All native compilation stays in Actions.

The repair must reuse the native chat composition and existing Skill owner and
terminal-record paths. No Python fallback, simplified parallel executor, hidden
scope reduction or whole-product readiness is allowed. Full migration remains
ACTIVE/NOT_READY with all original capability, ownership/recovery, platform,
MCP, zero-Python/server-TypeScript, security/performance and CI/Evidence gates.
See [the online Skill contract](../../docs/NATIVE_SKILLS_ONLINE_EXECUTION.md).

# Current checkpoint: repair verified native Mac modal cancellation, 2026-11-02

Baseline3303e0b4 actually failed on both Intel and Apple silicon in
[run41312771718](https://github.com/leizd/DeepSeek-Infra/actions/runs/41312771718):
real visible modal/main thread observed, Destroy reached, original context
cancellation did not settle within5seconds. Production window bytes were
unchanged in that baseline. Both original raw failure reports are retained.

This repair tracks all owned AppKit modal stack levels, aborts each current
modal during cancellation, then stops and wakes the outer application loop
after the final level returns. Accepted results cannot escape a cancelled host.
Actual cloud cases cover alert/confirm/prompt plus an original stop-confirmation
nested inside a real JavaScript alert. TestMain preserves a failing test's
nonzero exit even when the native initial thread is stuck. Original5second,
45second and15minute bounds and all prior window/profile/Windows gates remain.
This source is not runtime-qualified until its own cloud reports pass.

Parent597f9f9a complete CI41309085900 now reports37successful jobs; raw complete
gate qualification remains separate, and parent results do not qualify this
changed native source. Full migration remains NOT_READY: complete source CI,
retained capabilities/ownership/recovery/zero-Python/server-TypeScript,
Mac UI/install/upgrade/backup/supported OS, Android ARM64 execution and original
MCP test-engine parity all remain required. Native builds stay in Actions and
the original local worktree/index/runtime data remain unchanged.
See [modal evidence and scope](../../docs/NATIVE_MACOS_MODAL_CANCELLATION.md).

# Current checkpoint: reproduce cancellation inside a real Mac modal loop, 2026-11-01

Source597f9f9a independently qualifies both actual Mac application/file/restart
workloads:28report members,14original HTTP responses,20native process snapshots
and4owned app frames. Original bytes, upload ID, static React hash and public
writer fencing1to2 are checked. Actual DOM interaction and native modal behavior
remain separate. Complete CI41309085900 is still observed, not assumed green.

Apple distinguishes stopping a modal loop from stopping the outer application
loop. Native Destroy currently has no explicit modal exit. The new actual
WebKit JavaScript-alert probe observes a real visible modal on the initial
thread, then cancels only the original application context and requires the
original callbacks and app loop to settle within5seconds. It never substitutes
a test abort. Production Go/Rust/Proto remain byte-identical for this baseline;
no runtime failure or fix is claimed until actual Intel/ARM execution. Existing
window/profile/Windows gates and15minute/45second bounds are preserved.
See [the actual modal cancellation case](../../docs/NATIVE_MACOS_MODAL_CANCELLATION.md).

All retained product/ownership/cutover/recovery, real DOM/chooser/dialog/download/
user-close, platform/package/upgrade/legacy/backup/supported-OS, zero production
Python/server TypeScript, security/performance and exact CI/Evidence obligations
remain ACTIVE/NOT_READY; the retained MCP pytest engine remains unfinished.
No local native build, out-of-schedule PR, main merge, release, production data
operation or original-workspace source application is included.

# Current checkpoint: retain the actual Mac workload responses, 2026-11-01

Source6fd0a5de has all6 platform jobs successful, including both actual Mac
five-binary app workloads and complete restarts. Each seven-member report has real
process/window/build/provenance observations but omits the original HTTP
response bodies; it is not sufficient for an independent file-byte recheck.
The stronger child records seven exact response bodies and actual status/method/
URI/length/SHA256, binds the upload ID to both reads, compares retained bytes
across restart, and binds served React HTML to the original static fixture.
Missing/altered/misbound responses and success flags alone are refused; bearer
content is refused before writing and evidence is never overwritten.

No production Go/Rust/Proto, API behavior, timeout, original platform job, test
corpus or coverage floor changes. The same actual two-architecture app gate
will be rerun for this child before raw business qualification. Current parent
019c847c retains independent original9+all24PROCESS recovery and window/profile
evidence; no parent result transfers to the child. Full feature/ownership/
cutover/recovery, zero production Python/server TypeScript, platform/package/
upgrade/legacy/backup/supported-OS, security/performance and exact CI/Evidence
remain ACTIVE/NOT_READY, including the retained MCP pytest engine.

See [the actual Mac product gate](../../docs/NATIVE_MACOS_PRODUCT_CLOUD_VERIFICATION.md).
No out-of-schedule PR, original-root source application or local native build.

# Current checkpoint: run the complete Mac native application, 2026-11-01

Exact source019c847c independently passes the original9 and all24 PROCESS
recovery cases, with568 raw report members and all12 final inode-alias cases
verified. Its Windows/Mac workflow41300405420 has all4 jobs successful; the
exact-source Intel/Apple-silicon window and three-process persistent-profile
probes are independently qualified. Rust and Android jobs are successful;
complete CI and each exact-source raw qualification remain separate.

The next gate builds actual Go control/launcher/desktop binaries with the
original checksum-pinned Linux compiler, then builds real Rust worker/gateway
on both actual Mac architectures. It starts the original whole app, binds
real process ancestry/start identity/UID/binary hashes and WindowServer frame,
performs one authenticated public file workload, gracefully stops all observed
processes, and requires original file/provenance continuity with advanced writer
fencing after a complete restart. Stores are never seeded and signing keys are
not inspected. The original Windows job and existing window limits remain
unchanged. This new product gate is unexecuted until its exact cloud run passes.
See [the concrete Mac product gate](../../docs/NATIVE_MACOS_PRODUCT_CLOUD_VERIFICATION.md).

Retained React DOM/native UI/default-browser/upgrade/legacy-profile/backup/all-OS
behavior, whole-product ownership/recovery/features, zero production Python and
server TypeScript, security/performance, exact-source CI/Evidence and the retained
MCP pytest engine still require completion. No scope or coverage floor is
reduced. Full migration stays ACTIVE/NOT_READY; no out-of-schedule PR is changed.

# Current checkpoint: observe procfs exit races without weakening crash evidence, 2026-11-01

Exact source df16f983 recovery run41288289654 passes eight original cases
but fails vector DELETE after all seven SIGKILL sends succeed. Its24 PROCESS
cases are not qualified. Both procfs stat readers now accept ESRCH as a task
that exited during read, alongside ENOENT; permission/I/O errors propagate,
pidfd/start-time refusal and mandatory actual worker/launcher termination stay
unchanged. Five functional RED cases reproduce the gap;15 new cases pass.
See [the bounded failure and regression review](../../docs/NATIVE_MEDIA_PROC_EXIT_REVIEW.md).

The df16f983 controlled Intel/Apple-silicon visible window and three-process
profile continuity/isolation probes pass independently; full macOS product
behavior is not qualified. Parent082e4d57 has separate9+24 recovery evidence;
no parent result qualifies this cumulative child. New exact-source cloud
CI/Rust/recovery/Windows/Android qualification and all retained product, unique
writer, recovery, zero-Python/server-TypeScript, platform/package, security and
performance requirements remain ACTIVE/NOT_READY. No PR is updated outside
the daily09:00 scheduled run. Original local checkout remains preserved.

# Current checkpoint: audit the bounded native Mac process entries, 2026-11-01

Source475124e native Mac/Windows workflow41284368750 passes all four jobs,
including the independently qualified two-architecture visible WebKit window.
Its complete CI41284373617 fails all three Python-version jobs on the same
zero-Python source-contract error: the new bounded native Mac browser helper's
os/exec import was not recognized. Coverage still reports95.58%; the original
95% gate is not lowered. Parent082e recovery41282782837 has all14 jobs green
(original9 and12 PROCESS cells), and its original reports are being separately
verified. None of these results qualify this cumulative child source.

The source admission fix permits exactly the known native desktop browser
helper with its fixed sibling program, validated local/IP HTTP URL, no URL argv,
exact session-only environment,8s deadline,1s WaitDelay and checked exit. The
initial-thread browser entry must select NSWorkspace only. It also audits the
new same-PID bundle self-exec separately: only current native executable bytes,
private owned/non-linked profile, bounded atomic copy and unchanged argv/env are
admitted. Generic direct/aliased/dot-import syscall/unix Exec, arbitrary paths,
interpreters, extra arguments, inherited provider credentials, omitted waits or
guards remain refused. The original eight source checks remain eight, and
runtime/deployment/provider verification remains explicitly false/UNVERIFIED.
26 focused cases plus the nine original gate tests pass;24 negative boundaries
remain refused. Functional RED evidence excludes the metadata-only missing
counter and preliminary fixtures. Production runtime code is unchanged.

This cumulative child retains the frozen3dd2b28 actual profile restart probe:
three independent native UI processes per architecture, original browser-state
hashes, namespace absence, supervised PID and source/binary/callback/shutdown
bindings. That new probe is still unexecuted and grants no persistence result.
Full exact-source CI/Evidence/recovery/platform and all retained feature/
ownership/package/zero-Python/server-TypeScript/security/performance obligations
remain ACTIVE/NOT_READY. No PR is changed outside the daily scheduled run.

# Current checkpoint: qualify native Mac profile continuity, 2026-11-01

Source475124e run41284368750 now passes both actual Intel/Apple-silicon native
window jobs. Ten top-level native tests across both architectures, including
12 activation-state subcases, are independently bound to the exact source,
SDK/build receipt, actual copied binary SHA and ten report members. Each actual
window is visible on the main thread in Regular activation state; authenticated
WebKit DOM, original native action/response completions and dispatched context
shutdown pass. Profile restart/persistence, complete desktop and product flags
remain false. Complete CI41284373617 and Rust41284378865 remain independent
current-source jobs; parent082e recovery41282782837 is a different source.

The follow-up adds only test/verification code. On each actual architecture it
starts three separate native UI processes at the same HTTP origin: profileA
writes controlled localStorage/IndexedDB and a persistent HttpOnly cookie; a new
profileA process must read all original values; a distinct profileB must expose
none. Only the writer's page receives the expected value, and all reads use the
actual WebKit storage APIs. Cookie presence and raw value hashes are independently
recorded, including complete absence for B. Each child must retain its supervised
PID through bundle exec, show a real native window, complete original callbacks,
settle SIGTERM and exit cleanly. Every child binary/source/run/phase and report
is rebound by the parent. No direct SQL seed, storage fallback, retry or sleep
substitutes for actual state retention. Executables/profiles stay in the cloud;
only bounded reports and logs return. Original Windows/window jobs, 60s window
bound, pins, coverage floors and all existing tests remain required.

This new probe has not executed yet and grants no persistence qualification.
Cold/physical power loss, legacy profile migration, real binary upgrades, full
Rust/Go product/UI/backend/platform/package and the complete ownership/recovery/
feature/zero-Python/server-TypeScript/security/performance migration remain open.
ACTIVE/NOT_READY.

# Current checkpoint: verify native Mac activation state, 2026-11-01

Actual2410572 run41283592581 verifies all required classes and registered
callbacks on Intel/Apple silicon. The system publishes NSWindow/WKUI/navigation
protocols but omits formal NSApplication/WKDownload delegate metadata; both
platforms get beyond that corrected check, then fail the activation setter
return check. The actual visible-window workload still has not passed.

The follow-up requires the public activationPolicy getter to report Regular.
An already-Regular app needs no policy switch. A setter's true return without
Regular state is rejected, and a false return is accepted only when the actual
required state is observed. A missing app or non-main-thread creation fails.
Six native logic cases cover these outcomes. The actual native window gate also
requires Regular state together with all existing visible/DOM/cookie/real native
callback/exact executable/cancellation checks. No supported UI state is inferred
from a setter return, and no window or capability failure is ignored.

Parent082e4d5 recovery run41282782837 remains independently live. Exact-source
native Mac/recovery/full CI/Evidence, retained profile/UI/product/backend/platform/
package/ownership/recovery/zero-Python/server-TypeScript/security/performance work
remains required. Full migration remains ACTIVE/NOT_READY.

# Current checkpoint: bind native Mac callback capability, 2026-11-01

The082e4d5 source cross-builds the real desktop program/test host for Intel and
Apple silicon. All three native profile/update/link-denial/browser-environment
tests pass on both architectures. Both actual window tests then fail at the
blanket Objective-C protocol-metadata requirement before a visible window.
Their original logs remain retained. This is not native-window qualification.

Apple permits Objective-C conformance by implementing the declared methods;
WebKit selects its public delegate callbacks with respondsToSelector. The
follow-up records optional formal metadata, still adopts it when published,
and always registers every required callback. Every required platform class
and every registered selector must actually exist or startup fails. The actual
window gate now also requires positive Cocoa navigation-action, navigation-
response and main-thread dispatch callback counts, so neither an absent handler
nor a default WebKit navigation can substitute for the implemented round trip.
Unknown/retired delegates cancel navigation. No test, deadline, pin or original
Windows job is removed. Native blocks are still completed through their original
Apple ABI and must succeed on both architectures.

The082e4d5 media recovery matrix remains live; its hidden-Vite transfer fix is
retained byte-for-byte. This new source still requires exact-source native Mac,
recovery and complete CI/Evidence/platform verification. Profile restart/legacy
migration, real retained UI/product/backend lifecycle, all supported OS releases,
packaging/signing and the entire ownership/recovery/feature/zero-Python/server-
TypeScript/security/performance matrix remain mandatory. ACTIVE/NOT_READY.

# Current checkpoint: preserve the cloud fixture file set, 2026-11-01

Source9ace5f9 recovery run41280484842 completes all nine original cases, but
all12 new matrix cells fail before PROCESS execution because their downloaded
file set lacks the source-built ui/.vite/manifest.json. Its hash/size/path are
present in the retained producer receipt. The pinned artifact uploader excludes
hidden files by default. This is a fixture-transfer failure, not24 qualified
crash cases; the exact file-set check correctly refuses incomplete input.

The follow-up enables hidden-file inclusion only for the existing dedicated
cloud binary/UI fixture path. The producer includes exactly the two built native
programs and the built UI; no runtime profile, private signing state or cache is
copied. Exact source/tree/run/attempt, all members, hashes, ELF headers, linkage,
timeouts, original9, all24 PROCESS cases and original coverage floors remain
required. An offline regression executes the actual consumer with inert files:
the original transfer fails at the same file-set assertion; corrected transfer
succeeds, and five missing/extra/modified/mixed/duplicate inputs remain refused.
These are Python verifier tests, never locally built/executed native programs.

The cumulative source also contains thea8c0241 AppKit/WebKit implementation.
Both real Mac architecture tests, persistent/retained UI functionality, complete
exact-source CI/Evidence and the full product ownership/recovery/feature/package/
zero-Python/server-TypeScript/security/performance matrix remain open. All broad
readiness flags stay false and the migration remains ACTIVE/NOT_READY.

Artifact semantics: [pinned upload-artifact documentation](https://github.com/actions/upload-artifact/blob/ea165f8d65b6e75b540449e92b4886f43607fa02/README.md).

# Current checkpoint: implement the retained native macOS window, 2026-11-01

Actual9ace5f9 run41280489970 executes Intel and Apple silicon and fails at the
same unavailable production window entry; the Linux cross-build and original
Windows job pass. The source follow-up adds AppKit/WKWebView, a private stable
profile bundle and main-thread browser mode using the existing purego pin and
no cgo/Python/business bridge. Native chooser/download/dialog/edit/close hooks
are implemented but unqualified until actual runtime evidence is collected.
The original Windows job, toolchain pins and coverage floors are unchanged.

Parentb98c81b full CI41255611520 is now independently qualified: all37 jobs,
Go16433/17293, AndroidGo16753/17631, Rust94391/114522,
Python83525/87385, complete race corpora and50 Evidence hashes. Those passes
belong only to that source. The9ace5f9 recovery matrix is still live and cannot
qualify this new source. The complete retained media/MCP/ownership/recovery/
platform/package/zero-Python/server-TypeScript/security/performance obligations
remain ACTIVE/NOT_READY. No main merge, PR change, release or real data operation.

# Current complete-corpus boundary, 2026-11-01

Source7478c31 has original9 PASS and11 actual SQLite PROCESS PASS, including
five real final-inode reuses preserved through recovery. The20-minute serial
step times out before the last case completes; SQLiteVec cannot begin while a
listener remains. All24 and the full workflow are therefore unqualified.
The follow-up isolates every required backend/kind pair and aggregates all24
plus original9 at one source/tree/run/attempt without changing original bounds
or coverage floors. Selected2-case cells never claim whole-backend readiness.
The macOS workflow context is corrected, but no native Mac baseline or host is
yet qualified. All remaining product/platform rows below stay open. NOT_READY.

# Current publication-sequence evidence boundary, 2026-11-01

At source f12d170, run41261832532 passes the original nine cases and only the
webpage-processing case on each index backend; both final cases fail and20
cases never run. The follow-up observer requires an observed processing
predecessor, unchanged original operation/fences/plan/private preparation and
a different final inode from that live predecessor, allowing initial inode
reuse after two real replacements. It preserves denial of in-place writes,
missing phases, changed claims and unrelated namespace/rows/vectors. All24
cases, tracer behavior, timeouts, production code and original floors remain.
Offline218 PASS/three original host skips and1002-file type checks do not
qualify actual recovery, full CI, a PR candidate or a product/platform row.
All remaining matrix entries below remain open; overall ACTIVE/NOT_READY.

# Current evidence boundary, 2026-11-01

The PROCESS crash observer now distinguishes the outer unsigned outcome digest
from the inner retained preparation digest; all24 actual cases must still pass
at the corrected source. Parentb98's scoped public force/read/restart and
controlled Windows app/file tests are separate integration evidence. Android
reports cover dual-ABI packaging and x86_64 API24/26/28/30/34 execution, not ARM64
execution or all retained features. No product/platform row is promoted to
complete acceptance by these observations. macOS's native window host remains
unimplemented. Full ownership/cutover, MCP test engine, remaining media/provider/
configuration/capacity/recovery phases, all production packages and zero-Python/
server-TypeScript/security/performance/CI/Evidence requirements remain open.

---

# Current checkpoint: standalone PROCESS implementation, 2026-10-31

The separate PROCESS contract at `7c1a6b12` passed pinned cloud source generation
(run41175785006), including all four reviewed outputs and the historical PATCH
digest. This candidate adds the actual Go admission/HTTP/result path and Rust
source reads, conditional segment/index replacement and original-operation phase
reconciliation. Its runtime qualification is still pending; source code is not
proof of successful processing or recovery.

The older exact source `4688a38c` now has qualified37/37 original CI jobs and50
Evidence artifacts, default Go95.022810%, Android Go95.010323%, Rust82.167259% and
Python95.573611%, with both complete Go race corpora. None of those results is
assigned to this child or a PR merge candidate. Parent `c4aae0c0` proved all six
JSON processing creations but retained an actual standalone-force semantic RED.
The new105-family Go inventory preserves every original97 family. Actual force,
processing restart/crash evidence, all original floors and full product/platform
acceptance remain required. See [the complete reprocessing boundaries](media-reprocessing.md).

Overall goal remains ACTIVE/**NOT_READY** across server, desktop, Android,
background and every retained feature. OCR/provider credentials and telemetry,
configuration/errors/capacity, backups, MCP test execution, production ownership,
zero-Python and exact-source full CI/Evidence/platform requirements are not
waived. Rust/Go/Docker verification and caches remain in the cloud; preserve the
local dirty root and perform no unscheduled PR, main merge, release or real data
operation.

---

# Current checkpoint: retained media publication synchronization, 2026-10-28

The complete original source CI/Rust and controlled platform proofs at `0acac3b5`
are now collected:37/37 CI jobs, Rust1636 tests/82.124921%, Go95.036276% and
Android-Go95.023107%, plus the scoped Windows/Android/browser/process reports.
They are source workflow_dispatch evidence, not PR merge-candidate or product
release readiness.

Actual push run40610956860 at `35281ce9` independently captured original Go/Rust
APPLIED rows with identical outcome digests and unchanged operation identity,
while the targeted retained-file trace contained zero fsync/fdatasync calls.
The file EIO filter was independently calibrated. The run also had a traced
cleanup failure; the directory case never reached its mutation. These limits
are preserved in the scoped RED receipt, not counted as successful recovery.

This candidate reopens and validates the exact retained regular-file after-image,
synchronizes its contents/metadata and, on Unix, its containing directory, checks
the retained path again, then enters the generation scope and signs settlement.
Any synchronization error leaves the original operation unresolved and cannot
create, truncate or republish the library. Windows obtains the write-capable
handle required for FlushFileBuffers; dedicated native Windows journal tests
cover successful synchronization and read-only-file refusal/recovery.

The cloud observer now drains identity-checked native tracees before terminating
the tracer, recording any forced cleanup, and preserves the first failure code.
Normal/file-error/directory-error process cases, the new native tests, full source
CI/Rust and affected platforms remain CLOUD_PENDING at this candidate.
No thresholds or original tests are removed. Full product stays NOT_READY;
physical power loss, Windows directory durability, other media operations,
retained pytest MCP and all remaining product/release requirements remain open.

# Current native migration execution — actual native media PATCH reproduction, 2026-10-26

## Current checkpoint: real media process recovery regression

Candidate `cf4f986e87c01aa7e5f466b7e9ee72b6af2d37fc` passed the exact Rust
workflow:1636 tests,82.1249214% at the original80% floor,33 named checks and59
controlled reports. Go scoped race checks passed71 top-level tests/126 cases.
All six actual media PATCH cases passed; the999,964-byte scalar-array request
persisted a2,500,166-byte Rust claim and retained generation0→2→2 after restart.
Its full37-job source CI and affected platform qualification remain separate.

This test-only follow-up adds a real Linux process-crash regression. Production
Rust/Go/Proto/frontend/Android bytes remain identical to that candidate. External
strace descriptor-path filtering and post-rename file-sync exit delay first qualify themselves on a
separate fixture; they must execute the actual rename and hold its subsequent file-sync return,
without substituting success or errno. The actual native worker is then killed
after replacement while its journal remains APPLYING and Go remains DISPATCHED.
The other three owned native processes are stopped before SIGKILL so no response
fallback can settle the operation before the controlled whole-launcher restart.

After restart the original operation must autonomously converge to signed
APPLIED evidence, under a newer Go writer, without another write request, a new
operation, changed original fences/claim/digest or library republication. All
observers use read-only SQLite and owned temporary paths. This gate is pending
cloud reproduction; source inspection alone does not prove the runtime defect.
It is neither a production fix nor power-loss, Windows, all-media recovery or
whole-product qualification. Original coverage floors and retained MCP test-engine
requirements remain; keep NOT_READY.


## Current checkpoint: versioned media persistence capacity

The actual parent Rust HTTP run40442478399 passed the four metadata-order
workloads but refused the999,964-byte maximum-array request with503
`EFFECT_UNKNOWN`. Its workspace generation stayed0; that observation does not
prove an arbitrary uncertain effect absent and does not authorize retry.
The latest parent Go workflow40444394609 passed all66 required top-level tests
and113 observed cases. These are distinct source-bound qualifications.

The exact schema-19 SQLite constraint independently rejects a legal999,967-byte
JSON witness whose typed intent is2,499,893 bytes. Schema20 preserves the exact
schema19 contract for historical validation and transactionally rebuilds only
the media admission table with4 MiB intent/outcome bounds. Every original rowid,
column, operation identity, signature byte and unresolved barrier is retained;
all original immutability/state guards are recreated. An interrupted transaction
must retain the complete old schema, rows, migration ledger and version marker.

Five additional Go regression tests require genuine version19 upgrades across
all six states, signed terminal replay, a large real typed admission/reopen,
exact SQL bounds, rollback, schema-tamper denial and history-retirement denial.
The original66 required Go tests remain required, for71 top-level tests total.
Local SQLite SQL evaluation and formatting do not qualify native execution.
Exact-source cloud Go/race, the six actual HTTP/restart/journal cases, original
37-job CI and affected platforms remain pending. Original95/95/95/80 floors,
MCP test-engine compatibility and whole-product scope remain; keep NOT_READY.


## Current checkpoint: ordered media inputs and transport overhead

Parent `5471ed09edba16e6769bec3abd8b87110204cb36` passed
[the Rust workflow](https://github.com/leizd/DeepSeek-Infra/actions/runs/40428090974):
1630 tests, original80% floor at82.1113513%, all32 named checks and54 controlled
reports. Its actual normal-auth media PATCH advanced workspace generation0→2
and retained2 after whole-launcher restart. The original full37-job source CI
and affected platforms are separate qualifications; earlier1e6cb22e platform
and full-CI success does not qualify this candidate.

Test-only `65edd2d8344eaa549150d8d505005f4ba98cdd01` reproduced
[exactly four ordered-metadata failures](https://github.com/leizd/DeepSeek-Infra/actions/runs/40430653341)
while all12 original journal tests passed. Sorting input keys changed the value
retained after sanitization/truncation, including nested/array metadata.

This candidate adds an explicit typed source ordinal while keeping canonical
wire key sorting, old zero-ordinal bytes, frozen v1 descriptors and normalized
outcome compatibility. Go retains raw field order before the typed boundary;
Rust alone normalizes/publishes data. A legal999,994-byte public JSON array
expands to2,499,955 typed bytes, so only media RPCs grow to4 MiB; public JSON
stays1,000,000 bytes and all other control methods stay1 MiB.

Local25 observer/verifier cases and pinned12-source/21-output protocol
regeneration pass. Go66 scoped regressions, Rust1636/original80%, original full
Go/Android-Go95%, Python95%,33 Rust check steps/59 controlled reports, five
actual public metadata/maximum-input workloads and current-source platforms are
PENDING. Runtime compilers/caches/containers stay in GitHub Actions. Next:
qualify that exact source, inspect the first actual failure, then continue full
media interruption/takeover and remaining operations. Full server/desktop/
Android/background/provider/Fleet, numeric/large-record/hostile-path/durability,
data migration/rollback, original arbitrary pytest with zero production Python,
cutover and release obligations remain open. Keep `NOT_READY`.

The dated sections below are historical source-specific checkpoints.


## Current checkpoint: media workspace-generation repair

The qualified parent is `1e6cb22e0537f68c5b519b50125153bc114836f1`, tree
`bbe4f4e645e60fc883e685a9b13a9bca5eb1838e`. Its original
[37-job source CI](https://github.com/leizd/DeepSeek-Infra/actions/runs/40324277592)
passed with default Go95.0481766%, Android-Go95.0406310% and the original95%
floors. Its Rust1626/original80% gate passed at82.0905338%; controlled browser,
normal-auth media PATCH/restart, Windows and five-API Android70 device tests
also passed on that source. These source/platform scopes do not qualify a PR
merge candidate, full media recovery or the5.0 release.

Test-only source `83b495ed487ef7b1058ca166407e2d7b17267cb1`
[reproduced exactly four new Rust journal failures](https://github.com/leizd/DeepSeek-Infra/actions/runs/40425803329)
while preserving all prior journal tests. This candidate integrates the existing
workspace mutation scope before first publication and exact-original-publication
settlement. Counter failure must leave the effect phase unsettled; terminal
replay and unknown-effect refusal remain unchanged. The actual launcher probe
now measures counter values/hashes before/after PATCH and after restart.

Local offline verifier tests pass12 cases; native Rust1630/original80%, full
Go/Android-Go95%, actual process/browser and affected platform qualification are
PENDING for this candidate. Native compilation/caches/containers remain in
GitHub Actions and only reports return. Next: qualify the precise source, then
continue actual interruption/takeover/backup recovery and retained media
operations. Keep full server/desktop/Android/background/provider/Fleet, hostile
path/durability, data migration/rollback, arbitrary pytest with zero production
Python and release scope open. Status remains `NOT_READY`.

The dated sections below are historical checkpoints; their pending results do
not supersede this source-specific qualification boundary.


Execution branch: `codex/rust-cloud/media-patch-red-20261026`; base `b01de5e5ebd6a989c662b23ffff2b3a8feb2aefa`. Exact candidate commit/tree are recorded in `artifacts/native-20261026-media-patch-red/manifest.json`. Original root HEAD/index and163 dirty/untracked source files remain preserved.

The next retained operation is authenticated PATCH /api/media/{id}. This test-only candidate adds the acceptance slice docs/specs/native-media-mutation-acceptance.md and an actual default-launcher public-TCP probe. It starts a fresh normal-auth native profile, observes real Go/Rust processes and control health, stops its owned processes, explicitly seeds the eighteen-record legacy media fixture, and uses an independent offline original-library mirror to establish a valid title/metadata update. Native GET and missing-auth PATCH must first pass their prerequisites. Only an observed authenticated PATCH refusal after those conditions is a semantic RED; compile/startup/fixture failures are not. Successful responses must match the entire original record except the measured dynamic updatedAt and survive whole-launcher restart. The probe cannot qualify all patch inputs, authority or lost-response recovery; those remain required for production implementation.

Five offline verifier tests pass, covering cloud-only execution before any subprocess, plain non-JSON HTTP refusal, bounded error bodies, preserving nested timestamps/input bytes, and EFFECT_UNKNOWN without another attempt after reply loss. The original-library patch succeeds in its isolated mirror. No local native compilation occurs. Actual native PATCH is PENDING; this candidate changes no production Rust/Go/Proto/frontend/Android, ownership, dependency or frozen runtime test. Existing workflow steps are byte-identical, with an added early source-only inventory check before expensive native work and the new process gate/report. The source inventory continues to retain unported media POST/PATCH/DELETE.

Base b01 has strict Rust1617 tests/original Redis ignore,82.20426727803869% >= original80%,28 required checks/53 controlled reports and actual media39 GET/39 HEAD with normal auth/restart. Its three original Python full-suite jobs now pass after the inventory repair; complete full CI40261365572 is still waiting on the original Go race job. Separate c57ea45e source reports qualify Windows2025 MCP46 library/five custody cases/zero late effects, actual app windows plus a test-host file workload, and Android70 tests/25 app-UID custody cases/zero late effects. None is inherited as this new source's qualification.

Implement media mutations through Go durable authority and sole Rust data/effect writes, additive versioned Protobuf/gRPC, original-operation/epoch recovery and independent proof. No Python fallback, task-program substitute, optional media delegate, fake journal or duplicate write is permitted. Creation/upload/delete/processing/indexing and the entire server/desktop/Android/background/provider/Fleet/recovery/upgrade/sandbox/resource/environment/path-race/package/release scope remain mandatory. Arbitrary pytest and zero production Python remain required together; start_test_run is unfinished per the human decision. Keep NOT_READY and all original Rust80/Go95/Python95 floors. Native builds/tests/caches/containers stay in GitHub Actions; only reports return. Standing reviewed-upload authorization applies; PR only once daily09:00 Asia/Shanghai, no main merge/release/real-data operation.

## Historical source-bound records

Earlier entries describe their recorded source/date; use the current snapshot and exact-source reports for present status.

# Current native migration execution — media library read repair, 2026-10-26

Execution branch: `codex/rust-cloud/media-library-read-fix-20261026`, base `80ac9e64d71fd72b771718b47480140c95a0e24f`; the exact candidate commit/tree are recorded in `artifacts/native-20261026-media-library-read-fix/manifest.json`. Preserved root HEAD remains `0caf8ec4a652a21d037b06e995fe21ffa7ecdbf2` with163 dirty/untracked source bytes unchanged.

Cloud run40249416425/job121337819228 confirmed three actual production-router failures: original populated media list/detail requests return200 while native dispatch reaches `GO_CONTROL_PROXY_NOT_READY` with503; the existing segment-route test still passes. The independent original-library oracle passed22 read cases. This is an in-process HTTP compatibility counterexample, not default-launcher/browser acceptance.

The repair connects native GET/HEAD collection and detail handlers to existing media normalization. It validates project/type/status filters before store reads, preserves the last query value and stable updatedAt list ordering, and reads the first valid duplicate for detail independently of list sorting. Readers do not create stores or add a writer. Other methods retain the existing Go proxy, including opaque URI/body handling, so unported media creation/upload/patch/process/index remain unfinished. No dependencies, schemas, ownership, frozen protocols or original coverage floors changed. The entire22-case original/native test matrix is byte-identical to RED. Exact-source workspace1617/original Redis ignore, original80% coverage and complete native process/browser/platform qualification remain pending.

Source2e2ecce94688dde1fbd91140e745e88c33f3de36 separately has strict1614 Rust tests/82.13373792695111%/26 checks/52 controlled reports,46 Windows library tests/5 custody cases,70 Android x86_64 device tests/25 app-UID custody cases/zero late effects, and14 actual MCP input cases with zero divergences. Older98c97f973c9d580d3e55d7e4e7da25e7659ee6ea separately passed all37 original source-dispatch jobs. These results do not qualify the current source, a PR merge candidate or full migration.

Original arbitrary pytest compatibility and zero production Python remain mandatory together; start_test_run stays unfinished per human decision. Complete all server/desktop/Android/background/provider/Fleet/recovery/upgrade/sandbox/resource/environment/path-race/package/release obligations. Keep NOT_READY. Native builds/tests/containers/caches stay in GitHub Actions; only reports return. Standing reviewed-upload authorization applies; PR only once daily09:00 Asia/Shanghai, no main merge, release or real data operation.

## Historical source-bound records

Earlier entries describe their recorded source/date. The current snapshot and exact-source reports determine present status.

# Current native migration execution — 2026-10-26

Execution branch: `codex/rust-cloud/media-library-read-red-20261026`; source base `2e2ecce94688dde1fbd91140e745e88c33f3de36`. The frozen candidate's exact published commit/tree are recorded in `artifacts/native-20261026-media-library-read-red/manifest.json`. Original root HEAD `0caf8ec4a652a21d037b06e995fe21ffa7ecdbf2` and163 dirty/untracked source bytes remain preserved.

Source2e2 has strict1614 Rust tests/original Redis ignore,82.13373792695111% coverage >= original80%,26 named checks/52 controlled reports,46 Windows library tests/5 actual custody cases,70 Android x86_64 device tests/25 app-UID custody cases/zero late effects, and14 original/native public-MCP input cases with zero remaining acceptance divergences. Source98c97f973c9d580d3e55d7e4e7da25e7659ee6ea separately passed all37 original source-dispatch CI jobs in run40193199937. Those results do not qualify a newer source, PR merge candidate or complete migration; full CI has not run for2e2.

Current executable gap: the media segment/home readers already normalize retained media records, but `/api/media` list and `/api/media/{id}` detail still fall through to the Go control proxy. Three new production-router tests use22 original-library cases, GET/HEAD, authentication, filter/error behavior, first duplicate selection, byte preservation and unchanged routing for unported POST/PATCH. The local offline original oracle passes all22 cases (13 success,7 invalid input,2 not found) without media-store writes. Native RED is PENDING; no production code is changed by this test candidate. Next: observe the exact cloud counterexample, reuse existing native normalization to connect both reads, then verify real process/browser behavior. Media creation/upload/patch/process/index, full authority/cutover and other product/platform obligations remain unfinished.

The original arbitrary pytest requirement and zero production Python remain mandatory together; start_test_run is unfinished per the human decision. All original Rust80/Go95/Python95 floors and frozen protocols remain. Keep server/desktop/Android/background/provider/Fleet/recovery/upgrade/sandbox/resource/environment/path-race/package/release scope and NOT_READY. Native builds/tests/containers/caches stay in GitHub Actions; reports only return. Standing reviewed upload authorization applies; PR only daily09:00 Asia/Shanghai, once/day; no main merge, release or real data operation.

## Historical source-bound records

The entries below describe their recorded source and date; this current snapshot and source-bound reports take precedence for present status.

<!-- native-20261025-unicode-input-fix -->
2026-10-25 actual public MCP source29efc21c/run40194965675 proved all14 original input controls and six native divergences: valid300/500 Chinese and250/500 emoji queries plus200-emoji keys were rejected, while a2-emoji short key was accepted and independently read back from real Redis. Prior source98's actual search GREEN, Windows42 tests/5 custody cases,1610 Rust tests/82.1222948331081% coverage and70 Android tests/25 custody cases/zero late effects are separate evidence; full Rust process/browser workflow and37-job source CI still require exact-source completion.

The follow-up changes required/optional string bounds to Unicode scalar/code-point counting, matching the original pinned Zod4.6.6 behavior, and adds four Rust boundary regressions for500/501-character queries,8-character key minimum including surrogate-pair traps,200/201-character key maximum and nonempty200/201-character optional filters. It changes no schema limits, parameter defaults, payload schema, hashing, durable-store format or test engine. All14 real input cases, complete original search resource benchmark, workflows, production TS and dependencies stay byte-identical. Expected complete Rust1614/original Redis ignore, original80% floor and exact public GREEN/platform checks remain pending. Other schema/path/sandbox/resource and whole-product gaps remain open.

The human retained arbitrary pytest compatibility and zero production Python together; start_test_run remains unfinished. Entire server/desktop/Android/background/provider/recovery/sandbox/package/release migration stays NOT_READY. Native compilation/caches/images remain cloud-only; only reports return. Root163 source bytes and HEAD/index preserved. Dedicated reviewed uploads are authorized; PR only daily09:00 Asia/Shanghai once/day, no merge/release/real data operation.

<!-- native-20261025-unicode-input-red -->
2026-10-25 follow-up test-only candidate: preserve the unchanged actual-image search liveness/memory benchmark and all original26 Node checks. Add an independent cloud-only public-MCP input matrix against the original service and actual stock native image, with the same production rg13 binary and separately isolated real Redis prefixes. Fourteen cases per service cover ASCII controls,300/500 Chinese characters,250/500/501 emoji, empty/500/501 ASCII queries and8 ASCII/2/8/200/201 emoji idempotency keys. Successful task admission is read back through get_task; this does not qualify test-engine execution. Real native Unicode divergence remains unproven until the new exact-source cloud report.

Original Zod4.6.6 measures Unicode code points; native required_len currently uses UTF-8 byte length. The test first requires all original public-service controls to match the declared acceptance matrix, retains every native observation, then compares acceptance. No production Rust/Go/Proto/TS/Android code or dependency/lockfile change. Source98c97f97 search GREEN (0.383ms health,12KiB parent VmHWM growth) and Windows42 tests/5 custody cases passed; its Rust/Android/full37 source gates are separate and may remain pending. No result applies to a different source or PR candidate.

Human decision keeps arbitrary pytest compatibility and zero production Python mandatory; start_test_run remains unfinished. Whole server/desktop/Android/background/provider/recovery/sandbox/package/release migration remains NOT_READY. No local native compilation or executable/cache/image download. Root163 source bytes, HEAD/index stay preserved. Dedicated reviewed upload is authorized; daily PR only09:00 Asia/Shanghai, no merge/release/real data operation.


<!-- native-20261025-search-resource-fix -->
2026-10-25: matched actual production rg13 in source d20997126aa59bc4b1dd4ea5177b34d789ceec38/run40190828477 proved both code-search defects: native health did not respond within500ms while a valid FIFO search remained in flight, and native parent VmHWM grew65368KiB for a64MiB corpus despite a4096-byte response cap. Original Node functional controls passed; its physical peak remains an observation, not a native memory-budget pass. Preserve the raw RED and all earlier setup/partial failures.

The follow-up uses Tokio subprocess I/O and concurrently drains stdout/stderr while retaining only each configured output prefix; the HTTP tools/call path awaits search without blocking the runtime worker. Existing rg arguments, exit0/1 handling, raw byte-prefix/lossy UTF-8 decoding and response schema remain. Normal stderr errors retain their format; oversized diagnostics now carry an explicit truncation marker. Five new reader tests cover complete draining, exact/exceeded/zero limits, raw UTF-8 boundaries and interruption/error handling. No dependency, workflow, benchmark, coverage floor or task-custody change. The unchanged actual-image500ms/32MiB/4096-byte/64MiB GREEN and exact-source Rust/platform checks remain pending.

Human decision retains arbitrary pytest compatibility and zero production Python together; start_test_run remains unfinished. Source934's1605 Rust tests/82.119328% and70 Android tests/25 app-UID custody cases, and olderb73's37-job CI/original Go95% results qualify only their own revisions. Whole server/desktop/Android/background/provider/recovery/sandbox/package/release scope stays NOT_READY. Native builds/caches/images stay in GitHub Actions; local source/head/index remain preserved. Daily PR only09:00 Asia/Shanghai, once/day.
## Native MCP observed HTTP blocking and matched production search engine — 2026-10-25

Actual source7375921d run40189313715/job121156717093 passed original semantic
search controls and short native search. With an actual rg FIFO held open,
original health responded0.878ms; native did not succeed within500ms (502.924ms)
while still alive. This is a scoped real HTTP liveness RED. Native memory was
not reached: host rg14 includes FIFO filenames while stock bookworm rg13 omits
them. Preserve http-liveness-red-evidence.json as HTTP-only; no memory claim.
Legacy Node VmHWM remains an observation; native32MiB budget is unchanged.

The original Node production image used node:24-bookworm-slim with apt ripgrep
(7fe490d6e parent). Both test services now use the exact actual stock-image rg
binary: its SHA is checked inside the image and after cloud-only extraction,
and its real version is retained. Only the original offline service PATH is
set to this native tool; no script/fake rg or new SDK is introduced. Native image
is unchanged. FIFO results validate exact selected-file/line/column/payload and
compare every byte after only replacing each configured workspace prefix.
Thus CLI version differences do not masquerade as Rust implementation failures.
All500ms/32MiB/4096-byte/64MiB bounds and functional controls remain. Actual
complete memory/HTTP RED on this source is PENDING. Production Rust/Go unchanged.

Earlier3d7 interpreter exit-status and9cb FIFO shape assumptions andd27 legacy
V8-budget precondition are retained as NOT_REACHED, never native failures.
Source934 strict70 real Android tests/25 app-UID custody cases with zero late
effects plus1605 Rust tests/82.119328% >=80%/26 checks/52 reports passed. Olderb73b
full37 source CI and both95% Go floors passed separately, no PR merge candidate.

The user retained original arbitrary pytest compatibility and zero production
Python; test engine unfinished. Whole server/desktop/Android/background/provider/
Fleet/recovery/upgrade/sandbox/resource/env/path-race/package/release scope remains
NOT_READY. Root163 bytes preserved. All native compile/test/tools/caches/images
stay cloud-only; reports only return. Unified daily PR09:00 Asia/Shanghai once/day;
no PR, main merge, release or real data operation now.

## Native MCP real code-search concurrency/output reproduction — 2026-10-25

Current Rust invokes Command::output synchronously from an async tools/call
handler and caps only after collecting all stdout. The original Node service
reads asynchronously and caps while draining. This snapshot changes no production
runtime bytes: only an actual-service cloud reproduction, npm command, workflow
step/branch filter and3 task lists. Actual RED remains PENDING.

Actual original TS service is an offline oracle, using the original SDK/client,
search engine and Redis code. Stock source-labeled native image must contain
neither Node/Python nor a native task fixture. Both need a short successful public
search first. A real FIFO holds actual rg open during a500ms HTTP health probe.
The same64MiB corpus then keeps4096 output bytes; kernel VmHWM growth must be
<=32MiB. Exact outputs, live status and memory peaks are saved before cleanup.
One Tokio worker is an explicitly configured supported setting. There is no rg
substitute or mocked native endpoint. A synthetic read-only host bind and cloud
host network are declared; this is not full sandbox or platform qualification.

The previously unpublished draft based on198224e6 is preserved locally. This
candidate now descends from cumulative934c3e24, retaining all seven Android
fixture fixes and avoiding a remote fork. Source934 Android and Rust runs remain
live and separately source-bound. Parent198 complete1605 Rust tests/82.120255%
>=80%,26 required checks and52 controlled reports passed. Its actual Android
failures stay archived; no report retry relabels that failed workflow PASS.
Olderb73b full37 CI and independently counted default Go95.021686% and Android
Go95.008309% passed at original95% floors; no PR merge candidate is qualified.

Original arbitrary pytest compatibility and zero production Python remain jointly
required; the user left the test engine unfinished. Whole server/desktop/Android/
background/provider/Fleet/recovery/upgrade/sandbox/resource/env/path-race/package/
release migration remains NOT_READY. No local native build or cache; reports only
return. Root163 bytes preserved. Unified PR09:00 Asia/Shanghai once/day; no PR now,
no merge/release or real data operation.

## Android MCP fixture compatibility and observation barrier — 2026-10-25

Actual source198224e6 run40174691281 built both ABIs, then API28/34 passed all14
methods; API26 passed14 methods but report collection failed. API24 passed the
original9 methods and driver-death case; four new assertions rejected actual
NDK linker warnings. API30 reaped root/descendant with no late writes, but its
cancel case observed empty stdout because cancellation could precede the root's
println. The original workload is unchanged; do not relabel this failed run PASS.

Three fixture/collector corrections retain all14 cases and original9 methods.
Bounded report retrieval uses the already proven tail -c through shell -T,
with actual remote exit status; Android24/26 head does not support -c. The
native fixture now publishes an output-ready marker only after root stdout is
flushed. Java requires it before triggering cancellation/death/root exit.
API24's exact loader diagnostic for this test-APK executable and flag0x8000001
is preserved and matched byte-for-byte (one root for the short control, root+
descendant for task stderr); other APIs require empty stderr. Arbitrary stderr
is never filtered or ignored. Probe path, hash, UID, real outcomes and output
barrier are independently checked in the report validator. Full5-API rerun is
PENDING. No production Rust/Go/Proto/frontend/TS, build toolchain or floors change.

Parent198224e6 complete Rust1605/original80% coverage passed; full workflow is
source-bound and being collected. Olderb73b37-job CI stays a separate live run.
An unpublished six-file code-search concurrency/memory reproduction draft exists;
it must be moved onto this cumulative line before any later upload, avoiding a
remote branch fork. No actual code-search RED has yet been claimed.

Original arbitrary pytest compatibility plus zero production Python remain
jointly required; the user left that feature unfinished. Entire product server,
desktop, Android, background, provider/recovery/Fleet, upgrade, sandbox/resource/
env/path-race and package/release scope remains NOT_READY. Root163 bytes preserved.
Native builds/tests/caches/images stay cloud-only; reports only return. Daily
unified PR09:00 Asia/Shanghai once/day; no PR, merge, release or real data now.

## Android MCP app-UID custody qualification — 2026-10-25

The user explicitly retained both original arbitrary pytest compatibility and
zero production Python. The stock test engine remains unfinished; no language
reduction, fixture substitution or Python exception is authorized.

Parent00d70ddb qualified actual Windows5-case custody with zero late effects,
Windows Clippy and37 original library tests. Its Linux5-case custody also passed;
its stock MCP workflow still fails at the retained test-engine success gate.
Complete Rust1605 tests and82.119328% >=original80% coverage passed; all26 named checks and52 controlled reports also passed on that source.
Olderb73b37-job CI remains in progress and separately source-bound.

This snapshot adds an instrumentation-APK-only Android native runner fixture,
not a production engine. Five actual app-UID cases cover ordinary/detached
timeout, normal root exit, driver death and real AtomicBool cancellation.
Each first proves a short native success control, binds actual PID/startTicks,
UID and detached session, observes reaping at3 seconds and a real possible late
write after6.5 seconds, and preserves original outcomes. No descendant PID is
blindly killed. NDK27d builds both existing ABIs; actual execution remains five
x86_64 emulators API24/26/28/30/34. The original9 instrumentation methods stay
unchanged; five additional methods make14 per API. Product APK must exclude
the fixture. Device JSON independently binds the test-APK executable hash.
Actual Android results are PENDING; source code alone does not qualify it.

All product server/desktop/Android/background features, existing-data upgrades,
ARM64 device execution, provider/recovery/Fleet, hostile-code/resource/env/path
race confinement and release Evidence remain required. Whole migration NOT_READY.
Compilers, tests, caches and images stay cloud-only; download reports only.
Root163 dirty/untracked source bytes remain unchanged. Unified daily PR09:00
Asia/Shanghai once/day; no PR/merge/release/production data operation now.

## Native MCP Windows task custody — 2026-10-25

Actual Windows sourcecb64c1c run40168858082/job121095415426 passed a real native
short success control, then reproduced5 surviving descendants and5 late-effect
files after ordinary timeout, detached/new-group timeout, normal root exit,
actual driver termination and AtomicBool cancellation. Four normal/timeout/cancel
outcomes were still blocked by descendant-owned pipes at the3-second sample.
The crash root also exited; its descendant still survived and wrote the effect.
This is Windows2025 process-plane RED, not a Redis lease or full GUI/device test.
Sourcec7261eb's zero-job workflow failure is NOT_REACHED; its only context fix
uses an allowed github.workspace target directory on the cloud host.

Windows execution now creates a non-inheritable kill-on-close Job Object,
creates the root suspended, assigns the actual Child handle and reopens/resumes
its verified initial thread only after admission. Cancellation is checked before
spawn/admission/resume. Timeout, cancellation and normal root exit terminate the
whole job and wait until kernel ActiveProcesses reaches0 before joining pipes
or settling. Parent death closes the sole job handle. Admission errors retain
no unfenced fallback; original output caps, complete pipe draining, exit code
handling and all11 runner regressions remain. Existing Go launcher kernel policy
is reused; existing locked windows-sys0.61.2 is promoted without changing package
versions/checksums. Linux/Android supervisor code and Go/Proto remain unchanged.
New Windows native Clippy/library tests and the unchanged5-case fixture run in cloud.
Actual GREEN/current Rust1605/original80% qualification is pending.

Parentb73b complete1605 tests/82.117475% >=80%,26 named checks and52 controlled
process/browser reports passed, with corrected derived v2 metadata at tree33be421.
Original raw results were unchanged; stale v1 report tree/count literals remain
archived as superseded. Linux5-case custody passed with zero late effects.
Original37-job CI for that older source remains separate/currently in progress.

Actual source3c4ea811 run40167843108 proved the offline original pytest executor
passed a real selected test, while the stock native image failed with task program
is not configured. The user explicitly chose to retain the original requirements
and leave this feature unfinished. Both pytest compatibility and zero production
Python stay required; no native-only language reduction or Python exception is
authorized. Do not count fixture success as retained test-engine acceptance.

Full hostile-code/resource/environment/filesystem-race confinement, Android and
other platform/device/package qualification, provider/recovery/Fleet and release
Evidence remain required. Every server/desktop/Android/background feature stays
in scope; whole migration NOT_READY. Builds/caches stay cloud-only, reports return.
Preserve root163 bytes. Daily unified PR09:00 Asia/Shanghai once/day; no PR now.

## Native MCP task descendant custody — 2026-10-25

Actual source1728419 run40155708941 reproduced surviving descendants and real
late-effect files in all5 cases: ordinary timeout, detached timeout, successful
root exit, server SIGKILL and real Redis/lease loss. Original durability, identity,
restore and workspace gates passed first. The normal-exit observer now has an
explicit live-process release barrier; corrected RED onbf095b97 run40164662168
again confirmed all5 surviving descendants and all5 real late effects.

Linux/Android task execution now reexecutes a dedicated native supervisor before
Tokio starts. It alone reaps that task's descendants, resets inherited SIGCHLD
no-wait disposition, enables the kernel subreaper and checks a service-owned
lifetime pipe. Timeout, cancellation, lost parent or normal root exit terminates
verified immediate children and adopted descendants until kernel ECHILD. It
never signals an already-reaped PID or abandons custody at a cleanup deadline.
No Android pidfd syscall or Go/Rust bridge is introduced. The supervisor frames
captured bytes separately from cleanup/exit/error metadata; user output cannot
forge control frames. Both output caps keep draining and retain UTF-8 byte limits,
original root exit/signal semantics and native spawn failures. Five new Rust
regressions cover framing, limits, malformed input and kernel parent parsing.
The existing11 completion/output regressions are byte-identical.

Actual corrected5-case GREEN and current1605 expected Rust tests/80% are pending.
Parent501a complete Rust1600/82.292606% and26 named checks/52 controlled reports
passed. Older2606 andd81f original37-job CI and both original95% Go coverage floors
passed; those different commits do not qualify this revision. No release or PR
merge candidate qualification is implied. Other operating systems retain their
existing runner and still need descendant-custody repair/platform evidence.

Full hostile-code/resource/environment/filesystem-race sandboxing and a working
retained native test-tool engine without production Python remain open. The
stock task program is not configured and forwards pytest-shaped arguments;
qualification fixtures do not prove that feature migrated. Retain every server,
desktop, Android and background feature, unique writers, original effect/recovery
identities, EFFECT_UNKNOWN, provider and platform/package/release Evidence.
Whole migration NOT_READY. Native builds/caches stay cloud-only, reports return.
Preserve root163 source bytes. Daily PR09:00 Asia/Shanghai, once/day; no PR now.

## Native MCP workspace file boundaries — 2026-10-25

Actual run 40151342282 on b486bbb8 confirmed four forbidden native task targets
read the outside fixture: parent traversal, absolute outside path, sibling-prefix
path and external symlink. Code search independently returned outside content
through that symlink. Six legitimate task targets and inside code search passed.
All observations used copied synthetic files, actual native processes and Redis,
without host mounts, published ports or user data. This was semantic RED.

Task execution and code search now share path policy. Relative workspace roots
are anchored before lexical checks; existing filesystem ancestry is checked for
external or dangling links. Task arguments become absolute, with selectors and
valid internal symlink names retained. Durable original arguments and request
hashing remain unchanged. Forbidden tasks still settle through the original
journal, with one attempt and no child spawn. The old lexical HTTP helper remains
available through its existing public re-export. The qualification child's old
fixed-target expectation now uses the absolute reference argument contract;
its original lease, completion latch, SHA-256 and timing controls are retained.
Nine new Rust regressions cover boundaries, relative roots, option-like file
names, selectors, nulls, missing paths and link behavior. New cloud GREEN is
pending and cannot be inferred from parent2606's1591 tests/82.276123% coverage.

This is current-path validation, not race-resistant process sandbox acceptance.
Filesystem swaps after validation, descendant cleanup and resource/environment
confinement remain required. The stock test-run feature requires MCP_TASK_PROGRAM
and always passes pytest-shaped arguments; a working retained native test engine
without production Python is still unqualified. Retain every server, desktop,
Android and background capability, unique writers, original recovery identities,
EFFECT_UNKNOWN, provider and release/platform Evidence requirements: NOT_READY.
Native execution/caches stay cloud-only; reports return. Preserve root163 bytes.
PR handling is one unified daily09:00 Asia/Shanghai batch.

## Native MCP process identity and remaining production scope — 2026-10-25

Actual production-image run 40149022139 on 916bf5b9 reproduced shared default
owner identities in three configurations: unset, empty and whitespace. Each
configuration used two independently observed native Rust PID 1 containers and
a real restart. All three observations reused the same identity; the explicit
operator-identity control remained stable. Original Redis startup refusal,
instance-loss/idempotency and committed-restore outcome retention passed first.

The native entry point now normalizes missing/blank instance settings and uses
an OS-entropy UUID v4 for each new process. A provided nonempty identity remains
stable. Entropy failure propagates before admission; there is no PID or clock
fallback. The exact existing getrandom 0.2.17 pin/checksum is reused. New tests
cover UUID version/variant bits with known entropy and refusal when entropy is
unavailable. The unchanged production-image probe requires nine distinct UUIDs
across the three configurations and their real restarts. New exact-source cloud
qualification is pending; no old commit's CI is counted as this source passing.

This is a native instance-ownership repair, not full MCP or whole-product
acceptance. The public test-run feature still defaults to a pytest-shaped child
command; the native failover fixture proves runner/recovery mechanics only.
A successful retained test-tool workload with no production Python dependency
is still required, along with workspace confinement and descendant lifecycle.
Retain every server/desktop/Android/background capability, original provider
identities, EFFECT_UNKNOWN, platform and release Evidence requirements: NOT_READY.
Builds and caches remain cloud-only; download reports only. Preserve original
root worktree bytes. PR handling is one unified daily 09:00 Asia/Shanghai batch.

## Android runner SDK command discovery — 2026-10-19

`ANDROID_SDK_PATH_FIX_20261019` corrects only the cloud workflow's SDK manager
lookup. Exact Android push39211011146 on1334b6d8 failed package preparation with
sdkmanager: command not found (exit127); no APK or emulator test ran. Native
source CI39211115895 and Rust push39211011008 are independent and remain pending.

The exact ubuntu24/20261012.334 image documentation and install-android-sdk.sh
show ANDROID_SDK_ROOT and cmdline-tools/latest/bin/sdkmanager. Invoke that
absolute executable, require it to exist, and retain SDK output in the report.
This changes no tool/NDK pin, license acceptance, source/runtime behavior or
coverage floor. Local native compilation remains prohibited. Package and both
emulators must actually pass at this new source; Android production authority,
missing Rust worker, ARM64 execution and full migration remain unqualified.

## Android cloud acceptance with corrected failure fixtures — 2026-10-19

`ANDROID_FENCE_FIXTURE_FIX_20261019` combines the unuploaded Android cloud
candidate with two test-only corrections on c6985bae. No production Go/Rust/
Android source or native schema changes are included. The new workflow, strict
source/APK/device report verifier and29 offline boundary cases are preserved.

Exact source CI39209415516 failed default Go tests in two new fixtures:
leader-failure resume supplied only two event artifact references even though
its committed default scope emits running, four task resets and final reset;
and attempted original witness corruption was correctly refused by SQLite's
OPERATOR_MUTATION_IMMUTABLE guard before the expected final validator.

The leader fixture now requires all four reset IDs and final reset and supplies
six distinct event references, preserving the original public event contract.
The custody test keeps that actual immutable-write refusal and separately injects
a disposable conditional read fault withholding the original witness only after
the final FAILED action row. It changes no immutable row or signature and still
requires complete rollback, original reservation retention and successful
reconciliation after the read fault is removed. No assertion or coverage floor
is weakened. Other new17 Go regression groups reported no failure in that run.
Coverage/race/Android gates of that failed source were not reached.

All native builds/tests and APK/emulator execution remain cloud-only. A separate
exact source dispatch, Rust push and Android push must qualify this new candidate.
The seven existing Java device tests do not prove the missing Android Rust worker,
production authority, successful zero-Python workload metrics or ARM64 device
execution. Keep those qualification flags false and whole-product NOT_READY.

## Cloud Android package and device acceptance — 2026-10-19

`ANDROID_PLATFORM_CLOUD_20261019` adds a dedicated workflow and strict reports on
c6985bae. Its push builds debug runtime/instrumentation APKs for both packaged
ABIs in a disposable cloud runner, then installs and executes every existing Java
instrumentation method on API24 and API34 x86_64 emulators. All seven existing
methods are required. NDK, Gradle, Java, Go and Rust builds stay in GitHub Actions.
APKs move only between jobs of the same run; local collection permits reports only.

Runtime APK inspection verifies the exact clean source, asset digests, ABI payloads
and absence of packaged Python entries. Device reports bind source, run/attempt,
event/ref, both APK hashes and the entire source test inventory. Every method
must start and finish successfully exactly once; skips, incomplete transcripts,
duplicates and rebound contexts fail closed.

This remains UNQUALIFIED until actual cloud build and both emulator jobs succeed.
The existing app still packages Rust gateway plus Go shadow control, without the
Rust Agent worker. These seven retained skills/files/OCR/persistence/lifecycle
tests cannot qualify Android production authority, full Agent functionality,
measured successful zero-Python workloads, ARM64 device execution or release
readiness. Corresponding qualification flags stay false. Subsequent product work
must close those gaps, not relabel a shadow result as a production migration.

The parent's source CI and Rust push for17 new Go refusal groups are still running
at preparation time; they need separate exact-source evidence. Original95% Go/
Python and80% Rust floors and all previous process/cloud gates remain mandatory.
No local native compilation. Whole-product readiness remains NOT_READY.

- [ ] Collect the exact Android push: package, device(API24), device(API34).
- [ ] Collect separate exact-source full CI and Rust/browser push.
- [ ] Complete Android Rust worker/Go production ownership, all retained product
      and platform behavior, and all15 native Evidence gates.

## Final failure commit boundaries and exact-source evidence — 2026-10-19

`FINAL_FAILURE_BOUNDARIES_20261019` is a test-only candidate on
`9fb10c3aff89c79e39b3eff5afa76f5069b11979`; no production source, workflow,
Proto, schema, coverage denominator or threshold changes are included.

That exact parent now has a fully collected Rust push 39188443267 PASS:
1560 workspace tests, zero failures, original Redis ignore1; line coverage
86453/105335 = 82.07433426686286% against the original80% floor. All six
terminal process cases passed with21 actual HTTP requests, including synthesis
explicit resume to done/index12. The ordinary failed-task/public-browser and
original signing/recovery process gates also passed within their bounded scope.

The separate source workflow_dispatch39188536303 FAILED:33 successful jobs,
three failures and one skipped. Default Go vet/tests passed; default coverage
13988/14747 = 94.85319047941955% still misses the original95% floor by22 covered
statements. Full Go race and Android Go checks were skipped after that failure.
Python3.10/3.11/3.12 each passed6383 tests,1 skip and61 subtests, with original
coverage95.57/95.51/95.58%. These are parent-source observations, not qualification
of this new candidate or a PR merge candidate.

New signed offline Go fixtures distinguish absent/successful source outcomes
from conclusive failures; verify independent original checkpoint/custody; refuse
stale public cursors and lost action authority; recheck action/writer deadlines
and writer tokens at final commit and replay; and roll back final witness damage
without losing the original receipt or reservation. Successful plan/synthesis
settlements also refuse lost trust, rebound operation journals and missing run
metadata. Driver coverage includes committed leader-failure resume choosing only
tasks, unavailable authoritative history, and projection transport loss without
retry. These fixtures do not replace actual Rust/provider acceptance.

Correction: earlier prose saying the f9078db7 race gate passed was wrong; that
gate and Android checks were skipped because coverage failed first. Frozen
historical review artifacts remain preserved with a separate correction record.

- [ ] Qualify this exact new source in cloud: full default/Android Go tests,
      races and original95% floors, all Rust/process gates and all37 source-CI jobs.
- [ ] Rebase and qualify the separately retained Android cloud/emulator candidate.
- [ ] Complete Android/desktop production ownership, every retained capability,
      successful zero-Python workload measurements and all15 native Evidence gates.
      Whole-product readiness remains NOT_READY.

<!-- BEGIN TERMINAL_CUSTODY_FIX_20261019 -->

## Proved synthesis failure across explicit recovery generations — 2026-10-19

`SYNTHESIS_FAILURE_RECOVERY_20261019` combines the unuploaded coverage regressions
with the actual conclusive-synthesis recovery fix on f9078db7. That parent passed
1560 Rust workspace tests (original Redis ignore1) and five of six terminal process
cases; synthesis resumed to running/index10 and then stopped. Its source CI also
failed the original default Go95% floor (13924/14713). Neither run is an overall pass.

The driver previously classified the preceding typed FAILED synthesis action as
unresolved when the explicit recovery request changed. It now retires that prior
action only after re-reading the exact committed recovery header and independently
verifying the original signed failure, its immutable dispatch/outcome pair and
source metadata cursor. Older generations retain their committed preceding scope
and still reverify the original terminal receipt. EFFECT_UNKNOWN is never skipped.
No failure record is rewritten and no task/provider retry is admitted implicitly.

Thirteen new Go test groups include the ten refusal/rollback boundaries plus
synthesis-only explicit resume, rebound/unknown source refusal and a second explicit
recovery retaining both failed generations. Existing workflows, Proto, Rust code,
coverage floors, dependency locks and frozen corpus remain unchanged. These signed
offline fixtures do not qualify actual Rust/provider behavior.

- [ ] Re-run the complete native Go, race and both original95% coverage variants
      plus six actual terminal process cases/21HTTP and all37 source-CI jobs.
- [ ] Continue the unuploaded Android cloud/emulator candidate after native repair.
- [ ] Complete all retained capabilities, platform/device acceptance and measured
      zero-Python workloads with all15 native Evidence gates. NOT_READY.


## Failure custody refusal boundaries and original Go coverage — 2026-10-19

`FAILURE_COVERAGE_20261019` is the latest unqualified corrective candidate on
`f9078db7459c2cf5dd1e4c7ba86c61ae7073f656`; the original root remains unchanged.
Correction: source dispatch 39184406764 passed default Go vet/tests, but
statement coverage was 13924/14713 = 94.63739550057772%, below the original
95% floor. Full Go race and Android checks occur after coverage and were
SKIPPED, not passed. Evidence/RC failures are downstream. No exclusions,
denominator changes or lower threshold are allowed.

This candidate adds Go refusal and corruption regressions for malformed wire,
rebound action/run/epoch/operation/owner, missing cutover and reservations, original
proof/cursor/termination history, ignored lease updates, writer/clock loss and
rollback. Restore-and-reconcile assertions retain original immutable custody.
Driver tests refuse malformed custody queries, keep the original fence and ensure
synthesis-only recovery does not admit task execution. Production sources, Proto,
locked tools and both existing workflows are unchanged. These are offline signed
Go fixtures; actual Rust/provider/public recovery still requires its process gates.

[ ] Qualify the new tests and both original 95% Go coverage variants in cloud.
[ ] Collect the separate exact Rust push including six terminal cases/21 HTTP.
[ ] Rebase the unuploaded Android cloud/emulator candidate after native repairs.
[ ] Complete all retained product/platform ownership, measured successful zero-
    Python workloads and all 15 native Evidence gates. Overall remains NOT_READY.


## Conclusive failure publication and original checkpoint custody — 2026-10-19

Exact source8c1fc1ce completed Rust strict lint/workspace tests and its coverage
job, but the source CI Go gate failed two planner-original body/time tampering
cases. Actual terminal process acceptance also failed: publish_known omitted
retained typed errors, the Rust workflow missed its already hash-pinned Protobuf
report dependency, and the planner probe assumed a planning cursor not admitted
by the current controller. These are failed-source observations, not qualification.

Rust publication now accepts only the canonical retained_failure envelope for
leader/synthesizer. Rebound/forged errors, unknown5xx, private extra fields and
other nodes remain refused before any public artifact write. Go binds the whole
original planner checkpoint to its separate immutable operator receipt, including
payload, domain/id/revision/state, original epoch, original writer and time. A
later error reducer cannot silently overwrite evidence of tampered original body
or timestamp. New source-witness and Rust publication regressions preserve all
previous refusal, replay, migration and unknown-effect checks.

The process probe uses actual native planner admission(created/index1): a single
confirmed error closes at2 and explicit default-DAG resume ends at14; unknown
planning stays at1 and cancellation at2. No phantom planning event is counted.
Synthesis counts, six scenarios,21 actual HTTP requests, original effect identity,
no duplicate dispatch, actual signature/effect journals and resource checks stay.
Offline report tests additionally refuse the old fabricated cursor. The cloud
workflow installs the existing requirements-native-protocol.txt unchanged; no
runtime fallback or unpinned dependency is introduced.

This source requires fresh cloud native builds, full original Rust80/Go95/Python95
floors, process custody and complete CI. Whole-product status remains NOT_READY,
including real providers, production ownership, desktop/Android and zero-Python
packages/Evidence. Root dirty source/index remain preserved. PRs are handled only
by the daily21:40 Asia/Shanghai batch, at most once per date.

<!-- END TERMINAL_CUSTODY_FIX_20261019 -->

<!-- BEGIN FAILURE_STATE_READER_FIX_20261018 -->

## Conclusive action failure read repair — 2026-10-18

Cloud source a69bacbb removed the v16 lease CHECK failure, but Go phase settlement
still failed with CORRUPT_RECORD. Source inspection found that the typed writer
permits FAILED while scanControlRecord rejects it through knownState. This repair
recognizes that terminal in action readers only. The generic transition map stays
byte-identical, and only the existing signed typed edge may create the terminal.
Two new Go regression groups require both phases to read and independently verify
their original history, and prove that reader recognition grants no generic
transition or resource release. All earlier proof/tampering/rollback cases stay.

The twenty existing history refusals receive static internal stage labels using
wrapped ErrCorruptRecord. The unchanged public RPC mapper retains DataLoss with
AGENT_CONTROL_HISTORY_INVALID; labels contain no credential/provider/body values.
No rejection predicate, schema constraint, corpus, dependency or coverage floor
is removed. Source a69bacbb native and full CI remain unqualified. This increment
requires new exact-source cloud native tests, six real HTTP scenarios and full
CI. Whole-product state remains NOT_READY, including desktop/Android and zero
production Python evidence. Original root files/index are retained. PR handling
stays in the single daily21:40 Asia/Shanghai batch.

<!-- END FAILURE_STATE_READER_FIX_20261018 -->

<!-- BEGIN TERMINAL_SCHEMA_REPAIR_20261018 -->

## Conclusive failure lease migration repair — 2026-10-18

The uploaded efe993e7 source failed real cloud validation: the Gateway TLS peer
fixture lacked two required AgentPlanExecutor methods, and the Go v16 lease CHECK
rejected the typed failure settlement. Rust push run39128512639 failed; the
source workflow_dispatch run39128650417 ended31 success/5 failure/1 skipped.
These results do not qualify the new terminal failure feature or its six actual
planner/synthesis HTTP cases. The last separately collected Rust+full-CI source
remains1eef89e3; whole-product readiness remains NOT_READY.

This repair keeps the v5/v16 definitions intact and advances the Go store through
v17 in one transaction. It copies every original lease column and terminal value,
then adds only FAILED_CONFIRMED to the lease constraint. The business action
remains FAILED. Only independently verified typed failure settlement can close
this lease; generic completion gains no new terminal capability. Ambiguous
transport/5xx effects remain EFFECT_UNKNOWN and keep original resources/custody.
Historical v16 cancellation tests retain their v16 assertion before upgrading to
the current schema for mutation. New Go cases cover every durable row, original
terminal values, restart admission, migration fault rollback, unchanged version
history, generic refusal and immutable history verification. The test-only Rust
TLS peer refuses both new RPCs as NOT_A_PROVIDER_FIXTURE.

Native builds/tests, coverage and actual process acceptance remain cloud-only.
Local formatting and offline/source checks are preparation, not qualification.
No PR is created or edited outside the daily21:40 Asia/Shanghai batch; no main
merge, release or production data operation is included. Root dirty state stays
untouched. Desktop/Android, zero-Python production and final Evidence requirements
still apply to the full product migration.

<!-- END TERMINAL_SCHEMA_REPAIR_20261018 -->

## Typed terminal Agent failure and recovery — 2026-10-18

The exact1eef89e3 source has collected Rust1554 tests, original Redis ignore,
82.0755 percent coverage and both actual failed-task public resume/rerun cases
(12 actual HTTP requests,17 Go observation cases per mode and original Rust
signer/effect/recovery custody). Its37/37 workflow_dispatch jobs have reported
success; final report collection remains separate from this new source.

This candidate closes only completely received documented provider rejections
for planner/synthesis with typed Rust-owned failure metadata and a separately
signed failure projection. Go atomically appends one public error, marks only
that action FAILED, terminates its lease and releases only its resources.
Replay reads the original failed checkpoint before committing its transaction.
Ordinary task failures, ambiguous transport results and5xx retain their existing
semantics. Known receipt queries require the mandatory read-only retained-proof
RPC and cannot recreate a missing original Rust signature document.

Explicit resume preserves original actions and events. A planner without output
uses the retained Python controller's default four-role DAG, keeping the original
empty public plan snapshot; nil and empty input plans select the same effective
DAG. A synthesis rejection retains completed task outputs and resumes synthesis.
The new real-process matrix requires both known recovery paths plus planner and
synthesis EOF/5xx quarantine: public cancellation,409 resume/rerun refusal,
original action/epoch/reservation retention and no second provider dispatch.
Each case binds real HTTP headers and bytes to decoded Protobuf receipts,
original Rust signature/effect journals, public artifact bodies and request hashes.

Offline report-boundary/tamper guards, formatting and generated-code checks are
local evidence only. New native compilation, Go/Rust unit/race/coverage and all
six actual process cases remain CLOUD_PENDING for this candidate. No original
Go/Python95 percent or Rust80 percent floor, frozen corpus or old mandatory gate
is weakened. The browser frontend stays TypeScript; new terminal-error UI,
provider/platform workloads, production ownership cutover, zero-Python package
measurements and complete Evidence still require final acceptance. NOT_READY.


## Failed-task recovery observation repair — 2026-10-18

Source67afdb1d Rust push39105837913 passed strict lint, workspace tests and
coverage, but its actual failed-task public rerun probe failed after Go reached
done/index16. Resume passed. The compound assertion did not identify the field;
the original failure log and reports remain preserved, so this failure is not
claimed to be explained or qualified by the independent coverage result.

The probe previously read public HTTP before Go metadata and stopped on Go alone.
It now requires both reads to show the same terminal run/cursor and complete event
count. All existing failed/successful role, runtime, request, final answer, custody,
immutable history and resource assertions remain mandatory. A17-case Go regression
runs in the actual cloud-compiled process binary before each failed-task scenario;
missing execution or missing coherent-read evidence is rejected by report validation.
Failure output now identifies each status/cursor/role condition without private bodies.

No production Rust, Go, Protobuf, frontend or workflow implementation changes are
included. Native compilation and both actual public recovery cases remain cloud
qualification requirements; Go/Python95 percent and Rust80 percent floors stay.
The separate planner/synthesis terminal-failure WIP is preserved and held until
this mandatory process gate is repaired. Whole-product readiness remains NOT_READY.


## Rust task outcome representation repair — 2026-10-18

Source232b4c26 Rust push39105008378 and workflow_dispatch CI39105019536
reported the same Clippy large_enum_variant failure: the successful result
contained at least264 bytes while the rejection contained26. Original logs
and SHA256 digests are retained under the failed candidate; other active jobs
are preserved. No actual failed-task process qualification is claimed from a
lint-failed source or from a different source's passing coverage.

The successful UpstreamTurn now uses Box, and both the legacy turn wrapper and
actual task consumer unwrap it explicitly. Conclusive rejection admission,
provider response hashes, original fencing, public bodies and all nine new
regression tests remain unchanged. No warning suppression, test deletion or
original Go/Python95 percent or Rust80 percent gate change is introduced.

Fresh Rust formatting and448 offline boundary tests pass. All Python/type
configuration, Go and249 frontend inputs are byte-identical to the prior locally
validated source, so only those scoped local type/Go-format/frontend results
are reused. Native lint,1554 Rust tests plus the original Redis ignore, full
coverage, actual public failed-task resume/rerun matrix, actual React recovery
and all37 workflow_dispatch jobs remain CLOUD_PENDING for this corrective tree.

The generated-title browser repair on7c1b40d6 is independently collected PASS:
1545 Rust tests,82.0399 percent coverage, complete actual rerun/title/mirror/
reload evidence and37/37 CI. Its results do not qualify this new task feature.
Typed planner/synthesis failure remains a separate unuploaded incomplete WIP;
Go failure settlement/history/writer denial, complete recovery/tool/live output,
real providers, server/desktop/Android/background and zero-Python release chains
and final exact-source Evidence Assembly remain required. NOT_READY.
Root163 files and its index remain preserved. PRs remain the daily21:40 unified
batch; this corrective upload does not create or update a PR outside that time.

## Signed failed-task recovery candidate on title repair — 2026-10-17

The complete retained21-file native implementation is prepared on source
7c1b40d6, including the current actual-public-field, completed-card and generated
conversation-title repairs. All18 non-documentation feature files exactly match
the reviewed9ad14b5f candidate; their parent bytes were checked individually
before reapplication. There is no executable overlap with the title repair.
The full native input set remains byte-identical to that retained candidate.

Local448 offline tests pass. The entire249-file frontend and actual public-view
fixture exactly match the newly completed74-file/638-test frontend type/build/
bundle validation; only that identical frontend scope is reused. Native Go/Rust
compilation, full coverage and actual public-process acceptance remain
CLOUD_PENDING. Expected Rust tests are1554 passes plus the original Redis ignore,
with2 added Go tests and9 added Rust tests. No local native build/test or Docker.

The candidate is preserved without upload until actual Rust/browser repair
run39029467763 on its precise parent succeeds. Source58cac61c Rust push
run39027301212 failed the generated-title mirror predicate despite rendering
the recovered answer; its passing coverage does not qualify that browser gate.
All old logs, reports, source snapshots and this complete feature are retained.
No original Go/Python95 percent or Rust80 percent gate is lowered.

A fully received bounded JSON rejection for documented provider statuses
400/401/402/422/429 is retained as a Rust-owned signed failed task outcome, with
a generic public HTTP-status message. Raw private error text is not projected.
Partial bodies, redirects, unsupported statuses and transport/server failures
remain EFFECT_UNKNOWN. No automatic provider retry is introduced.

Go requires the original verified Rust receipt and matching task settlement
before a failed dependency is considered settled. Task-phase completion releases
its own reservation while retaining the failed role. Dependents and synthesis
receive its failure warning. The actual public-process matrix requires explicit
resume that recovers the role and an explicit rerun rejected again, with original
actions/history retained, no duplicate fresh phases, exact provider response
hashes, unique Rust signer receipts and immutable recovery-context bodies.

Typed terminal planner/synthesis failure remains incomplete in a separate
private WIP. Remaining whole-run recovery, tool/live-output closure, real
provider/crash acceptance, all server/desktop/Android/background packages,
zero-Python production release and exact-source Evidence Assembly remain required.
Full-product readiness stays NOT_READY. Root163 files and index are preserved.
PR creation/update is only the daily21:40 Asia/Shanghai unified batch.

## Native browser generated-title retention repair — 2026-10-17

Source58cac61c completed1545 Rust tests with zero failures and the original
single Redis ignore. Its Rust coverage job succeeded, while mandatory actual
React recovery run39027301212 failed waiting for the recovered frontend mirror.
The original failure log,280 report files and screenshots are retained. Actual
rerunHTTP200 reached the controlled provider, old final/coder were retained at
cursor12, and the recovered final plus exactly two completed cards rendered.
The screenshot also showed the generated title reverting to the first question.

The shared conversation message replacement preserved custom titles but ignored
`autoTitleDone`. It now retains either kind of completed title while continuing
to update unfinished provisional titles. Three regressions first failed with
18 existing tests passing, then all21 passed. A fourth case retains provisional
title updates. The complete74-file/638-test frontend type/build/bundle check and
420 offline boundary tests passed. Actual browser acceptance still requires the
same generated-title/final-answer mirror, successful sealed restore and reload;
it additionally checks the generated title before, during and after rerun.
A missing/false title proof is rejected by two offline report guards.

Full-source Rust/browser push and workflow_dispatch CI remain CLOUD_PENDING for
this repair. Go/Rust/Proto, dependencies, main CI and the original Go/Python95
percent and Rust80 percent floors are unchanged. No local native build/test or
Docker stack ran. The complete failed-task snapshot9ad14b5f and planner/synthesis
failure WIP are preserved without upload until the browser repair passes.
Remaining task/run recovery/tool/live-output paths, real providers, all platform
and zero-Python release acceptance and final Evidence Assembly remain required.
Full-product readiness remains NOT_READY. PR processing is once daily at21:40
Asia/Shanghai; this repair does not create or update a PR outside that window.

## Actual React native recovery candidate - 2026-10-17

## Browser in-flight contract and terminal note repair — 2026-10-17

The actual React rerun on source2e95b2f2 reached the native public endpoint
with HTTP200, then the in-flight observer failed because a remaining callback
still read `outputs` instead of the real `agentOutputs` field. Rust push
run39024557310 retains that failure; its passing coverage is not browser
recovery qualification. The full workflow_dispatch CI remains a separate gate.

Baseline, in-flight and final inspection now share the actual public output
contract. Eight in-flight regressions use the controlled native public-view
fixture; the existing wrong-field logic first failed2 tests and passed6, then
all8 passed after repair. Failure observations record bounded counts/types and
the controlled provider is released even when an inspector rejects the state.

Recovery notes now attach to an existing completed/error role rather than
creating a second running card. Actual browser acceptance requires one completed
coder and critic, zero running cards, and visible rerun controls before and after
the real request. This also preserves the prior final during task execution.
Local418 boundary tests, Linux/Win32 each966 source-file types and Ruff pass.
The entire249-file frontend and native public-view fixture are byte-identical
to the complete74-file/634-test frontend check; that local result is reused only
within its identical frontend scope. New full-source native/browser validation
remains CLOUD_PENDING. No local Go/Cargo builds/tests or Docker ran.

Go/Rust/Proto, dependencies, main CI and the original Go/Python95 percent and
Rust80 percent floors are unchanged. The complete failed-task implementation
remains preserved and unuploaded under artifacts/native-20261017-failed-task-
recovery-v3. Typed planner/synthesis rejection, remaining run recovery/tool/live
output paths, real providers, platform/zero-Python release acceptance and final
Evidence Assembly remain required. Full-product readiness remains NOT_READY.
PR handling stays once daily at21:40 Asia/Shanghai.

## Native Agent output timeline and browser contract repair — 2026-10-17

Source `9e0f3962` completed workflow_dispatch CI run39012405690 with37/37
jobs successful, including original Go/Python95 percent and Rust80 percent
coverage gates. Separately, Rust push run39012294859 retained a failed mandatory
React recovery gate; its other native probes and coverage succeeded. The new
browser case is not qualified by the separate full-CI success.

The controlled native HTTP report exposes `agentOutputs`, not `outputs`; the
recovery oracle and its old synthetic fixture had assumed the wrong field. The
real browser screenshot also showed no completed Agent cards. React previously
ignored native `agent_output` frames; those are the only task-output frames in
the actual native stream. This repair upserts bounded completed/error cards from
public output fields, preserves existing legacy cards, excludes private provider
fields, and keeps the prior final answer until its explicit reset. It retains
the existing rerun controls and layout.

A checked-in raw public-view fixture comes from that controlled exact-source
cloud report. New regressions first reproduced the incorrect field and four
missing/incorrect timeline behaviors; targeted checks now pass. Complete local
frontend type/tests/build/bundle checks,410 offline boundary tests, Linux/Win32
966-file types and Ruff pass. Rust/Go/Proto and main CI source are unchanged.
Actual repaired React rerun acceptance and exact-new-source cloud validation
remain pending. Compiler caches, Docker images and volumes stay in the cloud.

The separately frozen21-file signed failed-task implementation is preserved
under artifacts/native-20261017-failed-task-recovery and has not been uploaded.
Carry it forward only after fixing this failure and addressing its recorded
review finding. Full-product migration, real provider/crash recovery, remaining
tool/timeline/live-output behavior, desktop/Android and zero-Python release
acceptance remain required. Readiness remains NOT_READY; PR handling stays at
most once daily at21:40 Asia/Shanghai.

This candidate starts from339a6582e6fb1e2fd0ed3880ea52f66a60abb935 and adds an
actual built-React critic rerun after initial native execution/plan confirmation.
It observes the POST from the shipped control, pauses the real controlled-provider
task, requires the old final and retained coder to remain visible, then requires
fresh critic/synthesis results, durable typed progress and the recovered final
after reload. All initial/private/public/alias/browser gates remain present.
New native/browser execution is pending; source tests do not qualify those flows.

A Go inspector must independently verify schema4/runtime3/generation1, five settled
phases, released resources and the pinned Rust progress signature. Read-only
snapshots must preserve three original Go action rows, four Rust effects, the
first ten public events and original coder output; six total Agent provider
calls plus one title request, a unique actual Rust signer journal document,
encrypted credentials and the new mirror ciphertext are required. New snapshot
unit tests exposed and fixed a mutable history alias; the observation now retains
independent data and a fixed prefix digest. No initial application data is seeded
by the browser fixture and no mutating API is called outside actual React controls.

Local408 offline public/browser validator tests, Linux/Win32966-file types, Ruff
and Go fixture format/syntax pass. Production Go/Rust/Proto/frontend and main CI
workflow inputs are unchanged. Native builds and browser acceptance remain
cloud-only with original Rust80% and Go/Android/Python95% floors intact. Latest
339 Rust and full source CI are still live; earlierb96 Rust qualification is
1545 tests,1 original Redis ignore,85536/104259 lines=82.04183811469512% plus
four actual public task-rerun scenarios. This is not qualification of a later
commit or any PR merge candidate. Whole-product readiness remains NOT_READY.

Orphaned/partial/failed/cancelled recovery, payload/credential variants, signed
failed-task/tool/timeline/live-output closure, real-provider/crash recovery, all
retained domains, desktop/Android/background packages, default zero-Python and
complete exact-source CI/Evidence remain in scope.

## Public completed-resume and synthesis-alias candidate - 2026-10-17

The candidate starts fromb96ada4fe7e8d4e354696c18eeab8c3e8d09944e. Its exact
Rust workspace test step, original80% coverage gate and actual public HTTP task
rerun/refusal matrix have passed in run39008917742; final report collection is
pending. Source CI39008999116 has passed Docker, Go default tests and the
original95% coverage gate; full race/Android and downstream qualification are
still running. A previous3ff Docker download timeout remains a failed historical
result, not a pass borrowed fromb96. No PR merge candidate has been qualified.

This test-only candidate adds actual Rust HTTP completed-resume and all three
synthesis aliases (synth/leader/synthesizer). It requires completed resume to
retain the original final, outputs, actions and history without a new provider
call. Alias reruns send literal resynthesize=false, retain task outputs, reset
the current final, admit only one new synthesis, verify exact original operation
replay, release phase resources and exercise seven HTTP refusals while paused.
These four new cases expect25 recovery POST commands and19 provider exchanges;
GET inspection is separate. They have not run natively yet. The original private
RPC, public task-rerun, browser and full CI gates remain retained. No production
Go/Rust/Proto/frontend or main CI workflow input is changed by this candidate.

Local252 offline validator tests, Linux/Win32965-file types, Ruff and Go fixture
format/syntax checks pass; the new guards first failed before implementation.
All native compilation and process qualification remains on GitHub Actions.
Failed/partial/cancelled resume, payload/credential variants, actual React
recovery controls, failed task/tools/timeline/live outputs, real providers,
all retained domains, platforms/background workloads, default zero-Python and
complete exact-source Evidence remain required. Whole product stays NOT_READY.

## Public recovery candidate and exact-source verification - 2026-10-17

The candidate is based on3ff6492902cd4027b105af620b1b8d6b3f801638. That
source has passed cloud Go vet, default tests and the unchanged95% statement
coverage gate (job117321342183, completed coverage at05:52:19Z). Exact profile
counts, full race, Android and all37 source-CI jobs are not yet collected. Docker
job117321342091 failed because crates.io indexmap download timed out; its failure
is retained and a same-source retry remains pending. Source CI39006972812 and
Rust push39006914824 are distinct validations, neither is a PR merge candidate.

This candidate wires public Rust POST resume/rerun through fresh Go recovery
preview, authenticated Rust custody, hash-checked draft/context/base/final bodies,
and Go CAS commit. RPC conflict statuses are retained and missing custody config
is refused before draft persistence. Credentials and private keys stay in Rust;
Go stores metadata and opaque body references. Nine new Rust boundary tests and
an additional actual HTTP rerun matrix (critic/researcher, synthesize true/false,
seven refusals each) are source only until the exact cloud revision qualifies.
The existing private-RPC matrix, original workflows, all coverage floors and
249 frontend inputs remain retained. Public HTTP and provider HTTP request counts
are separate, and public admission does not claim the private preparation retry.

Local222 offline validator tests, Linux/Win32965-file mypy, Ruff and installed
Rust/Go formatting checks pass. No local native compile, Go test, Docker build,
real data action, PR mutation or release operation was performed. These local
checks do not establish native runtime success. Whole-product readiness remains
NOT_READY. Completed/failed resume, synthesis aliases, payload/credential variants,
actual React recovery entry, failed-task/tools/timeline/live-output behavior,
real-provider recovery, all retained domains, desktop/Android/background workloads,
default zero-Python ownership and complete exact-source Evidence remain required.

## Typed task-rerun progress evidence - 2026-10-17

Exact e738e464 Rust push qualification is collected:1536 tests/1 original ignore,
82.07839491827406% and all four actual role/synthesis scenarios (22 HTTP effects).
Signed original outcomes and history remain unchanged; Rust custody and Go atomic
note/reset-or-done work in these controlled-provider processes. Source full CI
fails its unchanged Go95% floor at94.72212513107306%; full race/Android are skipped.
The new candidate adds boundary tests, never coverage exclusions or relaxed floors.
Public HTTP resume/rerun/React, failed tasks/tools, real providers, all platform
workloads/default ownership, zero-Python and complete Evidence remain unqualified.
Whole-product readiness is NOT_READY; older b743 source37/37 does not qualify e738.

<!-- native-planner-worker-20261011 -->
The current isolated candidate adds authenticated typed planner execution and historical node queries to the production Rust worker. It reuses the native request policy, reads the immutable request body by its bound Rust artifact reference, checks the stored signed grant and installed epoch immediately before one bounded HTTP exchange, and persists received-result evidence before publishing a Rust-owned public-event reference. The planner path reads budget data without schema/pragma writes. It never turns an unknown effect into a fresh dispatch.

Local source/codegen checks and cloud qualification are separate. The new controlled HTTP process probes cover a confirmed response and an interrupted response, restart, exact HTTP action/epoch/node headers, immutable projection and one request across replay. Python only orchestrates isolated fixtures and seeds oracle inputs; it is not the application runtime. Live-provider qualification, Go proof consumption and phase/DAG settlement, all task roles/tools, the public Agent flow, full retained feature workloads, desktop/Android/worker distribution and zero-Python runtime evidence remain unfinished. Readiness remains NOT_READY; no production data or main-branch promotion is authorized.
<!-- /native-planner-worker-20261011 -->

## Rust node custody progress — 2026-10-11

| Capability | Native owner / implementation | Current evidence | Remaining acceptance |
| --- | --- | --- | --- |
| Agent node effect journal | Rust worker `agent_node_effect` / `authority_store::agent_nodes`, additive schema v5 | Prepared source and fifteen native regression tests; cloud pending | Actual worker RPC/provider calls, independent signed outcomes, Go DAG settlement, public workflows and platform/recovery workloads |

The journal reserves individual signed nodes under an installed action epoch;
replayed/absent outcomes remain EFFECT_UNKNOWN and known canonical responses stay
in Rust custody. No epoch is implicitly installed, no imported event is outcome
proof, and no Agent production cutover is claimed. The exact `a9799fa7` staging
repair passes all 37 CI jobs with the original Go/Rust floors. Full readiness
remains NOT_READY; all retained product matrix entries still require acceptance.

## Agent node control progress — 2026-10-11

The next snapshot adds native Go node dispatch intent ownership and typed
`AgentNodeControl` begin/read RPCs, plus Rust validation against the existing
phase claim and live lease. This is a prepared control slice awaiting cloud
native tests. It does not promote the Agent product row to integrated or cut over:
actual Rust provider/tool effects, independent outcomes, DAG dependency
admission, phase settlement and recovery remain unfinished. All original Agent
presets, actions, platform coverage and zero-Python acceptance still apply.

The preceding `ca84511a` exact-head CI passed 37/37 jobs with original floors.
Its reports are under `artifacts/native-20261011-ci-contract-sync-preview`;
`a9799fa7` is the subsequent Android staging repair under cloud validation.

# Native runtime migration matrix

<!-- docs-language-switcher:start -->
[中文](../../README.md) / [English](../../README.en.md)
<!-- docs-language-switcher:end -->

## 2026-10-11 exact cloud results and source-contract/package repair

The authorized twelve-file tree is uploaded as `e416cf59` / tree `1f200669`.
Rust run `38105173434` passes both required jobs: 1416 tests, one original Redis
ignore, all 15 crates, and 76311/93271 = 81.816427% line coverage at the unchanged
80% floor. The two semantic-hash regressions pass. The actual Go/Rust signing
process cases and the five-delegate layered sidecar semantic benchmark pass;
latency measurements remain informational under the existing workflow settings.

Full CI run `38105173957` finishes with 34 successful jobs and three failed
Python test jobs. All fourteen Go/Docker gates pass; default coverage is
10277/10816 = 95.016642% and Android coverage is 10103/10626 = 95.078110%.
Each Python version fails the same four source-contract/inventory cases while
reported coverage remains 95.51%-95.58%, above the original 95% floor. Existing
Evidence/RC jobs passing for this 4.8.0 workflow do not prove native 5.0 readiness.
Exact outcomes, report hashes and retained failures are in
`artifacts/native-20261011-full-ci-repair-preview/full-ci-evidence.json`.

The follow-up candidate derives Android test versions from VERSION, verifies
both platform SQLite connectors and the complete offline frontend/native build
chain, and regenerates the inventory's two missing Python-owned domains without
changing authority. Repeated Windows asset-publication refusals also require a
bounded same-move retry: persistent denial restores prior resources, and a
failed restore retains them for explicit recovery. The first Windows failures
and diagnostic results remain preserved; no permission or registry change occurs.
The five affected suites pass all 36 offline/source tests and mypy 2.4.0 passes
all 959 source files in Linux mode. This new source remains unqualified by cloud
CI until its reviewed snapshot receives specific upload authorization.

Rust, Go and Docker builds/caches stay in GitHub Actions, and only reports are
downloaded. The earlier authorized cache cleanup is complete with documented
bounded remainders; no further Docker start, broad prune or production-data
operation is part of this repair. Actual Agent node/provider/tool execution,
durable effect settlement/reconciliation, and complete platform/zero-Python
qualification remain required. Full migration and readiness stay **NOT_READY**.

**Current authorization inputs — 2026-10-10:** the new typed Go Agent
authorization RPC calls production Rust custody after durable Go admission and
rechecks current authority before returning. Focused real-store regressions
pass; the process fixture now requires this registered RPC for signing, replay,
restart and terminal denial. All three actual Go producer preflight cases pass;
all ten complete Go gates pass at the original 95% floor (95.007396% default,
95.068699% native_android). The interrupted aggregate is recovered from
successful command receipts and an independent immutable-source rehash; host
exit/container removal are unobserved. Both Rust test services reject the new
method and pass pinned Rustfmt; Rust compilation remains cloud-only. Script lint,
959-file source typecheck and 15 boundary tests pass. Explicit authorization
uploads exactly sixteen reviewed files as `92833d06` / tree `8b8a1318`.
Exact cloud run `38097512432` passes the production Go authorization RPC in all
three real UTC plan/tasks/writer-expiry cases, immutable replay across forced
Rust restart and terminal Go/Rust denial. Complete Rust checks pass: 1414 tests /
one original Redis ignore, all 15 crates and 76260/93234 = 81.794195% line coverage
at the unchanged 80% floor. The collector matches all 806 native inputs and local
HEAD/index; only 4,562,578 report bytes are downloaded. Compilation/caches stay
in the cloud. Earlier `4ffc3f2` evidence remains historical for its own snapshot.
Actual Agent effects and full migration remain unfinished; readiness is `NOT_READY`.

**2026-10-10 process signing checkpoint:** exact cloud commit `7ca579c` passes
actual real-UTC plan/tasks signing through production Rust custody and Worker
over pinned TLS, six rebinding denials, exact epoch installation and immutable
journal replay across a forced Worker restart. Run `38044427626` remains failed:
the writer-expiry test waited for the old signed deadline while actual Go writes
renewed the writer. The reviewed two-file correction waits for the current Go
writer deadline and keeps the explicit denial code. All three local producer
cases pass. Authorized commit `4ffc3f2`, tree `363d19ff`, is uploaded; exact
cloud run `38046474182` **passes** all three real UTC signing cases, immutable
replay after forced restart, terminal scope denial and valid two-receipt
journals. Complete Rust checks pass with 1414 tests/one original Redis ignore
and **81.795755%** line coverage at the original 80% floor. Only 4,558,173 report
bytes are downloaded; all 804 local runtime files match. The exact-commit receipt
is `agent-signing-writer-fix-preview/cloud-evidence.json`. Signing is qualified;
actual Agent node/provider effects and the full migration remain unfinished.
Current Go batch `agent-grant-current-v2` passes all 10 default/Android gates,
including both races and exact **95.000931% / 95.062547%** coverage against the
unchanged 95% floor; the final receipt confirms unchanged Go inputs. Rust caches
were explicitly cleared with source/index integrity checks; no new host Rust
build was started. Agent provider/node effects, handoff, full daemon topology,
platforms and release acceptance remain open. **NOT_READY**.

**2026-10-10 Agent signing checkpoint:** an additive typed signing purpose
now invokes Go lease renewal before Rust issuance, with exact durable epoch,
request/plan/claim binding, bounded expiry and immutable retry bytes. Rust Worker
format/strict Clippy/all 145 tests and focused Go signature regressions pass.
The lease producer in this new test is controlled; actual Go/Rust signing and
provider effects remain unqualified. Complete prior PASS receipts belong to the
preceding input. Current Rust qualification now passes in the user-authorized
cloud snapshot `291092e9210570416036d4a7292f53498a8572d8`, actual run
`38034954077`: formatting, strict all-target/all-feature Clippy, 1414 passing
tests/one existing Redis ignore, all 15 crates and **81.797900%** line coverage
at the original 80% floor. The clean cloud revision and local source/index match
are recorded in `artifacts/native-20261010-rust-cloud-preview/cloud-evidence.json`.
Only small reports were downloaded; compiler caches stayed in the cloud.
Current complete Go gates and actual Go/Rust signing remain pending. **NOT_READY**.
The isolated real-UTC Go store/RPC producer probe passes planning/tasks,
replay/rebinding/cancellation and independent writer expiry (`agent-real-utc-probe-green-v4`);
it does not qualify the Rust signer, TLS or provider/artifact effects.

**2026-10-10 execution admission checkpoint:** the actual Go store and registered
AgentRunControl RPC now support native execution claim/renewal. The metadata and
execution fences remain distinct. Both Go domain authorities, immutable request
and plan binding, lease/resource reservation and replay receipt commit together.
Invalid raw UTF-8 identities refuse before persistence; current focused tests
cover bounded default/planning leases, damaged/expired replay, actual SQLite
write rollback, scope loss and cancellation/plan-edit denial. Read paths now use
one shared transactional scope check without weakening the rules.
`agent-execution-go-replay-scope-v17` passes. Full default tests pass, but complete
coverage attempts remain failed at 94.665665% and 94.973222%; both original failed
receipts are retained. The next frozen batch is `agent-execution-go-full-v3`.
That batch now passes default vet/tests and exact **95.020201%** coverage on Go
digest `755d8d9b6e32`; all 374 Go/Proto input hashes match. All ten default/Android
checks now pass, including both race suites and Android **95.073185%** coverage;
the original floors are unchanged. Source and owned-container cleanup are verified
(`agent-execution-go-full-v3.json`). Current complete Rust qualification also
passes: all 15 crates, 1409 tests/one original ignore, 1410 inventory entries,
complete LCOV and **81.773383%** at the original 80% floor
(`agent-execution-rust-full-v3.json`). Both oracle-image failures are retained;
only the verification environment changed, all 3673 product input bytes match.
The actual Go/Rust lease/read product probe passes (`agent-execution-product-v1`):
admission, replay, renewal, terminal denial, body reopen and public HTTP/NDJSON.
Its fixed clock 1000 and signed fresh-empty data are declared; both containers are
removed, no RAM archive. Runtime bytes still match the qualified inputs; only
these three migration Markdown records changed afterwards.
Signed Rust Agent effects, durable provider execution/recovery, nonempty handoff,
platform and exact-head release completion remain open.
**NOT_READY**.

Previous Agent metadata slice: Go owns the actual event cursor, projection and
operation receipt in its existing control store. The private typed RPC requires
loopback authentication, authoritative process mode and a transactionally checked
domain fence. SQLite/RPC regressions pass; 62 original-reference histories match
all 1000 checkpoints. Source-bound proof:
`artifacts/native-20261009-agent-events-contract-green.json`. All ten Go
default/Android gates pass on unchanged digest `6830e490faeb`, including both race
suites and 95.087178% / 95.162398% coverage at the original 95% floors; source and
RAM-cleanup receipts pass (`agent-events-go-full-v2.json`). Complete current Rust
qualification for those preceding metadata receipts is superseded by the current
full Rust receipt above. Rust body custody and public reads are locally verified;
the complete public Agent API, actual fenced effects/recovery and nonempty legacy
handoff remain open; opaque artifact handles do not prove these. **NOT_READY**.

Current Rust prefix parity correction preserves the first four distinct recognized
planner roles even after long invalid/duplicate prefixes. A real public-HTTP
regression first returns four fallback roles instead of the reference two; after
the production fix all ten real Go/Rust controlled-provider scenarios pass.
Current fmt and strict all-target/all-feature Clippy pass. Complete all-feature
tests pass **1394**, with one original ignored test. The first snapshot omitted
the gitignored real Vite bundle and failed `production_contract`; its receipt
remains. A genuine build from unchanged frontend inputs adds 110 files (3,336,573
bytes), and the original unmodified test then passes. Rust source bytes are
unchanged by this topology repair. Default intermediates occupy 3,669,757,952
RAM bytes. After sharing the cfg(test)-only queue lock between Hub and HTTP
router tests, all 198 Gateway unit tests and current strict Clippy pass. The
original complete 80% coverage gate passes **74329/91151 (81.544909%)**,
with all 15 crates, 1395 inventory entries, 1394 passing tests and one original
ignored test, and complete LCOV. Input `7f89c13480e1` changes only test
synchronization from the preceding snapshot; every frozen fixture and test
assertion is unchanged. The 12 GiB RAM disk/14 GiB memory/zero-swap verification
container is removed, with its 9,221,550,080 bytes of intermediates/source copy
released and no cache archive. The initial 10 GiB capacity refusal and subsequent
A2A concurrency failure remain recorded. Proof:
`artifacts/native-20261009-agent-prefix-qualify-v3.json` and its coverage/cleanup
receipts.
Proof: `artifacts/native-20261009-agent-prefix-full-test-ui.json` and
`native-20261009-agent-prefix-freeze-v3.json`. No remote provider, durable Agent
product, zero-Python production, device or exact-head release proof is claimed.


**2026-10-09 Agent durable control checkpoint:** Go metadata now retains pending
approval, active-run orphan checkpoints, terminal resume/rerun and snapshot
updates. Both new regressions and the full Windows Store suite pass; restart
reads and identical retries retain history without claiming execution authority.
The actual Python writer and enabled automatic resume now use existing ownership
denial before filesystem/worker mutation. All 54 affected tests pass without
skips, plus Ruff/local Mypy; direct start/approve/resume/rerun cannot call providers
after control authority changes. All ten Go default/Android/race/95% gates pass
in executable RAM (`99296f01d834`, 349 files): default **95.146884%**, Android
**95.215456%**. The verification container and 991,043,584-byte RAM cache are
removed; no build cache is archived. Android-tag tests do not qualify an APK.
The real legacy
exporter supports policy/target only: nonempty Agent import/fencing/rollback,
actual public run/event/DAG/execution/recovery and browser/provider/platform
acceptance remain open. Review: `native-20261009-agent-durable-control-review.md`.
Keep `NOT_READY`; fresh isolated signed lifecycle tests are not legacy-source
migration proof.

**2026-10-09 build capacity and interactive Agent checkpoint:** current production
inputs pass complete workspace fmt/check, strict all-target/all-feature Clippy
and two full all-feature test runs, each 1394 passed/one original ignored. The
repeat reuses 599 artifacts; RAM cache remains 7951 files and 4,176,035,014 logical
bytes. The child-only scratch and registry/metadata guard passes 64 regressions;
missing toolchains are not implicitly downloaded. The approved 1964-file cleanup
adds 631,775,232 bytes of D: free space and preserves 55 sibling hashes. See
`native-20261009-rust-final-policy-evidence.json`.

Interactive Agent pure compatibility has 103 reference cases; eight actual
Go-daemon/Rust-public-HTTP scenarios pass with a controlled provider. The fixture's
zero-budget expectation was corrected to the reference's unlimited semantics;
positive 20-token budget stops before the next tier and preserves synthesis.
Cryptographic input reconstruction confirms the later change touches only that
qualification example, and its current eight scenarios and strict Clippy pass.
This grants no durable authority: the browser's actual `/api/agent-runs`, plan,
rerun/resume/cursor/restart recovery, current Go 95%/race, current Rust 80%
coverage, remote provider and whole-platform/exact-head CI remain open. Keep
`NOT_READY`; prior failed receipts remain failures.

**2026-10-08 current verification and search qualification:** Docker recovered;
persistent outputs are on C: and Linux Rust intermediates use executable RAM.
Stable 343-file GUI Go v5 passes all ten original gates, including both race
suites: default 9458/9947 (95.083945%), Android 9284/9757 (95.152198%). Current
415-file Rust input `f308ae998b47`, frozen over 3638 complete files, passes full
workspace fmt/strict all-target/all-feature Clippy, 1355 default tests (one
ignored) and all-feature coverage 73301/89502 (81.898729%). Both original floors
remain unchanged. Forced-search prefetch passes thirteen focused tests, including
22 offline projection-oracle cases: live prefetch progress, hardened result
context, caching, seeded budgets/citations, failure context and disconnect before
model dispatch. Bindings are the `search-prefetch-freeze`, `search-prefetch-focused`,
`search-prefetch-ram-rust-gates` and `search-prefetch-ram-coverage` receipts.
The earlier 413-file C-bind test timeout on Windows 9p and prior disk failures
remain failures. Windows original real-S3 gates pass after an actual race
loader preflight fixed test-only synchronization-library linkage; production Go
remains CGO disabled. Seven storage tests, ten worker tests and the actual Go
race integration exercise three of five fresh MinIO providers, including
versioned C, hard-kill replay and six lost-response/takeover cases without
duplicate PUT/version. Receipt: `native-20261008-provider-current-windows.json`;
all five fixtures are stopped with data/logs retained. Remote-provider and
whole-product recovery acceptance remain open. Earlier
package receipts do not qualify this newer Rust source. No agent cache deletion
or runtime-volume removal occurred. Status remains `NOT_READY`.

**2026-10-08 native CLI/mobile, local qualification:** source
above `bbcbdb51` adds mode/address/provider-key/OCR arguments, mobile control
readiness, optional masked input and Windows/Linux/Termux browser glue. Focused
unit/source boundaries, actual Windows/Linux terminal restoration, native
headless/mobile HTTP and LAN/peer workloads pass. Both Go build variants pass
all ten original full gates at the 95% floor; Windows checks/security and Rust
fmt/strict Clippy/workspace tests/80% coverage pass. Current binaries complete a
nonempty owned model/search/file workload without an installed interpreter.
Actual default browser/Termux/device recovery, complete configuration GUI,
platform packaging and whole-product/provider/CI acceptance remain open. The
credential-storage draft at that checkpoint was separate. These named local slices
do not rebind earlier package receipts or change `NOT_READY`.

**2026-10-08 configuration GUI, implementation/local integration:** above local
commit `0caf8ec4`, Go hosts only the private configuration page and native process
lifecycle; the retained React page provides seven settings and launch controls.
Local encrypted settings have one kernel-held writer; signed control-domain
ownership/data migration still requires separate qualification. The first frozen
Windows candidate `0cd16dcc5b02` passes save/start/stop/reload/restart, with the
user-supplied conversation-page screenshot and a successful native HTTP message
stream against an owned fixture model. Frontend full gates pass 613 tests.
Current code repairs late restart after confirmed close, both HTTP/native-window
stale-state close races and Windows exclusive port classification. The Go
controller atomically checks confirmation and fences starts. Corrupt encrypted
settings are retained until explicit recovery, and real Windows/Linux
settings-owner hard-kill/reopen probes pass. Focused launchgui coverage is 97.7%;
GTK confirmation/callback boundary tests pass. These are named local boundaries,
with actual native modal cancellation still open. The v4 freeze contains 343 Go
and 412 Rust inputs; three fresh Go Windows binaries build on C: and the unchanged
Go sources pass three source-security variants. Matching pinned Rust gateway and
worker build offline on C:. Actual frozen-v4 Windows HTTP/DPAPI/native-process
integration passes 34 checks: model streaming, nonempty upload/read/original,
restarts with retained token/file, corrupt-ciphertext refusal and explicit
clear/recovery, and owned-tree cleanup. The native window/launcher entry and
browser message are not exercised by this harness. Full v2 default coverage failed
at 94.979374%; subsequent complete attempts failed with D: disk/container I/O,
and v4 Go execution also failed under the new `/tmp` mount's default `noexec`.
The original 95% floor is retained. The authorised exact task-cache deletion
remains unexecuted after automatic approval rejection; human recovery is pending.
Legacy import, actual native-window/platform close behavior, current
window/launcher workloads, fresh Android/package bindings, provider recovery and exact-head CI
remain open.
Scope: implementation and named local integrations, not complete acceptance.

**2026-10-08 async Rust browser startup:** the gateway now connects to the real
gRPC sidecar on an owned runtime thread without nesting a runtime inside async
startup. Actual sidecar red/green tests and complete pinned fmt/strict Clippy/
default workspace tests pass (1349 tests, 123 suites, one ignored). The current
412-file Rust component is bound per file to the GUI freeze. Both all-feature
coverage attempts fail under disk/container I/O with no metric; the original
80% coverage gate and whole-product acceptance remain open.

Generated from ownership JSON, route modules, launchers, Compose files, Go/Rust
packages, and CI jobs — not from README claims. Completeness is **wired native
behavior with evidence**, not file/crate counts.

**2026-10-07 Windows desktop window:** the default supervisor now launches the
actual WebView2 platform host. A real authenticated React text-upload/read/source
workload and separate default-launcher process-tree/hard-kill qualification each
pass seven checks at unchanged dirty source `6eb60ff37692`. The persistent token
is retained and all owned WebView2/backend descendants exit on supervisor death.
The production UI has no JS business bridge or provider/control credentials.
The earlier immediate-restart failure is retained. A bounded wait now uses only
the normal writer claim after release/expiry, and the UI checks the proxied Go
control route. The secure draft passes twelve actual rapid-restart checks with
retained token/file bytes and unchanged old fence until natural expiry. This
delta and SQLite failure cleanup tests are committed locally at `ff3fab80`, with
unchanged product inputs `a15030bc4314`. Fresh clean-commit Windows build/vet/test,
WebView2 workload, rapid-restart and zero-finding security checks pass. The full
candidate Go gates pass at 95.050863% default and 95.028941% Android; their original
source bindings are retained and canonically match the commit.
These are local Windows slices; the Linux consumer slice is recorded below.
macOS windows and fencing, launcher
configuration/mobile flows, chooser and all business workflows, upgrades,
packaging and exact-head CI remain open. Whole-project status is **未完成 / NOT_READY**.

The Linux GTK/guardian candidate passes all ten full Go gates and
retains the original 95% floors: default 95.036252%, Android 95.071938%. Its 299
files have ordinal digest `7fc6247cb68c` (Windows path-order digest `744ee239b959`).
Actual non-root SDK DOM/file/cookie/profile and default-supervisor hard-kill,
orphan custody, natural writer-lease restart and retained-source checks pass.
The 22-source-file delta is now integrated locally above `ff3fab80`, with original
bytes backed up and canonical equality to the qualified manifest. Shared Windows
build/vet/test, actual WebView2 SDK and restart regressions also pass.
The clean consumer image `16b2934ad5cd` bundles all five native executables and
static assets, runs non-root with no Python/Node and default Docker seccomp,
and visibly renders the Chinese React desktop. Actual native pointer/keyboard
and GTK chooser upload, text preview, original view and byte-identical download
pass for 129 English/Chinese bytes. Same-container restart retains auth and both
REST/UI source bytes and restores the visible desktop. Source, image, packages,
bundle and screenshot bindings are in
`native-20261007-linux-consumer-workload-and-ui.json`. No production acceleration
override was introduced. Earlier tools-image blank captures and independent
GTK/WebKit controls are preserved; their environment difference is unresolved.
Permissions, all retained business flows, whole-product zero-Python counters,
macOS, ARM64 execution, platform packages and exact-head CI remain open.

**2026-10-07 clean Android OCR package:** local commit `71b05a62`, source digest
`22a28aaf6548`, produces APK `cf00d5ca167a`. Actual upgrade retains UID/token and
all 44 business files. Seven device tests, 26 recovery/UI checks, 17 file checks,
ten EXIF/public-disconnect checks and new-generation React upload/text/PDF-render/
byte-identical downloads pass on API 35 x86_64. Both ABI binaries pass inspection;
ARM64 execution and Go shadow-to-authoritative cutover remain unqualified.
Formula/media, all-platform desktop/launcher, full ownership/provider settlement
and exact-head CI/Evidence remain required. The Windows window slice is recorded
above; the remaining desktop platforms and launcher flows are still required.
The preserved package qualifies its exact recorded source, not later desktop
edits. Whole-project status remains **未完成 / NOT_READY**.

**2026-10-06 native control custody:** clean base `3406f7ad` passes all 37 CI jobs,
closing the prerequisite failures below. The new default Rust worker generates
and loads its independent encrypted control key, exposes typed epoch/PUT signing,
and persists immutable issuance receipts. Authoritative Go storage execution,
including renewable claims, calls this path after durable claim and rechecks
ownership/lease before sending unchanged payloads. Three actual MinIO providers
pass native custody, Unicode byte reads, TLS, process-kill/restart and stable
object-version checks. Administrative promotion is still an offline fixture;
the leased action reaches `VERIFYING`. Full Fleet custody/rotation, proof settlement,
all-domain/platform migration and release Evidence remain required. Status remains
**未完成 / NOT_READY**. Exact logs and current coverage scope are in `continuation.md`.

The custody checkpoint `005e5bb6` now passes all **37/37** exact-head CI jobs,
including Evidence Assembly, release-package and RC checks. The next qualification
adds six actual response-loss scenarios across three providers, including a
versioned bucket, with Go race enabled. After worker death and action lease expiry,
epoch 2 reconciles the original epoch 1 dispatch; real absence stays unknown until
the delayed original PUT is verified. The recovered receipt survives another
worker death. Neither recovery path repeats a PUT or creates an epoch 2 dispatch.
These outcomes stop at `VERIFYING`; they do not certify Receipt/Commit outcome,
risk assessment, live production promotion or whole-product readiness.

**2026-10-05 CI prerequisite repair:** pushed `181dbdf6` passes 31 complete jobs,
including native Go, MCP failover and hybrid. Rust tests/coverage need the actual
Vite build, and the Go provider stage needs module downloads before proxy refusal.
The workflow now prepares those inputs and disables Go module lookup during the
provider run. Both local Linux production-contract cases, the frontend build,
ten workflow guards and module verification pass. Exact-head CI/Evidence remains
open; status remains **未完成 / NOT_READY**.

**2026-10-05 pushed checkpoint and CI repairs:** `7fe490d6` is pushed; its exact-head
CI passes 28 jobs and the Go format/vet/whole-test/race/coverage stages, but six
upstream jobs fail before complete Evidence qualification. Current repairs isolate
Python compatibility images to offline hybrid reference tests, supply a real Rust
MCP failover fixture, install complete Rust oracle dependencies and keep authority
refusal explicit in the Go TLS boundary. The combined actual-MinIO runner passes
seven storage tests, ten worker tests and three Go-promoted provider subcases;
its emitted production-worker hash is `399db5c1...481a90` on pinned Rust 1.85.0 /
Go 1.27.1. The local Windows TLS boundary and native fixture execution pass.
These are local integration/source qualifications; production Rust key custody,
all remaining route/domain ownership, desktop/Android and repaired exact-head
CI/Evidence remain open. Status remains **未完成 / NOT_READY**.

**2026-10-05 verification slice:** the frozen Go store race completes with 1083
passes at its measured thirty-minute bound. Dedicated production S3 configuration
now reaches the default Rust worker through the supervisor; ten actual Linux
provider tests pass, including TLS, forced process restart, binding-checked exact
receipt replay and a versioned third provider. Windows default-binary qualification
also passes ten tests from the native build directory after isolating an OS write
denial. Actual Go control promotion, signed epoch/grant issuance, TLS dispatch and
independent provider reads pass on all three providers. These use an offline signer
and do not prove production Rust key custody or full-fleet cutover.
Resumed whole Python reaches 5629 passes and 95.574917% but fails two now-repaired
tests; the final frozen `70b29cf9` rerun passes **5631 tests / 95.589801%**. The zero-Python checker
now explicitly reports source-contract scope and unverified deployment. Historical
coverage values below remain bound to their older inputs; no exact-head release
credit or full-product readiness is claimed. Status remains **未完成 / NOT_READY**.

**2026-10-04 verification slice:** mirror source fencing, independent native
inventory import, force-kill recovery, terminal revocation and pre-admission
handback pass 12 native and 100 Python cases. A real Python Age producer passes
native import/revocation, original-writer handback, sequence 1→2 and decryption;
the native candidate stays permanently denied. Source and target restore locks
are retained and any unknown restore fence blocks. Twelve Redis Lua scripts are
now Rust-owned with unchanged TypeScript oracle bytes; actual Redis acceptance
passes after fixing RESP error-buffer poisoning. Frozen input `33acecda...ab8c6c`
passes fifteen-crate Rust line coverage at 80.732473% and 1334 executed tests,
with one intentional provider ignore separately exercised against Redis. The
producer Git metadata discrepancy prevents exact-head release credit; status
failures now refuse generation. Whole Python reaches 95.580237% with 5614 passing
cases and two failures, now repaired; fresh whole validation remains pending.
Current Go coverage passes at 95.030835%. Whole race times out only the store
package at its default ten-minute bound; its thirty-minute rerun remains pending.
A rebuilt no-Python/Node candidate proves native memory writes, sibling shutdown,
writer-lease refusal/expiry recovery and normal SIGTERM. Actual three-service
Compose v1 channels and namespace-owner restart preserve state. Full
production admission, post-effect handback, restore consumption, all public
parity, platform/provider and release qualification remain open; readiness stays
`NOT_READY`. Exact source bindings and logs are in `continuation.md`. Preserve
concurrent workspace-home, projects, automation and stateless-MCP work.

**2026-10-02 historical slice:** typed `control/v1.GetBackupPolicyRecipients` replaces
the newly added HTTP/JSON recipient read. Four current Linux Rust/Go process tests
pass, including actual ciphertext verification, replay, force-kill/restart after
the recorded lease and unavailable-RPC refusal. A corrupt restore-fence fail-open
was reproduced and fixed; its added regression awaits rerun. This is local
**集成通过**, not **完成切换**. Mirror source/target attestation, durable data-domain
admission, handback, restore-consumer and browser proof remain open. Whole native
coverage/race runs were interrupted by a local Docker I/O failure; no older
coverage result is credited to the new RPC. See `continuation.md` for exact logs.

**2026-10-01 sealed-mirror slice:** `frontend_mirror_store` is declared (python -> rust,
4.9.4) and its Python writer is mechanically denied at the single choke point;
`deepseek_policy::backup_mirror` ports the store and the three public routes are mounted
only after the cutover. Two-way byte-level oracle parity passes 8/8
(`artifacts/backup-mirror-parity-probe.json`). No domain is flipped in the default
deployment; the mirror has **no source fence or transfer document** yet, so Rust reads
the same directory Python wrote and a cutover still means stopping the Python service.

**2026-09-29 current checkout:** branch `codex/indexmap-std-feature`, base HEAD
`0e340dc3695890e8d85d59c8263192f0593fb79e`, clean before this slice.
The Go control-claim, **signed per-domain promotion**, cutover and signed-apply
HTTP chain is **集成通过 locally** on an isolated store; it is not a production
ownership transfer. No domain is flipped in the default deployment,
`release/native_runtime_ownership_v1.json` remains the baseline, and 5.0
readiness is `NOT_READY`. The 2026-09-26 and 2026-09-27 entries below remain
historical snapshots, including their then-current HEAD values.
Sections 2-4 still aggregate some routes and platform flows; they do not yet
provide a per-capability source entry, observable behavior, implementation,
compatibility case, platform and evidence record for every existing feature.
That inventory work remains open and no aggregate row may be counted as
完成验收. The control-authority slice below records those details explicitly.

Re-verified 2026-09-26 against branch `codex/indexmap-std-feature`, HEAD
`79aba745c7f17101349e64edc8e2cca101c873df`, clean worktree at the start of the
slice. `release/native_runtime_5_0_evidence_v1.json` is still `NOT_READY`. Rows
below keep their historical evidence text until that row is re-measured. A row
this slice re-measured uses only these states: 未实现 / 框架 / 单测通过 /
集成通过 / 完成切换 / 完成验收. **集成通过** means the native entry serves a
legal success and refuses an illegal request in-process. It is not **完成切换**:
the default launcher and image still start Python, and readiness is unchanged.
The `/api/skills` row and the `skills` row were re-measured later the same day with
this slice's files still uncommitted in the worktree, so "clean worktree" above
describes the start of the earlier slice, not that measurement.

**2026-09-27 addendum (uncommitted worktree on the same HEAD):** the Go control
plane gained schema v8 — a `control-authority-v1` authority head, its append-only
checkpoint journal, and append-only cutover authorizations — so a control domain can
now actually be promoted, but only when the deployment opts in
(`DEEPSEEKD_CONTROL_AUTHORITY`) **and** presents the live authority tip. Opting in is
refused unless `DEEPSEEKD_INTERNAL_BEARER` is configured, and every `/internal/*`
request now requires that bearer from a loopback peer (401 otherwise; no control plane
at all when unconfigured), so the shipped default is unchanged. Section 5's
`internal/store`, `internal control API` and `cutover` rows and section 9 item 7 were
re-measured by that slice; **no domain is flipped** and
`release/native_runtime_ownership_v1.json` is untouched.

Companion files: [`continuation.md`](continuation.md),
[`go-action-admission-plan.md`](go-action-admission-plan.md),
[`worker-execution-plan.md`](worker-execution-plan.md). Historical 4.8.1–4.9.x
plans remain; this matrix is the unified tracker.

Legend: `doc` documented target; `code` native code exists; `wire` production
or public entry uses it; `local` this workspace verified; `ci` exact-head CI;
`prod` production owner. `py` = Python still owns the live path.

## 2026-10-11 Go/Docker cloud execution and cache cleanup

The approved test-only expiry repair is uploaded as `9dd2ea89` / tree `a5dbe4d3`.
Exact run `38101509722` passes all fourteen Go/Docker jobs, including both
default/Android tests and races, Android-compatible SQLite and the actual
native worker process boundary. Default coverage is 10277/10816 = 95.016642%;
Android coverage is 10103/10626 = 95.078110%, at the original 95% floor.
Only 1,259,118 report bytes are downloaded. The exact source match and result
are recorded in `artifacts/native-20261011-go-docker-cloud-retry/cloud-evidence.json`.
Run `38098810886` and its failure logs remain historical evidence; six other
jobs in the new full CI run still fail and full release readiness is NOT_READY.

The authorized obsolete task-cache cleanup is executed. All 25 Docker volume
objects, 23 retained volume contents, 3574 source files and the real Git state
are preserved and verified. Offline supported VHDX compaction returned space:
observed C: +1.7 GiB and D: +73.6 GiB. Docker is stopped again. The audit receipt
is `artifacts/native-20261011-go-docker-cloud/cleanup-summary.json`.
34 approved task archives (18.3 MiB) remain after automatic review rejected the
bounded retry; 21 referenced build records remain while unrelated records are
preserved. No broader prune is authorized by this cleanup result.

Rust, Go and Docker compilation/tests stay in GitHub Actions; no compiler cache
or Docker image archive is downloaded. Full CI still requires Linux typing,
SDK/Hono audit, docs navigation and benchmark hash-order repairs. Agent node
execution, provider/tool effects, recovery and platform qualification remain
required; release readiness is **NOT_READY**.

## Local integration — 2026-10-07

The authorised local merge is applied at `37efd8e9`, with reviewed tree
`678ce430`. The isolated API 35 x86_64 package `32b35b1cc71b` (dirty source
`c593437df2d7`) passes package inspection, retained-data upgrade, three device
tests and the complete 26-check recovery/UI workload. Its Go plane remains
shadow and does not establish production ownership. Actual plain-text upload,
reader and exact source bytes passed, while image/scanned-PDF uploads exposed
a missing platform connection. New APK `bde81447a61a` (source `ab9d9f0b5616`)
now qualifies the streamed authenticated platform connection: seven device
tests, 26 recovery checks, 17 file checks and ten EXIF/public-disconnect checks
pass, plus actual browser upload/Chinese text/PDF page-two rendering and exact
source download. Upgrade preserves UID/token/all 25 business files. Its Go
plane remains shadow and ARM64 execution is unqualified. Worker test profile
fixes pass complete Linux coverage at 81.454954% with unchanged source inputs;
the final source-bound commit/package and exact-head CI remain required.
Current receipts and remaining gates
are recorded at the top of [`continuation.md`](continuation.md).

The resolved source retains the clean primary `707a0528` and the isolated task's
Android, browser authentication, Skills parity and store fencing work. Both Go
race/vet/95% coverage variants pass; the actual Rust HTTP comparisons pass
133 read, 49 mutation/recovery and 20 run cases. React checks and actual browser
create/edit/disable/reload pass. The current Android Java code compiles, while its
new APK/device workload and exact-head CI remain unqualified. Online Skill and
Android product OCR/media paths remain open. Full proof scope, source hashes,
unchanged thresholds and retained pre-integration APK are in
[`continuation.md`](continuation.md#retained-integration-preview--2026-10-07).

The preceding comparisons qualify the retained pre-merge review source. The
clean `D:/deepseek` checkout remains at `707a0528`; the isolated worktree holds
the authorised merge and ongoing source changes. Exact-head CI is pending.
Status remains **未完成 / NOT_READY**; retain every whole-product gate.

### Retained primary migration record


## Current audit — 2026-10-06

Source: `release/native_runtime_ownership_v1.json` (**51** domains; trace/generated stores are included and `frontend_mirror_store`
was added on 2026-10-01 as `data`, python -> rust at 4.9.4, `rust_data`). Current
production authority is Python. Target owners are 5.0 goals.

| Domain | Target | Current prod | Native code | Wired | Evidence | Blocker |
| --- | --- | --- | --- | --- | --- | --- |
| public_http_listener | rust | py | deepseek-gateway routes registered | chat + MCP + A2A + Go public `/api` status | local gateway + Go tests | remaining Python `/api/*`, `GO_CONTROL_ADDR` |
| llm_gateway_sse | rust | py | gateway request-prep + non-stream + SSE execution | **SSE wired, byte-parity verified locally** | `chat_stream.rs` (15 unit) + `tests/chat_stream.rs` (7 real-boundary) + byte-identical probe | exact-head CI; `/api/chat` NDJSON |
| chat_completions_fast_path | rust | py | route exists; non-stream loop runs tool rounds through `dispatch` | wired; boundary-verified | `tests/chat_execution.rs` (real scripted upstream: continuation, data branch, budget exhaustion) | streaming tool loop; exact-head CI |
| chat_streaming_openai_sse | rust | py | `chat_stream.rs` decoder + encoder + read loop | wired via `chat_completions` | byte-identical to oracle (`b9129475…`); 6 scripted upstream cases | tool-round refusal is in-band; no `/api/chat` |
| chat_streaming_ndjson (the `/api/chat` protocol) | rust | py | `deepseek-policy::chat_stream_events`: the seven-event vocabulary, `encode_stream_event`, the accumulator, `merge_usage_totals`/`usage_int`, and the streaming tool-call merge; `deepseek-policy::chat_diagnostics`: `diagnostics_with_tools`/`diagnostics_with_usage`/`diagnostics_with_search`/`search_round_count` | **ported; wired by `deepseek-gateway::chat_ndjson`** | `chat_stream_events_parity_probe.py` **PASS**: 21 events byte-identical (including the `done` envelope and its `usage` key order), 11 usage merges, 8 streamed tool-call sequences (raw accumulator + finalized), 4 tool-diagnostic cases, 17 usage-diagnostic cases over the `round(x, 1)` tie corpus, 5 search-round counts and 6 search-diagnostic cases, all against the imported oracle; 15 unit tests; `tests/chat_ndjson_route.rs` | search prefetch, edge inference, cascade, agent mode and the gateway-attempt/semantic-cache/cost/trace diagnostics blocks are refused or outstanding |
| openai_facade_translation + composition | rust | py | `openai_facade::openai_to_internal_payload` — the six forwarded fields (`model`/`messages`/`stream`/`thinkingEnabled`/`localBaseUrl`/`temperature`), the seven dropped (`tools`, `tool_choice`, `max_tokens`, `top_p`, `reasoning_effort`, `thinking`, everything else), and the two refusals (`invalid_payload`, 400); plus `native_chat` — the `call_deepseek`/`prepare_deepseek_call` composition (validate → memory → build) with `PreparedOpenAiChat` | **ported and probe-verified; not yet invoked by the route** | translation byte-identical (`openai_facade_parity_probe`, **56 keys, 12 204 chars**); **composition byte-identical** (`native_chat_composition_parity_probe`, **15 cases, 298 431 chars** — body + diagnostics + tool names + api key); 10 unit tests | **the native route still builds its body from the OpenAI request directly** (`request_preparation::prepare_chat_request`), which **forwards six fields the oracle drops** and **omits `thinkingEnabled`/`localBaseUrl` that the oracle sets** — a visible divergence on a public route (§五.11). Remaining: `AssemblyEnv::from_env` + its settings env readers, `request_base_url`, the error envelope, a real-upstream test. **Measured and closed on the way:** the composed tool list has **no `web_search`** (`searchEnabled` is never forwarded) and `forced_search_mode` is **structurally unreachable** here, so no refusal is owed for it |
| chat_message_key_order (nested) | rust | py | `request_assembly::NESTED_ORDERS` — the message/tool-call key orders the body renderer reconstructs | **fixed** — `messages` now `role, tool_call_id, content, tool_calls` (a superset serving all three oracle message shapes) plus a `tool_calls` entry `id, type, function` | composition probe byte-identical; `request_assembly_parity_probe` unchanged at 1 946 077 chars | the old `["role","content"]` rendered a tool result as `role, content, tool_call_id` and a call entry as `function, id, type`; the assembly probe's corpus has no tool-role turn, so only the composition probe could see it |
| assembly_env | rust | py | `assembly_env::NativeAssembly` — the nine `AssemblyEnv` fields bound from the server environment (five settings `Default`s, `budget_store` + `LedgerDeps`, `FileStore` + `attachment_context` expander, `local_clock::system_local_now`), with the file-index guard returned as a flag | **landed; not yet invoked by the route** | 7 unit tests incl. both sides of the index guard (a 70 000-char attachment trips it, a short one does not) and the unset-root refusal | **env readers for the settings are not ported**, so only a default-configured deployment agrees; `DEEPSEEK_INFRA_ROOT` unset is an error rather than a degrade (unlike `chat_tool_loop`, the assembly has nowhere else to read the stores from) |
| chat_message_normalization | rust | py | both layers fail closed on the same codes | aligned | 101 passed (`df7dfa13`); `oracle_layering_probe.py` | none for preparation; SSE/tool rounds separate |
| tool_round_control (layer 1) | rust | py | `tool_rounds.rs`: accumulator, lenient normalize, round decision, message assembly, force-final | **implemented; wired into the non-streaming loop** (`chat_tool_loop.rs`) | byte-identical to oracle (`ca9b072a…`), 36 keys / 12 scripts; 24 unit tests; `docs/GATEWAY_TOOL_ROUND_PARITY.md` | streaming round continuation; layer 2's unported branches degrade, not block |
| tool_dispatch_seam (layer 2a) | rust | py | `deepseek-policy::tool_dispatch`: envelope, `parse_tool_arguments`/`safe_limit`/`tool_call_name`/`is_parallel_safe_tool`, branch inventory + routing, parse→gate→route order | **ported; wired — `chat_tool_loop`'s runner calls `dispatch` per call** | byte-identical to oracle (`9d491ef3…`), 49 keys; `docs/GATEWAY_TOOL_DISPATCH.md`; boundary test pins the follow-up request | none |
| tool_branch: generate_chart | rust | py | `tool_dispatch::generate_chart` + `chart_markdown_table` | **ported; wired via the loop** | in the same 49-key diff; boundary test asserts the markdown table reaches the model | none |
| tool_branch: data_transform | rust | py | `tool_transform`: `data_transform` + 4 operations + helpers (json-path, csv, stats) | **ported; wired via the loop** | in the 80-key batch diff (`3f088f27…`) | none |
| tool_batch (layer 2b) | rust | py | `tool_batch`: `execute_tool_calls` batching + cancellation + `role:"tool"` message assembly | **ported; wired — the loop runs one batch per round** | in the 80-key diff; concurrency not reproduced (sequential group = same index-ordered list) | thread pool is a mechanism; the 7 unported branches degrade to "Tool did not run", visibly |
| tool_branches: search family | rust | py | `tool_search`: `web_search` + `compare_search_results` (callback injected via `ExecutorContext`) + `search_result_key` | **ported; wired via the loop (no provider yet → "not enabled for this request")** | in the 104-key diff (`a6aa9b0e…`) | the web-search provider the gateway owns |
| data_layer_storage (memory/reminders/projects) | rust | py | memory/reminder stores; legacy and Workspace project read projections | tool reads and native public data reads wired; memory/reminder writes gated | store probes, `tests/data_routes.rs`, project oracle and process proof | project mutation ownership, upload/extraction and cleanup; full production cutover |
| data_branch: reminders | rust | py | `reminders`: store + `create_reminder` + `list_reminders` + `delete_reminder` + `due_reminders` + `parse_due_at` | **ported; wired via the loop's `WorkspaceContext`** | byte-identical to oracle (`a636cd45…`), 74 keys; 171 tests; file bytes incl. key order; boundary test writes through the fence | `due_reminders` ported but not yet in a compared corpus |
| data_branch: memory triple + memory index read path | rust | py | `memory`: store + `suggest_memory` + `recall_memory` + `forget_memory` + normalization/fingerprint/category/conflict helpers + **the turn-state half** (`prepare_memory_state`, `apply_explicit_memory_command`, `format_memory_context`, `memory_scope_candidates`/`_label`, `upsert_memory`, `clear_memories`, `delete_memory_by_id`) + **`memory_index`**: the `local_rag` memory-collection read path (`hash_text_embedding`/`normalize_vector`/`cosine_similarity` reused from `attachment_context`, `bm25_scores`, `_python_normalize_query`, `parse_embedding`, `load_candidate_rows`, `_search_db`, `search_memories_index`, read-only on `.local-rag/rag.sqlite3`) | **ported; wired via the loop's `WorkspaceContext`**; the turn-state half and the index provider are ported but unwired | byte-identical to oracle (`97187819…`), 194 keys; **index read path byte-identical (`memory_index_parity_probe`, 64 keys, `turn::differing = 7 of 8`)**; 400 tests; `docs/MEMORY_STORE.md` | **the bonus is not bounded — measured**, and the provider that reproduces it now exists, so the wiring must inject it rather than `None`. The `sqlite-vec` deployment still refuses (`VectorTableNotReadable`): `vec0` is a Python-loaded extension, absent from every shipped dependency set and from CI. **Wiring `chat_execution` is the remaining step** |
| workspace_file_lock (shared) | rust | py | `file_lock`: exclusive OS lock, `LockFileEx` retry / `flock` split | **ported** (used by `memory` and `mutation_gate`, both now reached from the loop) | in the same 206 tests, incl. cross-thread serialization | none |
| data_branch: projects read path (slice E1) | rust | py | `projects`: id validation, the `normalize_*` family, `read_project`, `public_project`, `list_projects` | **ported; wired via the loop's `WorkspaceContext`** | byte-identical to oracle (`787f519d…`), 76 keys; `docs/PROJECTS_STORE.md` | none |
| tool_catalog (28 definitions + schema index + ordered trees) | rust | py | `tool_catalog`: `available_tool_definitions` + `tool_parameter_schemas` + `schema_for_tool` + `agent_tool_definitions` + `ordered_tool_definitions` / `ordered_tool_definition` (the `OrderedJson` trees the request body renders from; `python_json::loads` reads the asset order-preservingly) | **ported; consumed by the assembly render; not wired** | byte-identical asset + 18-key parity probe (`a2fa62de…`); asset round-trip test (parse + indent renderer reproduce the committed bytes); 231 tests; generated from the oracle rather than transcribed | the `mcp__` / external-MCP arms are injected; `None` reproduces the oracle escape hatch |
| search layers 1+2 (planning/normalize/rank/cache) | rust | py | `search`: `normalize_search_query_text` + `simplified_retry_query` + `should_search_for_query` + `search_intent` + `search_reason_for_query` + `search_queries_for` + `tavily_options_for_query` + `search_domain_filters` + `normalize_search_response` + `aggregate_search_rounds` + `rerank_search_results` + `search_result_score` + `domain_from_url` + `normalize_search_url` + `compact_search_tool_result` + `search_round_status` + `rounds_in_order` + `search_round_from_cache` + `should_retry_tavily_error` + the cache | **ported; not wired** | byte-identical to oracle (`a4259543…`), 97 keys; 231 tests | the HTTP layer is next: `search_tavily` + `search_tavily_with_retry` + a shared clock for the cache. Live path measured ~5% available, so a stub upstream is the verification route |
| search HTTP layer | rust | py | `search`: `search_tavily` + `search_tavily_with_retry` + `format_upstream_error` + `tavily_request_body_json` | **ported; transport unimplemented** | byte-identical to oracle (`b5077e1e…`), 113 keys; the transport is a `dyn Fn` parameter, so the whole path runs offline | WIRED: `search_provider.rs` (`TavilyConfig` + `reqwest::blocking` transport + the `web_search` callback) bound in `chat_tool_loop`; `reqwest` gained the `blocking` feature. `search_budget` and `progress_callback` remain out, with owners noted in the module docs |
| search prefetch (slices 1-4) + per-turn context + request-shaping leaves | rust | py | `search`: the three payload predicates + the two `format_*` + `search_multiple` (parallel); `context_taint`: **the whole module** — guard, both tables, alternation, `scan_text`, the hardening trio, `classify_request_messages`, `build_taint_report`, `report_is_tainted`, `taint_status`; `dynamic_context`: the reader of `searchContext` + `append_context_to_latest_user` + the per-turn helpers; `request_shaping`: the parallel hint, `tools_for_payload`, `forced_artifact_tool_name`, `normalize_reasoning_effort`, `has_image_content`, `count_payload_attachments`, plus `empty_memory_state` / `memory_scope_from_payload`; `context_engine`: **complete** — the token half (heuristics, estimators, breakdown, window lookup, budget plan, `token_trim`) and the identity half (`base_context_id` with a new `sha1` dependency, `build_context_diff`, `build_engine_diagnostics`); `context_manager`: **complete** — tool ordering, the count window, the token-aware pass, the counters and the merge; `model_router`: **complete** — auto-routing, the explicit path with the vision override, `cascade_plan`, `quality_gate`, `router_status`; plus the **consumed surface** of `edge_inference` (three query-shape patterns + the two payload readers) and `normalize_model_name`; `request_messages`: fail-closed `normalize_chat_messages`, both validators, the tool-call helpers and `MESSAGE_HARD_LIMIT` (the content expander is **injected** — the attachment path reads the file index); `budget_manager`: the **pure half** — the pricing table and cost arithmetic, the policy with its payload override, the in-memory `ToolBudget`, the scope key and the cost diagnostic, plus a byte-level float fix in `python_json` (`serde_json` renders a fraction-of-a-cent cost as `0.000049` where Python writes `4.9e-05`) | **slices 1-4 + the assembly ported; `context_taint` complete; not wired** | byte-identical to oracle (`84b6f0f6…` 2461 lines; `49e390b4…` 176 keys; `e3a065e9…` 39 keys; `7c7860c9…` 121 keys; `08a48874…` 209 keys; `347c7fb2…` 69 keys; `0e22a712…` 75 keys; `65c1e23c…` 21 keys; `adfbfd90…` 406 rows — the whole assembly, byte-identical); lib-test harness **fixed** by a committed `rust/.cargo/config.toml` rustflag (374 tests green) — see `continuation.md` | remaining: **the assembly is ported now** (`de2bd60a`, probe closed by `02976415`): the probe pair is byte-identical over **406 rows** (md5 `adfbfd90…`, every branch the corpus can reach, including the forced `tool_choice` object and the taint block's builder-owned order) — **not wired**, since the production chat path builds its own thinner body today. Remaining: the file **vector index** (`local_rag`, ~1,200 lines; refused via `NATIVE_FILE_VECTOR_INDEX_NOT_READY`/501 until then), the OS local-timezone resolution, `search_if_needed`, and a production caller for the assembly. The `edge_inference` edge-routing half (~430) is **not** in this closure |
| data_branch: projects branches (slice E2) | rust | py | `projects` branches + `file_cache`: `list_project_files` + `read_file_chunk` + `load_cached_file` + `project_file_cache_dir` | **ported; wired via the loop's `WorkspaceContext`** | byte-identical to oracle (`5baaaba2…`), 29 keys; `docs/PROJECTS_STORE.md` | **data layer complete and wired**; the A1 gate test's rare failure led to a poisoning fidelity fix (see docs/PROJECTS_STORE.md) - narrowed, not closed |
| workspace_mutation_gate (slice A1) | rust | py | `mutation_gate`: fence read/assert, exclusive OS lock, durable generation counter, `mutation_scope` | **ported; wired — the loop's data writes pass through it** | byte-identical to oracle (`57e0ede2…`), 32 keys; 155 tests incl. a multi-thread serialisation case; `docs/WORKSPACE_MUTATION_GATE.md` | none |
| core_utils_scorer (slice C) | rust | py | `core_utils`: `query_tokens` + `score_chunk` + `utc_now_iso` + `latest_user_query` | **ported; not wired** | byte-identical to oracle (`2170fb90…`), 37 keys; 180 tests; `docs/RETRIEVAL_SCORER.md` | **oracle is non-deterministic here** (hash-seed dependent `[:80]` cap) — the port is deterministic by design; unblocks slice D and `search_files` |
| tool_branch: fetch_url | rust | py | `fetch_url`: `resolve_public_url` + DNS-time `ensure_public_address` + redirect revalidation + cache + HTML extract; gateway `locked_http_get` pins the resolved IP | **ported; wired via the loop's `FetchContext`** | byte-identical to oracle (`844b896f…`), 30 keys; `docs/FETCH_URL.md`; `chat_route_refuses_a_private_fetch_url_target`; locked TCP test sends the oracle Host/UA | trafilatura is not a production dependency, so the HTML-parser fallback is the shipped path; `gb18030` decode uses `encoding_rs` |
| tool_branch: search_files | rust | py | `search_files`: json_hybrid over `.file-cache` / `.projects/*/files` plus read-only `search_files_index` on `rag_items` collection `files` | **ported; wired via the loop's `WorkspaceContext`** | byte-identical json_hybrid probe (`133204b5…`), 3423 chars; `docs/SEARCH_FILES.md`; `chat_route_searches_cached_files` | does **not** call `index_file_payload` (Python remains the RAG writer); `rag_vec` deployments skip the sqlite path |
| tool_branch: create_mindmap | rust | py | `mindmaps` + `generated_files`: SVG layout/render + `.generated/{id}.svg` | **ported; wired via the loop's `WorkspaceContext`** | byte-identical SVG probe (`be02bc5f…`), 5979 chars; `docs/MINDMAP.md`; `chat_route_creates_a_mindmap_svg` | unique-id creates, not a dual-written durable table |
| tool_branch: create_document | rust | py | `documents`: format aliases, section/table normalize, MD5 theme, OOXML zip + CID PDF | **ported; wired via the loop's `WorkspaceContext`** | content-model probe byte-identical (`a09bbde4…`), 4798 chars; `docs/CREATE_DOCUMENT.md`; `chat_route_creates_a_docx_document` | Office/PDF **bytes** are not python-docx/reportlab fingerprints; files are valid zip/`%PDF-` with CJK |
| tool_branch: create_pptx | rust | py | `presentations`: slide normalize, layout picker, MD5 theme, 16:9 OOXML zip | **ported; wired via the loop's `WorkspaceContext`** | content-model probe byte-identical (`d360f5e4…`), 3676 chars; `docs/CREATE_PPTX.md`; `chat_route_creates_a_pptx_deck` | pptx **bytes** are not python-pptx fingerprints; `create_presentation_from_text` stays a slides-skill path |
| tool_branch: python_eval | rust | py | in-process AST allowlist matching `PYTHON_EVAL_RUNNER` (no CPython child) | **ported; wired** | probe byte-identical (`b545a8f9…`), 3458 chars; `docs/PYTHON_EVAL.md`; `chat_route_evals_a_python_expression` | integers are i128 (overflow refuses huge factorials the CPython ints would accept) |
| tool_branch: browser_* | rust | py | safety gate + in-memory sessions + static HTML controller + **CDP engine sidecar** (`deepseek-browser`) reached over versioned gRPC | **ported; wired — the engine is selected when one answers `Status`** | safety probe byte-identical (`ae657d74…`), 2252 chars; **engine parity probe PASS with 0 differing HTML bytes** across six fixtures; `engine_live` (real Chromium, every declared action); `browser_engine_e2e` (**10 PASS** across the process boundary); `docs/BROWSER.md`; `docs/specs/browser-engine-sidecar.md` | no image carries Chromium and no CI lane runs the engine (staging 4); media/RAG snapshot writes stay Python; the static controller still does not fetch http; the download file name is a GUID under CDP `allowAndName` where the oracle reports the link's attribute |
| tool_policy_pure_core (layer 3a) | rust | py | `deepseek-policy::tool_policy`: guards, sanitizers, schema validation, metadata + capability tables | **ported; wired — the loop's executor attaches a policy per request** | byte-identical to oracle (`26c7723c…`), 158 keys; 30 unit tests; `docs/GATEWAY_TOOL_POLICY_PARITY.md` | none |
| tool_policy_engine (layer 3b) | rust | py | `deepseek-policy::tool_policy`: `ToolPolicy.evaluate`, denial output, diagnostics, taint, `AuditSink` + JSONL writer, args hash, `tool_policy_status` + `ToolPolicySettings` + `ToolAuditPaths` | **ported; wired — `ToolRoundExecutor::from_env` builds the main-chat profile** | byte-identical to oracle (`bae3a9e5…`), 257 keys; 82 unit tests; `docs/GATEWAY_TOOL_POLICY_PARITY.md` | payload-driven narrowing (capability/allowedTools/approvedTools) and the context-taint firewall are not ported; config env reader not ported |
| policy_url_route_parity | rust | py | `url_guard::validate_url_access` delegates to `tool_policy::evaluate_url_safety` | **aligned (route now matches the oracle); flag off** | `guard::*` keys compare the route against the oracle over all 59 URL cases in the same 257-key diff | `path_guard` still a different (containment) operation — needs its own slice; do not enable `DEEPSEEK_RUST_POLICY` before that |
| mcp_jsonrpc | rust | py | `mcp_hub`: initialize/ping/tools/list/call + resources/prompts | **wired on native `/mcp`** | `mcp_initialize_and_tools_call_are_native`; `python_eval` `2+2` → `4`; `docs/MCP_HUB.md` | external `mcp__*` bridging refused as tool error; production HTTP still Python |
| data_route: /api/reminders (+ /due) | rust | py | `deepseek-gateway::data_routes` over `deepseek-policy::reminders`; registered ahead of the Go `/api/*` catch-all | **wired on the native edge; mutating actions gated** | `tests/data_routes.rs` (9 real-HTTP cases through `create_production_app`): gate refusal + no file, the flip writing for real, fence generation `2`, byte-identical refused delete, due-marking persistence and second-poll silence, oracle 400s, and the auth boundary | **`list` is served for real; `create`/`delete`/`due` are refused with `NATIVE_REMINDERS_WRITE_NOT_OWNED` until the `reminders_store` cutover** (declared, cutover 4.9.4) — the same gate the tool loop applies |
| memory_v3_schema (projection layer) | rust | py | `deepseek-policy::memory_schema`: `public_scope`/`storage_scope`/`public_type`/`legacy_category`/`normalize_source_ref`/`public_source`/`public_confidence`/`public_memory`, the policy pair (`assert_memory_safe`/`readable_scopes`/`skill_can_read_memory`), and the store/search operations (`list`/`add`/`edit`/`delete`/`search_memories`/`memory_context_for_skill`) over the existing `deepseek-policy::memory` store | **ported; wired via `/api/memory`** | byte-identical to oracle (`d0bbb075…`), **164 keys / 18 935 chars**, shown not blind; 15 unit tests; `docs/DATA_ROUTES.md` | the store is the *same* `.memory/memories.json` the chat turn writes — one authoritative writer, gated identically |
| data_route: /api/memory family | rust | py | `data_routes`: `GET`/`POST /api/memory` (list/add/clear/delete/deletebyid), `DELETE`/`PATCH /api/memory/{id}`, `GET /api/memory/search`, `POST /api/memory/conflicts` | **wired on the native edge; mutations gated, reads served** | `tests/data_routes.rs` (10 cases): all four POST actions + DELETE + PATCH refused with no file, the flip writing for real (generation **4**, two saves), the 409 conflict path checked **before** the gate, `replaceIds`, and the bare-`int()` limit 400 | three measured corrections recorded in `docs/DATA_ROUTES.md`: identical content is **not** a conflict, one `add_memory` bumps the generation **four** times, and `public_confidence("nan")` is `1.0` |
| rag_hot_path | rust | py | deepseek-rag | no | document-prep sidecar | query/index ownership |
| tool_sandbox | rust | py | policy crate | no | none | sandbox execution |
| url_path_capability_policy | rust | py | deepseek-policy | **URL aligned; path partial** | crate tests + 59-case route parity | `path_guard` root-containment vs oracle argument scan — separate slice |
| fastcdc_chunk_pipeline | rust | py | deepseek-backup / storage | no | library tests | worker dispatch |
| age_crypto | rust | py | backup-crypto | helper binary | helper tests | production key path |
| s3_minio_streaming | rust | py | deepseek-storage s3 | optional feature | local MinIO e2e (not this HEAD) | signed ops + kill/takeover |
| object_set_validation | rust | py | deepseek-storage | library | frozen corpus | production writes |
| receipt_commit_verification | rust | py | storage + proof | library | frozen corpus | provider-backed Receipt |
| backup_restore_data_movement | rust | py | storage/transfer | no | library / some MinIO | Go claim → Rust effect |
| federation_ciphertext_transfer | rust | py | deepseek-federation / transfer | no | journal corpora | Gate A leases |
| ed25519_sign_verify | rust | py | proof / federation | library | corpora | Rust-only key custody in prod |
| evidence_crypto_verifier | rust | py | deepseek-proof | library | corpora | not a production signer |
| federation_private_key_custody | rust | py | federation custody | library | crate tests | no Go private keys |
| transfer_jobs | rust | py | deepseek-transfer | no | frozen phase corpora | worker RPC dispatch |
| data_plane_effect_journal | rust | py | worker sqlite | qualification | local worker tests | TLS+signed ops |
| worker_checkpoint | rust | py | worker / transfer checkpoints | qualification | local | process-kill |
| config_runtime_lifecycle | go | py | deepseekd lifecycle | shadow | go tests | production mode |
| control_api | go | py | `/internal` + gateway proxy isolation | no public `/api` | gateway tests | authenticated proxy |
| policy_crud | go | py | control store domain; `POST`/`PATCH`/`DELETE /api/workspace/backup-policies[/{id}]` through the append-only operator journal, delete as a terminal tombstone | 集成通过 locally | `go/internal/policy` oracle fixture (81 cases), `backup_policy_writes_test.go`, `operator_mutation_test.go`, `TestBackupPolicyRustGatewayToGoPolicyCrud` (real gateway → real deepseekd) | Rust half not locally linked; browser observation; no production cutover |
| target_registry | go | py | control store domain | shadow | store tests | cutover |
| backup_scheduler | go | py | scheduler shadow | digest parity | shadow tests | mutation denied |
| a2a_task_lifecycle | go | py | `go/internal/a2a`, `a2a_control.rs`, versioned mTLS gRPC | native edge with explicit control configuration | 9 real process checks, race tests, 31 message + 12 SSE oracle cases, Python writer denial | qualification only; exact local Go coverage 95.003059%; full parity and production cutover remain |
| agent_dag_scheduler | go | py | internal/agent | shadow | fuzz/parity | production DAG |
| job_controller | go | py | action coordinator | qualification | go tests | cutover + signed ops |
| lease_fencing | go | py | writer + action leases | shadow/qual | go tests | live Rust lease install |
| action_journal | go | py | schema v5–v7 | shadow/qual | this slice | v30 replay; verifiers |
| wave_scheduler | go | py | resilience/wave | shadow | digest parity | cutover |
| risk_lifecycle | go | py | resilience/risk | shadow | digest parity | cutover |
| capacity_forecast | go | py | store forecast domain | shadow | store tests | cutover |
| maintenance_controller | go | py | shadow | shadow | tests | cutover |
| resilience_coordinator | go | py | coordinator qualification | no | go tests | provider settlement |
| federation_peer_registry | go | py | store peer domain | shadow | tests | Gate A |
| federation_session_lifecycle | go | py | store session | shadow | tests | Gate A |
| ingress_grant_lifecycle | go | py | store grant | shadow | tests | Gate A |
| federated_transfer_journal | go | py | store transfer | shadow | tests | Rust data path |
| dr_orchestration | go | py | shadow | shadow | tests | cutover |
| health_readiness | go | py | deepseekd `/healthz` + `/api/control/status` + `/api/config` subset | **public read subset wired on deepseekd** | `TestPublicConfigIsAGoOwnedSubset`; `docs/GO_PUBLIC_API.md` | production edge still Python; OCR/RAG/budget stay 501 |
| offline_eval_oracle | python | python | allowed | n/a | pytest/evals | must stay non-prod |
| migration_release_tooling | python | python | allowed | n/a | scripts | must stay out of images |
| browser_ui | ts | ts | frontend/ | `/` via Python today | frontend CI | serve from rust edge |

## 2. Python capability packages still on the production path

`deepseek_infra/infra/` is the production package. Native crates exist beside
several of these, but HTTP/CLI still import Python.

| Package | Production entry | Target owner | Native stand-in | Status |
| --- | --- | --- | --- | --- |
| gateway | `web/routes/chat.py`, `openai_api.py` | rust | deepseek-gateway | chat + SSE + MCP hub + A2A JSON-RPC; production HTTP still Python |
| agent_runtime | A2A routes, agent runs | go+rust | proto/agent, go/agent, go/a2a | A2A durable lifecycle over mTLS verified locally; DAG remains shadow |
| rag | `routes/rag.py`, local_rag | rust | deepseek-rag | library |
| tool_runtime | tools, OCR, documents, slides | rust | none equivalent | **unmigrated** |
| observability | traces, metrics, `/api` status | rust+go | gateway observability | partial |
| mcp | `POST /mcp`, registry, executor | rust | deepseek-mcp | codec/library |
| evaluation | evals/ | python oracle | n/a | allowed if offline |
| data | projects, reminders | rust reads/stores; project writer ownership pending | native reminder API and project read facade | reads wired; project writes refused pending explicit ownership and cleanup |
| workspace | backup/DR/federation/resilience HTTP | go+rust | store + worker + proof | Python HTTP |
| automation | `routes/automation.py` | go | none | **unmigrated** |
| browser | browser controller | rust worker | **CDP sidecar wired through the gateway tool loop** | image/CI lane for Chromium (staging 4); media/RAG snapshot writes |
| media | `routes/media.py` | rust | `GET /api/media/{media_id}/segments` read-only | **未完成** — that GET is 集成通过; create, list, item, and process remain Python |
| memory | `routes/memory.py` | go/rust | none | **unmigrated** |
| skills | `routes/skills.py` | rust/go | `skills_routes.rs` — **all 52** actions dispatched; `run` with an API key is a named refusal | **集成通过** for the registry, packs, security reviews and the overview, the offline runner, the whole run journal, dry runs, the catalog, the version family (list, migration plan, both rollbacks), the eval case store and the eval report engine. `run` with an API key is the one branch that is dispatched but still `501 NATIVE_SKILLS_ACTION_NOT_READY` |
| diagnostics | evidence assembly | python tooling | n/a | allowed as release tool |
| native_runtime | mechanical denial | both | authority.py | enforcement helpers |
| rust_core | optional sidecar clients | rust | crates | not production owner |

## 3. Public and control HTTP (from route modules)

Python registers these today in `deepseek_infra/web/`. Rust gateway lists the
public inventory but does not implement behavior.

| Surface | Current entry | Target | Native | Retire when |
| --- | --- | --- | --- | --- |
| `/v1/chat/completions`, `/v1/models` | `routes/chat.py` | rust edge | non-stream + SSE wired (tool rounds refuse) | tool-round parity + browser parity |
| `/api/chat` (JSON/NDJSON), search | `routes/chat.py` | rust edge | Native JSON for false/missing `stream`, NDJSON for streaming, shared tool rounds, request-local memory suggestions, forced-search prefetch/cache/memo/budget/citations/diagnostics and cascade draft/gate/zero-tool judge/refine (including Ollama and final-result replay) | 30 Windows real-router cases; production input `44c20f629c64` passes full fmt/strict Clippy/1376 default tests. Current `8548646e6de8` changes only the clock assertion and passes strict Clippy, complete all-feature coverage 82.001932%, 1393 tests plus one original ignored, and 1394-test inventory/LCOV. Evidence: `artifacts/native-20261009-chat-cascade-evidence.json`. Agent mode, edge inference and gateway-attempt/semantic-cache/cost/trace parity remain open; production retirement requires these branches and real browser/provider/platform acceptance. |
| `/api/title` | `routes/chat.py` | rust edge | **wired** — the oracle's request body, sanitiser, rate window and error envelopes | `tests/title_route.rs` (7 real-HTTP cases against a scripted upstream: the body the socket received, the blank-message early return, the missing-key 400, the 503→502 cap, the 13th-call 429, and the auth boundary); `title_parity_probe.py` **PASS** over 7 sections (26 sanitiser cases, 9 truncations, 6 bodies, 8 model selections, 7 responses, 7 upstream errors); `docs/NATIVE_PUBLIC_ROUTES.md` | the probe measured one real bug: `choices[0].message.content == null` returned `"None"` instead of `""` |
| `/api/taint` | `web/server.py` | rust edge | **wired** — the ported `context_taint::taint_status` block, with `ContextTaintSettings::from_env` | `tests/data_routes.rs` (2 cases: the block's fields and the oracle's `(4, 200)` segment clamp) | the block is the same one `/api/config` embeds; `/api/config` itself is still Go/Python |
| `/api/download` | `routes/downloads.py` | rust edge | **wired** — `generated_files::resolve_generated_file` + `download_descriptor`; the id rule and the per-type MIME/name mapping stay in the policy crate | `tests/download_route.rs` (6 real-HTTP cases through `create_production_app`: the bytes on the wire are the bytes on disk for all five registered types, the `inline` rule for SVG — the web layer's `1/true/yes/on` parse — a traversal attempt leaking nothing, the unknown-id 404 envelope, and the auth boundary); `generated_files` unit test pins the oracle's six MIME/name pairs | `/api/file-page-text` and `/api/file-page-search` are wired (see those rows). `/api/file-page-image` and `/api/file-page-layout` are still the proxy's 503 |
| `/api/file-source` | `routes/files.py` | rust edge | **集成通过** — `file_routes::cached_file_source` + `content_disposition_header` + `original_file_media_type`; the id rule, the project-scoped directory and the media-type ladder stay in the policy crate | `tests/file_source_route.rs` (6 real-HTTP cases through `create_production_app`, re-measured 2026-09-21); `file_routes_parity_probe.py` **PASS** over **345 cases** on 2026-09-26 (the filename/media corpus is inside that run) | not **完成切换**. `/api/file-page-image` and `/api/file-page-layout` are wired; the PNG comes from `pdftoppm`, not MuPDF's pixmap bytes. `/api/file-text` and `/api/project-files` are wired on this edge; project metadata is written only after `python_disabled` |
| `/api/file-reader`, `/api/file-chunk` | `web/server.py` | rust edge | **集成通过** — `file_routes::file_reader_window` + `file_chunk` + `reader_positive_int` (Python `int()`, so `"1.5"` is refused). Re-ran `tests/file_reader_route.rs`: 6 passed on 2026-09-26 | `file_routes_parity_probe.py` **PASS** over **345 cases**, including 56 window shapes and 42 chunk lookups | not **完成切换** |
| `/api/file-page-text` | `web/server.py` `api_file_page_text` → `files.file_page_text` | rust edge | **集成通过** — `POST /api/file-page-text` on `create_production_app`, ahead of the Go catch-all. Policy: `deepseek-policy::file_routes::file_page_text`. Read-only: success and refusal leave the cache bytes and mtimes unchanged. User-visible: `{ok, file, page:{index, pageCount, text, hasText}}`; falsy `page` is 1; a page past the raised count clamps; a page with no text is the chunk split; `"1.5"` / `"True"` / `"x"` are `400 Invalid page` and write nothing; a bad id is `400`; a missing index is `410`; a bad project id is `400` and does not read the global file; no token is `401` | `tests/file_page_text_route.rs` 7 page-text cases passed; `file_routes` unit tests passed; `file_routes_parity_probe.py` **PASS** 345 cases (130 of them `page_texts`) against unmodified `files.file_page_text`. `docs/NATIVE_PUBLIC_ROUTES.md`. Local only, HEAD `79aba745` plus this uncommitted slice | not **完成切换**. `page_texts_for_cache` / PDF rendering for `/api/file-page-image` and `/api/file-page-layout` are still Python |
| `/api/file-page-search` | `web/routes/files.py` `api_file_page_search` → `files.file_page_search` | rust edge | **集成通过** — `GET /api/file-page-search` on `create_production_app`. Casefold is Python's `str.casefold` (`ß` → `ss`), and the match index is into the folded text. A blank query is `400 Search query is required` and writes nothing. Missing token is `401` | `tests/file_page_text_route.rs` search case passed; unit test `file_page_search_is_casefolded_and_refuses_a_blank_query` passed; parity probe `page_search` is inside the **345** PASS cases against unmodified `file_page_search` | not **完成切换**. Image and layout are separate rows |
| `/api/file-page-image` | `web/routes/files.py` `api_file_page_image` → `files.file_page_image` | rust edge | **集成通过**. `GET /api/file-page-image` on `create_production_app` renders one PDF page to PNG with `pdftoppm`, writes `{id}.page-{n}-{scaleKey}.png` beside the source, and returns `image/png` plus `X-File-Page` and `X-File-Page-Count`. A second request reads that cache. A non-PDF is `415 unsupported_file`. A bad page or scale is `400 invalid_payload`. A missing token is `401`. Those refusals do not add a cache file and do not change the index bytes. Layout word boxes are a separate route | `tests/file_page_render_route.rs` 1 passed on 2026-09-26; `file_page_render_probe.py` **PASS** 3 PDFs against unmodified `render_pdf_page_png` for page number, PNG signature and pixel size within 4 pixels (`artifacts/file-page-render.json`). Local only, HEAD `79aba745` plus this uncommitted slice | not **完成切换**. The PNG encoder is `pdftoppm`, so the bytes are not MuPDF's `pixmap.tobytes("png")`. Embedded non-Helvetica fonts are not metrically matched |
| `/api/file-page-layout` | `web/routes/files.py` `api_file_page_layout` → `files.file_page_layout` | rust edge | **集成通过**. `GET /api/file-page-layout` returns the word boxes for one PDF page and does not write a cache file. For unembedded Helvetica the boxes match PyMuPDF `get_text("words")`: Adobe widths, the 1.075 / -0.299 em box, and a new block when the gap below the previous line exceeds 0.15 em. A non-PDF is `415`. A non-numeric page is `400` and writes nothing | `pdf_page::tests::helvetica_words_match_the_mupdf_boxes` passed; `file_page_render_probe.py` **PASS** compares `simple.pdf`, a PyMuPDF-drawn page and a two-page file with unmodified `render_pdf_page_layout`, including the clamped second page of a one-page file | not **完成切换**. Courier is monospaced; other embedded fonts still use the Helvetica advances |
| `/api/file-text` | `web/server.py` `api_file_text` → `files.extract_uploaded_file` | rust edge | **集成通过** for text, HTML, DOCX, PPTX, XLSX, selectable PDF text, EPUB, and OCR of images and textless PDFs. `POST /api/file-text` parses multipart, writes `.file-cache/{id}.json` and `{id}.source`, and the same process reads them back through `/api/file-source` and `/api/file-reader`. PPTX numbers slides by sorted `slideN.xml` position, including empty slides that do not appear in the text. XLSX follows the installed openpyxl path (`read_only`, `data_only`): shared strings, inline strings, numbers, bools and styled date serials. A package openpyxl cannot load, including a ZIP without `[Content_Types].xml`, is `422 Invalid xlsx file`. Selectable PDF text follows pypdf plain mode, including `[PDF page N]` labels and a newline when the baseline moves; `pageCount` includes blank pages that contribute no text. A truncated PDF is `422 Could not extract text from this PDF`. A parsed PDF with no text is `422 ocr_required` when OCR is off. EPUB chapters are lexicographic, `nav.xhtml` and `toc.xhtml` are omitted, and a non-ZIP is `422 Invalid epub file`. Empty body, empty file, NUL binary, an image with OCR off, a nav-only EPUB, and corrupt DOCX/PPTX/XLSX/PDF/EPUB match the oracle and write nothing. With OCR on, an image is cached as kind `image` and a textless PDF is cached with `[PDF 第 N 页 (OCR)]` labels. A blank page is `422 ocr_empty` and writes nothing. A missing engine is `415 ocr_unavailable`. The probe and the route tests set `OCR_FORMULA_CMD=cmd /c exit 1` because pix2tex output is not stable across processes; production still selects pix2tex when that variable is unset and the binary is on PATH. cv2 preprocessing and formula-region snippets are not ported. | `tests/file_text_route.rs` 10 passed on 2026-09-26; `file_text_parity_probe.py` **PASS** 31 cases against unmodified `extract_uploaded_file` (`artifacts/file-text-parity.json`). The probe stubs only `local_rag.index_file_payload` so it does not touch the host RAG database. `cargo clippy -p deepseek-policy --all-targets -- -D warnings` exits 0 | not **完成切换**. The sqlite file index (`index_file_payload`) is not written here, so this route does not dual-write `.local-rag`. `/api/project-files` is a separate row |
| `/api/project-files` | `web/routes/workspace.py` `api_project_files` → `projects.add_project_files` | rust edge | **集成通过** for attaching an uploaded file to an existing project. `POST /api/project-files?projectId=` is registered ahead of the Go catch-all. While Python owns `project_metadata_store` (default, `python_authoritative`, `go_authoritative`, `shadow`) the route answers `409 NATIVE_PROJECT_METADATA_WRITE_NOT_OWNED` and does not create `.projects/<id>/files` or change `project.json`. With `DEEPSEEK_RUNTIME_MODE=python_disabled`, a legal text upload writes `.projects/<id>/files/{fileId}.json` and `.source`, updates `project.json`, and `GET /api/workspace/projects/<id>` reads the document back. A missing token is `401`. An unsupported file is `415` and leaves `project.json` unchanged. A missing project is `404` and does not create a directory. The route does not call `index_file_payload`, so `.local-rag` stays untouched. Other project mutations (`create`, `rename`, `delete`, workspace child writes) remain `501` | `tests/project_files_route.rs` 3 passed on 2026-09-26 through `create_production_app`; `cargo test -p deepseek-gateway --lib the_memory_store_owner_is_the_mode_and_not_go_control` pins `may_write_native_store("project_metadata_store")` to `python_disabled` only. Local only, HEAD `79aba745` plus this uncommitted slice | not **完成切换**. Python `add_project_files` remains the writer until the process is actually started with `python_disabled`. Document ids and `createdAt` are fresh entropy, so the record is not byte-identical to a Python write of the same upload. The RAG file index is not written |
| `POST /api/workspace/projects/{project_id}/saved-items`, `PATCH/DELETE .../saved-items/{saved_id}` | `workspace.py` → `saved_items.create_saved_item` / `update_saved_item` / `delete_saved_item` | Rust edge, `.projects/{id}/saved-items.json` and project `updatedAt`. Writes only when `project_metadata_store` is writable (`DEEPSEEK_RUNTIME_MODE=python_disabled`) | **集成通过**. The collection POST no longer returns `501`. While Python owns the store, POST, PATCH, and DELETE are `409 NATIVE_PROJECT_METADATA_WRITE_NOT_OWNED` and do not create `.projects`. With `python_disabled`, a legal create returns `{"ok":true,"savedItem":...}`, mints `save_` plus 16 lowercase hex, and `GET .../saved-items` lists it. Tags keep the first spelling. An unknown purpose becomes `reference`. Empty type is `400 Unsupported saved item type` and does not rewrite. A missing project is `404 Project not found` and does not create a directory. PATCH of a missing id is `404` and does not rewrite. DELETE of a missing id is `{"ok":true,"deleted":0}` and does not rewrite. Empty body and a non-object are `400`. The loader keeps the last 1000 rows. A 413 `Too many saved items` and a 404 for an id outside that window leave the file bytes unchanged, including a hidden prefix. Deleting a visible id rewrites only that window. Other methods on the item path are `405 {"detail":"Method Not Allowed"}` with `Allow: PATCH, DELETE`. `GET` list filtering is unchanged | `tests/data_routes.rs` 6 passed on 2026-10-04 through `create_production_app`, including `project_saved_item_writes_match_python_and_refuse_without_a_store_change` compared with a live create/update/delete oracle. `production_runtime_inventory.py --write` then `pytest tests/test_production_runtime_inventory.py` passed. Scanner python-only routes 110 → 108. `workspace.py` 33 → 31. `automation.py` 2, `media.py` 6, `backup_governance.py` 62, `status.py` 1. Authority `python`. Evidence log `saved-item-routes-2.log` | not **完成切换**. Python `saved_items._write_items` still writes while Python is authoritative. Artifact create, update, and delete are the next row. Artifact download stays Python. The domain was already declared and was not flipped |
| `POST /api/workspace/projects/{project_id}/artifacts`, `PATCH/DELETE .../artifacts/{artifact_id}` | `workspace.py` → `artifacts.register_artifact` / `update_artifact` / `add_artifact_version` / `delete_artifact` | Rust edge, `.projects/{id}/artifacts.json` and project `updatedAt`. Writes only when `project_metadata_store` is writable (`DEEPSEEK_RUNTIME_MODE=python_disabled`) | **集成通过**. The collection POST no longer returns `501`. While Python owns the store, POST, PATCH, and DELETE are `409 NATIVE_PROJECT_METADATA_WRITE_NOT_OWNED` before the body is parsed and do not create `.projects`. With `python_disabled`, a legal create returns `{"ok":true,"artifact":...}`, mints `art_` plus 16 lowercase hex, and `GET .../artifacts` lists it. An empty type with `notes/kept.md` is `markdown`. Empty path is `400 Artifact path is required`. A `..` path is `400 Artifact path must not escape the workspace`. `notes/file.bin` is `400 Unsupported artifact type`. A missing project is `404 Project not found` and does not create a directory. An invalid artifact id is `400 Invalid artifact id`. PATCH of a missing id is `404` and does not rewrite, even when the path would also be illegal. A truthy `path` calls `add_artifact_version` and increments `version`. Any other PATCH calls `update_artifact` and changes `title` and `source` only. DELETE of a missing id is `{"ok":true,"deleted":0}` and does not rewrite. Empty body and a non-object are `400`. The loader keeps the last 500 rows in file order; the list sorts by `updatedAtMs`. A 413 `Too many artifacts` (`upload_too_large`, before the path check) and a 404 for an id outside that window leave the file bytes unchanged, including a hidden prefix. Deleting a visible id rewrites only that window. Other methods on the item path are `405 {"detail":"Method Not Allowed"}` with `Allow: PATCH, DELETE`. `GET` list filtering is unchanged. `GET .../download` stays Python | `tests/data_routes.rs` 7 passed on 2026-10-04 through `create_production_app`, including `project_artifact_writes_match_python_and_refuse_without_a_store_change` compared with a live register/update/add-version/delete oracle. `production_runtime_inventory.py --write` then `pytest tests/test_production_runtime_inventory.py` passed. Scanner python-only routes 108 → 106. `workspace.py` 31 → 29. `automation.py` 2, `media.py` 6, `backup_governance.py` 62, `status.py` 1. Authority `python`. Go domains `[]`. Evidence log `artifact-routes-2.log` | not **完成切换**. Python `artifacts._write_artifacts` still writes while Python is authoritative. Artifact download stays Python. The domain was already declared and was not flipped. Home is the next row |
| `GET /api/workspace/home` | `workspace.py` → `workspace_home.workspace_home` | Rust edge, read-only aggregate over the existing project, memory, skill-run, media, automation, export, and evidence paths. No directory is created | **集成通过**. Authenticated GET on `create_production_app` matches a live `workspace_home` call on the same root and `APP_VERSION` `4.8.0`. The ten modules stay `ready`. `recent.automations` is the truncated run window. `counts.automations` is the definition count. `counts.automationRuns` is `len(list_runs(limit=clamped))`. Other counts are the full collected lengths. Artifacts, saved items, and skill runs keep the string timestamp sort. A bad saved-item type is skipped and does not fail the response. Missing or invalid JSON is an empty collection. Query `""` and `"0"` are 8. `"-3"` is 1. `"100"` is 50. A non-integer is `500 {"error":"Server error","code":"internal"}` before a read. Missing auth is the nested `UNAUTHORIZED` 401. `HEAD` is empty 200. Other methods are `405` with `Allow: GET, HEAD`. The route is served while Python is authoritative and is not 501. An empty root leaves `.projects`, `.automation`, `.media`, `.memory`, `.generated`, and `docs` absent. Evidence is `{path, present, status}` for the resolved application root `docs/evidence/ga-v4.8.0.json` as a POSIX path, and the file is not created | `tests/data_routes.rs` 31 passed on 2026-10-04 through `create_production_app`, including `workspace_home_matches_python_and_leaves_missing_stores_absent` and the existing `project_` cases. `production_runtime_inventory.py --write` then `pytest tests/test_production_runtime_inventory.py` passed (1 passed in 0.69s). Scanner python-only routes 106 → 105. `workspace.py` 29 → 28. `automation.py` 2, `media.py` 6, `backup_governance.py` 62, `rag.py` 3, `edge.py` 2, `mcp.py` 1, `status.py` 1. Authority `python`. Go domains `[]`. Rust domains 12. Python domains 34. Evidence log `workspace-home.log` | not **完成切换**. The stores the aggregate reads stay Python-owned. No domain was flipped. Provenance and artifact download stay Python |
| `/api/reminders`, `/api/reminders/due` | `web/server.py` | rust edge | **wired** — read served; mutations gated on the `reminders_store` cutover | `docs/DATA_ROUTES.md`; 9 real-HTTP cases |
| `/api/memory` family | `routes/memory.py` | rust edge | **wired** — reads served; mutations gated on the `memory_store` cutover | `docs/DATA_ROUTES.md`; 10 real-HTTP cases; byte-identical parity probe |
| `/mcp`, `/api/mcp/*` | `routes/mcp.py` | rust | no | MCP corpus on edge |
| `/api/projects`, `/api/workspace/projects` reads and child lists | `routes/workspace.py` | rust edge | **wired**: legacy list/get; Workspace list/detail/conversations/saved-items/artifacts | 14 Python storage fixtures / 98 comparisons; 5 added production-router tests; 23 real Rust process checks. Project writes, upload and artifact delivery remain unfinished; `docs/PROJECTS_STORE.md` |
| `/.well-known/agent-card.json`, `/a2a` | agent_runtime | rust | **wired** — cards + tasks + native chat runner + SSE/resubscribe | `docs/A2A_HUB.md`; real HTTP native-runner test + 12 Python oracle event cases + 9 real Go/Rust process checks; Go-only task/chunk persistence; remaining peer clients, metrics, migration, full parity and production cutover |
| `/api/workspace/*` backups/DR/resilience | workspace + backup_governance | go `/api` via edge | isolation only | Go control API |
| `POST/GET /api/workspace/backup-retirements`, `GET /api/workspace/backup-retirements/{job_id}` | `backup_governance.py` → `backup_retirement.create_copy_retirement_job` / `get_copy_retirement_job` / `list_copy_retirement_jobs` | Rust edge, same sqlite file `.backup-retirements/retirements.sqlite3` | **集成通过** for the HTTP job row only. `create_production_app` returns the `requested` job (`retire_` + 16 hex, UTC `Z` seconds, default reason `api-retirement-request`, empty `simMetadata`, `bytesReclaimed` 0). Writes require `DEEPSEEK_RUNTIME_MODE=python_disabled`; otherwise `409 NATIVE_BACKUP_RETIREMENT_WRITE_NOT_OWNED` and the directory is not created. A missing database reads as `{jobs:[]}` / 404 without mkdir. An existing Python database is read-only and is not migrated. Invalid stored `sim_metadata` is `500 Server error`. Physical GC and `execute_copy_retirement_job` are not this slice | `tests/backup_retirement_routes.rs` 4 passed and 2 lib tests on 2026-10-03 through `create_production_app`. Inventory regenerated after this row and the backup-runs row: python-only routes 125, `backup_governance.py` 65, authority still `python`, go domains `[]` | not **完成切换**. The Python worker can still update the same table, so the domain stays out of `DECLARED_NATIVE_DATA_DOMAINS` and `RUST_DATA_DOMAINS`. Drain, catalog, retention, scrub, restore, and the rest of backup governance remain Python-only on the public route list |
| `GET /api/workspace/backup-runs` | `backup_governance.py` → `backup_scheduler.list_runs` | Rust edge, read-only `.backup-scheduler/scheduler.db` | **集成通过** for the list. Limit 50, `policyId` filter, blocked phases expose `nextRetryAt` and `blockedReason`. Missing database is `{runs:[]}` and the directory is not created. Existing file is not migrated and journal mode is not changed | `tests/backup_run_routes.rs` 1 passed on 2026-10-03 through `create_production_app` | not **完成切换**. The Python backup worker remains the writer of `backup_runs`. Creating or claiming a run is still Python |
| `GET /api/workspace/disaster-recovery/replication` | `backup_governance.py` → `backup_replication.list_jobs` | Rust edge, read-only `.backup-replication/*.json` | **集成通过** for the list. Limit 100, `policyId` and `backupId` filters, stored objects returned unchanged, missing directory is `{jobs:[]}` and is not created. Invalid UTF-8 is `500`. Invalid JSON is skipped. `phase` is not a filter | `tests/backup_replication_routes.rs` 2 passed on 2026-10-03 through `create_production_app` | not **完成切换**. Creating and advancing replication jobs stays on the Python worker. The directory is not a declared native domain |
| `GET /api/workspace/disaster-recovery/drills/{restore_id}` | `backup_governance.py` → `backup_recovery_drill.get_recovery_drill` | Rust edge, read-only `.restore-staging/{id}/drill-result.json` then `drill-running.json` | **集成通过** for the read. Id must be `restore_` plus an alphanumeric suffix. Missing session and missing result are the Python 404s. Bad JSON is 400. Invalid UTF-8 is 500. The directory is not created. Other methods on the one-segment pattern are forwarded to the Go proxy | `tests/backup_drill_routes.rs` 1 passed on 2026-10-03 through `create_production_app`. `POST .../drills/run` remains Python-only | not **完成切换**. `POST /drills`, schedule, and `POST /drills/run` still execute the drill on Python. The session directory is not a declared native domain |
| `GET /api/automation/templates` | `automation.py` → `registry.list_templates` | Rust edge, in-memory `BUILTIN_TEMPLATES` | **集成通过**. Body is `{"ok": true, "templates": ...}` and matches a live Python `list_templates()` call, including the six builtin ids and nested automation fields. `.automation` is not created. `POST /api/automation/templates` is 405. Creating from a template is the next row | `tests/automation_template_routes.rs` catalog case passed again on 2026-10-04 through `create_production_app` (2 tests in that file). The 2026-10-03 catalog inventory was python-only routes 122, `automation.py` 8 | not **完成切换**. The catalog does not own `.automation` |
| `POST /api/automation/templates/{template_id}` | `automation.py` → `registry.create_from_template` | Rust edge, `.automation/automations.json`. Writes only when `DEEPSEEK_RUNTIME_MODE=python_disabled` | **集成通过**. The body is parsed before the template lookup. An unknown template is `404 Automation template not found` and does not create `.automation`, including while Python owns the store. A known template while Python is authoritative is `409 NATIVE_AUTOMATION_WRITE_NOT_OWNED` and does not create or change the file, including when `overrides` would later fail validation. `projectId` uses Python's `or ""`. A JSON object `overrides` then replaces keys, so `overrides.projectId` wins. `create_automation` normalises with `touch=True` and no existing row, requires a non-empty project, returns `413 Too many automations` at 500 visible rows without rewriting, and returns `409 Automation already exists` for a duplicate id without rewriting. A file with 501 valid rows still presents 500, so create is 413 and the hidden prefix stays. A legal create returns `{"ok": true, "automation": ...}`, mints `auto_` plus 16 lowercase hex, and `GET /api/automation/{id}` returns that same body. `_touch_project` updates `updatedAt`. `.automation/history.json` is not created. Empty body, non-object, bad JSON, bad Content-Length, a length above 2000000, invalid UTF-8 500, and a missing token 401 leave the store untouched. Any other method is `405 {"detail": "Method Not Allowed"}` with `Allow: POST` | `tests/automation_template_routes.rs` 2 passed on 2026-10-04 through `create_production_app`, compared with a live `create_from_template` oracle. `tests/automation_definition_routes.rs` 2 passed again. `production_runtime_inventory.py --write` then `pytest tests/test_production_runtime_inventory.py` passed. Scanner python-only routes 112 → 111. `automation.py` 4 → 3. `backup_governance.py` 62, `workspace.py` 33, `media.py` 6, `status.py` 1. Authority `python`, go domains `[]`, python domains 34, rust domains 12 | not **完成切换**. `.automation` is not a declared native domain, and Python `_write_automations` still writes while Python is authoritative. `GET` and `POST /api/automation` share one path and stay unregistered. `POST /api/automation/{automation_id}/run` is the run row below |
| `GET /api/automation/{automation_id}/runs` | `automation.py` → `history.list_runs` | Rust edge, read-only `.automation/history.json` | **集成通过**. Body is `{"ok": true, "runs": ...}` and matches a live `list_runs` call using the route's `int(limit or 100)`. Records are normalised. Invalid records are skipped. The last 2000 accepted records are kept before the automation filter and the `startedAtMs` descending sort. Missing, empty, and `"0"` limits return 100; a negative limit returns every loaded run; above 2000 clamps to 2000; a non-integer is `500 Server error` before the id is validated. Invalid id is `400 Invalid automation id` and does not create `.automation`. A missing file is `{runs: []}`. Invalid UTF-8 is 500. `projectId` and `status` query keys are ignored. The file is not written | `tests/automation_run_routes.rs` 1 passed on 2026-10-03 through `create_production_app`. Inventory after this row: python-only routes 121, `automation.py` 7, `backup_governance.py` 63, authority `python`, go domains `[]` | not **完成切换**. `POST /api/automation/{automation_id}/run` is the next row. The collection `GET/POST /api/automation` still runs on Python. `.automation` is not a declared native domain |
| `POST /api/automation/{automation_id}/run` | `automation.py` → `runner.run_once` | Rust edge, `.automation/history.json`, `.projects/{id}/saved-items.json`, project `updatedAt`, and `.memory/memories.json`. Writes only when `DEEPSEEK_RUNTIME_MODE=python_disabled` | **集成通过** for a legal `save_item` run and for the disabled, trigger, condition, and policy decisions. A missing, empty, zero, or negative `Content-Length` is `{}`. A non-integer length such as `nope` is `500 Server error`, not `400 Invalid Content-Length`. A declared length above 2000000 is `413` before the body is trusted. `now` is parsed before lookup: invalid `now` is `400 now must be an ISO timestamp or epoch milliseconds` and does not create `.automation`. A missing automation is `404 Automation not found` and does not create `history.json`, including while Python owns the store. An existing automation while Python is authoritative is `409 NATIVE_AUTOMATION_WRITE_NOT_OWNED` before any history, saved-item, project, or memory write. With `python_disabled`, `save_item` returns `{"ok": true, "run": ...}`, appends the history row, writes the saved item, moves project `updatedAt`, and upserts one memory sentence (`source.runId` follows the latest success). Cron `34 12 4 10 *` at `2026-10-04T12:34:00+00:00` matches the oracle `startedAtMs`. `0 0 * * *` at `15:00` skips `schedule_not_due` and does not save. Disabled without `force` skips `automation_disabled` and writes that history row. `save_item` without `projectId` is HTTP 200 `status: failed` with `save_item action requires projectId`. `automations.json` is not rewritten. `GET .../runs` returns the same run. Other methods are `405` with `Allow: POST`. `traceId` is empty. Any other action that passes policy is HTTP 200 `status: failed` with `{type} is not executed by the native gateway yet` | `tests/automation_run_routes.rs` 3 passed, `tests/automation_definition_routes.rs` 2 passed, and `tests/automation_template_routes.rs` 2 passed on 2026-10-04 through `create_production_app`, compared with a live `run_once` oracle. `production_runtime_inventory.py --write` then `pytest tests/test_production_runtime_inventory.py` passed. Scanner python-only routes 111 → 110. `automation.py` 3 → 2 (`GET` and `POST /api/automation` only). `backup_governance.py` 62, `workspace.py` 33, `media.py` 6, `status.py` 1. Authority `python`, go domains `[]`, python domains 34, rust domains 12. Evidence log `automation-run-routes-4.log` | not **完成切换**. `.automation` is not a declared native domain, and Python can still write it while Python is authoritative. Traces are not stored. Non-`save_item` actions are not executed. `GET` and `POST /api/automation` stay unregistered until every POST action is real |
| `GET/PATCH/DELETE /api/automation/{automation_id}` | `automation.py` → `registry.get_automation` / `update_automation` / `delete_automation` | Rust edge, `.automation/automations.json`. Writes only when `DEEPSEEK_RUNTIME_MODE=python_disabled` | **集成通过** for GET, PATCH, and DELETE. GET matches a live `get_automation` call (`touch=False`, last 500, first id wins). PATCH matches a live `update_automation`: shallow merge, URL id forced, `touch=True`, first visible row only. DELETE matches `delete_automation`: missing id is `{"ok":true,"deleted":0}` and does not rewrite; a visible id is `deleted: 1`. A successful write persists only the visible window, so a hidden prefix disappears; patching that hidden id is 404 and does not rewrite. A non-empty `projectId` requires the project before the write. `_touch_project` then updates `updatedAt` and swallows a missing project. While Python is authoritative, a well-formed PATCH or DELETE is `409 NATIVE_AUTOMATION_WRITE_NOT_OWNED` and does not create or change the file. Empty body, non-object, bad JSON, bad Content-Length, 413 above 2000000 bytes, invalid UTF-8 500, invalid id 400, unsupported trigger 400, missing project 404, and missing token 401 leave the bytes unchanged. `HEAD` follows GET. `POST` on this path is 405. `POST .../run` is the run row | `tests/automation_definition_routes.rs` 2 passed on 2026-10-04 through `create_production_app`, compared with a live update/delete oracle. `production_runtime_inventory.py --check` passed. Scanner python-only routes stay 112 because the path was already registered. `automation.py` 4, `backup_governance.py` 62, authority `python`, go domains `[]` | not **完成切换**. `.automation` is not a declared native domain and Python `_write_automations` still writes while Python is authoritative. `GET/POST /api/automation` remain Python. `POST .../run` is the run row. Template creation is the row above |
| `GET /api/rust/status` | `status.py` → `rust_core.registry.rust_status` | Rust edge, flags and one `GET /healthz`, no store | **集成通过**. Body is `{"ok": true, "rust": {"enabled", "components"}}` and matches a live `rust_status()` call. Flags use `rust_core.config._env_bool`: empty uses the default, whitespace-only is false. A disabled gateway has `url: ""` and `healthy: false` and does not open a socket. An enabled gateway requests `GET /healthz` on the URL host and port, ignores the URL path, rejects a non-http scheme, uses no proxy, and does not follow redirects. Only HTTP 200 is healthy. A blank `DEEPSEEK_RUST_GATEWAY_URL` falls back to `http://127.0.0.1:8787`. `HEAD` has an empty body. An authenticated other method is `405 {"detail": "Method Not Allowed"}`. The query string is ignored. The data root stays empty | `tests/rust_status_routes.rs` 1 passed on 2026-10-03 through `create_production_app`, plus 2 lib tests for the blank URL and the whitespace flag. Inventory after this row: scanner python-only routes 112, `status.py` 1, `workspace.py` 33, `backup_governance.py` 62, `media.py` 6, `automation.py` 4, authority `python`, go domains `[]` | not **完成切换**. `GET /api/semantic-cache/status` stays Python because `status()` creates `.semantic-cache`. No domain was declared. The contract test did not dial port 8787 |
| `GET /api/edge/status` | `status.py` → `edge_inference.edge_inference_status` | Rust edge, `EDGE_*` settings only, no store | **集成通过**. Body is `{"ok": true, "edgeInference"}` and matches a live `edge_inference_status()` call with an empty payload. The query string is ignored. Settings coerce the provider first, so `dry_run` stays `llama_cpp` and `FAKE` is `fake`. A non-empty `EDGE_INFERENCE_PROVIDER` wins over `EDGE_PROVIDER`. A `llama_cpp` path is resolved; `mlc` and `fake` keep the stripped string. `dependencyAvailable` follows `find_spec("llama_cpp")` or `find_spec("mlc_llm")` without starting an interpreter. `loaded` stays false. Clamps match `config.py`. `HEAD` has an empty body. An authenticated other method is `405 {"detail": "Method Not Allowed"}`. The data root stays empty | `tests/edge_status_routes.rs` 1 passed on 2026-10-03 through `create_production_app`. Inventory after this row: scanner python-only routes 113, `status.py` 2, `workspace.py` 33, `backup_governance.py` 62, `media.py` 6, `automation.py` 4, authority `python`, go domains `[]` | not **完成切换**. `GET /api/semantic-cache/status` and `GET /api/rust/status` stay Python. No edge domain was declared. The route does not load a model |
| `GET /api/scheduler` | `status.py` → `scheduler.scheduler_status` and `dead_letters` | Rust edge, read-only `.scheduler/scheduler.sqlite3` when the file already exists | **集成通过**. Body is `{"ok": true, "scheduler", "deadLetters"}` and matches a live `scheduler_status` / `dead_letters` call. Admission counters are the fresh process snapshot. `rate_per_second <= 0` reports `float(capacity)`. Burst `0` uses `max_concurrency`. A missing database stays missing and has no `recent` key. An existing file is opened read-only and is not rewritten. A missing table or a non-database file sets `error` and returns `deadLetters: []`. A directory path is `unable to open database file`. `limit` uses `int` (`ValueError` → 50) then `max(1, min(int(limit or 50), 1000))`. `HEAD` has an empty body. An authenticated other method is `405 {"detail": "Method Not Allowed"}` | `tests/scheduler_routes.rs` 1 passed on 2026-10-03 through `create_production_app`. Inventory after this row: scanner python-only routes 114, `status.py` 3, `workspace.py` 33, `backup_governance.py` 62, `media.py` 6, `automation.py` 4, authority `python`, go domains `[]` | not **完成切换**. Taking a lease and writing the DLQ stay on Python. `.scheduler` is not a declared native domain |
| `GET /api/workspace/artifacts/{artifact_id}/preview` | `workspace.py` → `artifacts.preview_artifact` | Rust edge, read-only `.projects/<id>/artifacts.json` and the artifact file | **集成通过**. Body is `{"ok": true, "artifact", "previewAvailable", "content", "bytes"}` and matches a live `preview_artifact` call. An explicit `projectId` searches only that project, even without `project.json`. An empty `projectId` scans projects that already have `project.json`, newest `updatedAt` first. Missing file, bad JSON, and a directory named `artifacts.json` are `404 Artifact not found` and do not create `.projects`. Invalid UTF-8 is `500 Server error` and the bytes stay unchanged. Text previews are redacted and capped at 100000 characters. The last 500 normalised records are kept. `HEAD` has an empty body. An authenticated other method is `405 {"detail": "Method Not Allowed"}` | `tests/artifact_preview_routes.rs` 1 passed on 2026-10-03 through `create_production_app`. Inventory after this row: scanner python-only routes 115, `workspace.py` 33, `backup_governance.py` 62, `media.py` 6, `automation.py` 4, authority `python`, go domains `[]` | not **完成切换**. `GET /api/workspace/artifacts/{artifact_id}/download` stays on the Go proxy. `.projects` is not a newly declared native domain |
| `GET /api/workspace/resilience/federation` | `backup_governance.py` → `resilience_federation_readiness.build_federation_snapshot` | Rust edge, pure snapshot, no store | **集成通过**. Body matches a live `build_federation_snapshot` call with the route's fixed wires `object-set-v1`, `receipt-v4`, `commit-v4`, `fastcdc-v3`, empty failure domains, null headroom, `costClass=unknown`, and `readiness=UNKNOWN`. Missing or empty `fleetId` is `local`. A value that trims to empty is `500 Server error`. `snapshotDigest` matches the oracle `_snapshot_digest`. `generatedAt` is UTC second precision with `Z`. No directory is created. `HEAD` has an empty body. An authenticated other method is `405 {"detail": "Method Not Allowed"}` | `tests/resilience_federation_routes.rs` 1 passed on 2026-10-03 through `create_production_app`. Inventory after this row: scanner python-only routes 116, `backup_governance.py` 62, `media.py` 6, `automation.py` 4, authority `python`, go domains `[]` | not **完成切换**. The other resilience routes, including the journal, stay Python. No resilience domain was flipped |
| `GET /api/media/{media_id}/segments` | `media.py` → `library.get_media` then `library.list_segments` | Rust edge, read-only `.media/library.json` and `.media/segments/{id}.json` | **集成通过**. Body is `{"ok": true, "segments": ...}` and matches a live `get_media` + `list_segments` call. Invalid media records are skipped and the first accepted id wins. A missing library, bad JSON, and a directory named `library.json` are `404 Media not found` and do not create `.media`. A missing segments file is `[]`. Invalid segment records are skipped. `int()` failures on `index` or `page` are `500 Server error`. Invalid id is `400 Invalid media id` before the read. Invalid UTF-8 is 500. `HEAD` is the same status with an empty body. An authenticated other method is `405 {"detail": "Method Not Allowed"}`. Files are not written | `tests/media_segment_routes.rs` 1 passed on 2026-10-03 through `create_production_app`. Inventory after this row: scanner python-only routes 117, `media.py` 6, `automation.py` 4, `backup_governance.py` 63, authority `python`, go domains `[]` | not **完成切换**. `GET/POST /api/media`, `GET/PATCH/DELETE /api/media/{media_id}`, and `POST .../process` remain Python. `.media` is not a declared native domain. Unauthenticated requests are still the gateway's nested 401 |
| `/api/media`, `/api/memory`, `/api/skills` | media/memory/skills | rust/go | `GET /api/media/{media_id}/segments` is the row above. The other media methods are still Python | native impl |
| `/api/skills`, `/api/skills/{skillId}/run` | `web/routes/skills.py` | rust edge | **集成通过** for all 52 `action == …` branches, all on `create_production_app` behind the same auth as the rest of `/api` and ahead of the Go catch-all. Registry reads and validation; `create`/`import`/`update`/`enable`/`disable`/`delete`; the pack family; the security reviews **and `security_summary`**; trust changes; the offline runner; `dry_run`; all seven `catalog_*`; the run journal; the version family — `list_versions`, `list_pack_versions`, `migration_plan` as reads, `rollback_skill` and `rollback_pack` as writes — and the eval case store — `list_eval_cases` as a read, `create_eval_case` / `delete_eval_case` as writes. Every mutation **and** `run` is gated on `may_write_native_store("skills_store")` → `409 NATIVE_SKILLS_WRITE_NOT_OWNED` before any work unless the deployment is `DEEPSEEK_RUNTIME_MODE=python_disabled`. The catalog adds a **second** gate because it writes a second store: `catalog_install` (without `dryRun`/`preview`) and `catalog_uninstall` change a project's Skill binding in `project.json` → `409 NATIVE_PROJECT_METADATA_WRITE_NOT_OWNED`. The reads — `dry_run`, the journal reads, the catalog reads, the version listings, `security_summary`, `list_eval_cases` and a `dryRun` install — write nothing, and answer without the gate. An action with no native branch is `501 NATIVE_SKILLS_ACTION_NOT_READY` **by name**; an action nobody serves keeps the oracle's own `400 Unsupported Skill action`. All five refusals are one **dependency**, not five missing ports: the oracle's `_score_diff` → `eval_aware_upgrade_gate` → `skills.eval.build_skill_eval_report`. That engine's **scoring, aggregation and comparison** half — everything after `case_results` — is ported and compared (`skills::eval`, 573 probe cases); what is missing is `_run_case`, whose execution half needs media **ingestion**, `permissions.evaluate_skill_tool` and Python's `re`, each of which the port refuses by name rather than approximating | `tests/skills_routes.rs` — **6 passed** through `create_production_app`, run sequentially, at the default thread count, and once per test in isolation: the auth boundary, registry reads and validation, the `409` refusal before cutover, the write path after it, the offline run's journal record and its `list_runs`/`get_run` reads, `dry_run` leaving the journal bytes unchanged **and carrying the oracle's payload contract** (a `{"skillId": …}`-only payload is the oracle's `400 "Skill config missing required fields: …"`; a config payload is `200` with `dryRun: true`), the catalog's five reads, both of its refusals and its refresh write under `python_disabled`, the run journal's three writers refusing while its four readers answer and then redact/cleanup/delete over two real runs, and the security overview with the version family — its scope default, a built-in's `403`, the route's `version is required`, a custom Skill's revision count before and after a rollback, and the eval case store — its golden-first listing, both refusals, the bare create form, both required ids and the empty-file byte. The by-name `501` assertion is checked against the exported `ACTION_NOT_MIGRATED` first, so implementing the action it pins fails there with the reason instead of silently weakening the test. `skills_parity_probe.py` **PASS** over **523 cases** against the unmodified oracle — the runner family, the whole catalog manifest, eleven search filter shapes, previews, installs, uninstalls, the run-analytics family, the security overview, the version family over two fixture revisions, and the eval case store — plus a **byte comparison of the two `catalog.json` files** the refresh writes. The 52-of-52 split is measured against the 52 branches in `skills.py` with no overlap and nothing unaccounted for. Local only, HEAD `79aba745` plus this uncommitted slice | not **完成切换**. `.skills` and `project.json` stay Python's until the process is started with `python_disabled`; `catalog_refresh` and `analytics._write_runs` joining `registry.skill_store_scope()` is what keeps that handover symmetrical, and `tests/test_skill_registry_failure_paths_332.py` pins both directions. The eval engine, the online `run` and the rest of the file family are unported |
| `/api/automation` collection | `automation.py` list and action dispatcher | still Python. `GET` and `POST` share one path | **未实现** on the native edge. POST dispatches `create`, `run`, `rerun`, `simulate`, and `run_due`. Do not register one method. Item GET/PATCH/DELETE, template create, template list, run history, and `POST .../run` are the rows above | scanner still lists both collection methods. `automation.py` 2 after the run row | not **完成切换**. Registering list or create alone would turn the other POST actions into 405 |
| `/api/rag/*`, `/api/file-*` | rag/files | rust | library | edge RAG |
| `/federation/v1/*` | `web/federation_app.py` | rust data + go control | crates | signed Federation Gate A |
| `/healthz`, `/metrics` | server + gateway | rust edge | registered | edge is public listener |
| traces | `observability/trace_api.py` | rust/go | partial | native export |

## 4. Launchers, images, platforms

| Entry | Current runtime | Target | Python in default path | Evidence needed |
| --- | --- | --- | --- | --- |
| `launch.py` default `--app` | Python desktop WebView | native host + rust edge | yes | no-Python desktop run |
| `launch.py --server` | `deepseek_infra.app` | rust edge | yes | no-Python server |
| `launch.py --gui` | Tk launcher | native GUI | yes | native launcher |
| `launch.py --mobile` | Python mobile launcher | platform UI | yes | Android/desktop evidence |
| `docker-compose.yml` | `deepseek-infra:4.0.3` Python | native compose | yes | default must change after gates |
| `docker-compose.native.yml` | edge/deepseekd/worker images | 5.0 topology | no Python service entry | runtime workload, not static YAML |
| `docker-compose.stateless-mcp.yml` | TS + Redis | rust MCP | TS server | migrate server, keep Redis if needed |
| Android `android/` | Chaquopy removed; Java WebView + packaged Rust/Go; file chooser and ML Kit retained | Rust business/data; Go control shadow in measured APK; platform glue Java | No Python package, dex bridge or child process in measured nonzero workload | 集成通过: three app-UID tests and 26 APK/UI/recovery checks. Whole OCR/upload flow, ARM64 execution, full workloads and existing-data upgrade pending |
| PyInstaller `scripts/build_exe.py` | Python exe | native installer | yes | no python3.dll |

## 5. Go control plane (qualification, not production)

| Module | Role | Schema / status | Tests | Remaining |
| --- | --- | --- | --- | --- |
| `internal/store` | isolated SQLite, unique writer | CurrentSchema **v13** in this worktree; append-only import/handback provenance and durable source binding for first signed promotion; old promoted imports refuse upgrade | store tests, `inventory_import_schema_test.go`, `inventory_provenance_test.go`, `inventory_handback_test.go`, `inventory_handback_fault_test.go` | cross-store atomicity, directory freeze, v30 oracle replay, exact-head CI |
| production apply (control mutation) | `control-mutation-request-v2` + `Control.ApplyMutation`, schema v9 journal admits `APPLIED`; **Python/Go/Rust verification parity** (34 frozen cases) | **集成通过 locally** at `POST /internal/mutation/apply` with deployment-pinned signer | `mutation_apply_route_test.go` (HTTP success/refusals), `mutation_request_v2_test.go` and `operation_test.go` (cross-domain replay refusal), `frozen_mutation_request_v32.rs` (Rust), `test_native_runtime_mutation_request_v2.py` (oracle) | exact-head CI, per-domain promotion evidence and production cutover |
| admission v5 | claim/lease/resources | implemented | local historically | policy identity |
| reconciliation v6 | RECONCILING takeover | implemented | local historically | coordinator wiring |
| verification v7 | VERIFYING / ASSESSING_EFFECT | this tree | this session | outcome/risk verifiers |
| authority v8 + signed promotion v10 | checkpoint head/journal + append-only cutover authorization and signed artifact journal | **集成通过 locally**, default-off; claim, head and transition are loopback-bearer protected | `authority_claim_route_test.go` (claim → signed cutover → signed apply), `internal_api_test.go` (started process), `promotion_test.go` (legal success, invalid signature/domain/expiry, exact replay, retained history, isolated restart/fencing), store cutover tests | independent externally authorized promotion, provider and exact-head evidence |
| `internal/action` | leased execute + recover | VERIFYING on APPLIED | this session | signed ops |
| production authority (worker execution plane) | durable `action`-domain cutover record; `WithAuthoritative(true)` is a claim, not authority | **durable gate implemented; refused before any write while unpromoted** | `production_authority_test.go` (promoted success + four refusals + durable read), `cutover_authority_read_test.go` | provider-backed kill/takeover evidence; signed ops |
| `internal/worker` | gRPC client + TLS dial | this tree | this session | CI TLS + signed ops |
| `internal/shadow` | decision digest and qualification persistence | implemented locally; `PutShadow` refuses promoted domains in the write transaction | Go shadow tests, including promoted action refusal | production cutover evidence |
| `cmd/deepseekd` | lifecycle, shadow HTTP | shadow | process tests | production auth |
| internal control API | nine `/internal/*` handlers | **集成通过 locally** for claim → signed cutover → apply; bearer + loopback required, anonymous deployment serves no control plane | `internal_auth_test.go`, `authority_claim_route_test.go`, `mutation_apply_route_test.go`, `internal_api_test.go` | export/import, provider and release evidence |
| cutover | checkpoint tip plus deployment-pinned Ed25519 signature on one domain/transition; no key or unsigned document refuses | **集成通过 locally**, v10 persists exact artifact bytes in the promotion transaction; exact signed replay survives restart | `promotion_test.go`, `cutover_authorization_test.go`, `authority_claim_route_test.go`, `internal_api_test.go`; full `go test ./... -count=1` | independent externally signed artifact production use, Python→Go data transfer/rollback and exact-head CI |
| Python→Go control inventory transfer | Python `backup_control_authority.py` can export a secretless checkpoint; policy/target state still lives in Python-owned stores | source policy/target export and table-level fence, direct Go read-only source attestation, offline Go import into a fresh dual-evaluate domain; v11 journals digests, boot epoch and attestation with imported records and preserves source CAS revision; v13 stores exact manifest bytes and source/projection locations, and first signed promotion reattests both before Go commit. Upgraded unpromoted v11/v12 imports without a live binding cannot promote and can be handed back; older already promoted imports refuse upgrade without invented proof. **Even an empty** policy/target domain needs a Python-created fenced source, attested import and signed manifest/source digests for first promotion. Later signed authoritative states retain that source binding after legitimate Go writes. The fence also freezes the linked control state the transfer binds (see the linked-fence row below). **集成通过 locally** on isolated copies; actual ownership transfer **未实现** | `tests/test_native_control_handoff.py` (23 cases, including a fresh Python interpreter denied by the source fence and legacy projection checks); `go/internal/store/inventory_import_test.go`, `inventory_source_test.go`, `inventory_provenance_test.go`, `inventory_import_schema_test.go` (real nonempty and empty Python-created SQLite, projection drift/recovery, restart, old-store migration and rollback, legal signed promotion, Go write and refusals), `go/internal/api/authority_claim_route_test.go` and `mutation_apply_route_test.go` (HTTP success on attested empty transfer), `go/cmd/control-inventory-import/main_test.go` (restart) | nonzero policy `topology_generation` refused; external directory can race final check, cross-store atomicity, existing shadow-history replacement, native policy/target business/API parity and release evidence |
| public backup-policy list + next-run projection | Python `backup_governance.api_backup_policies_list` reads `backup_policies.list_policies`, which adopts legacy `.backup-policies` files, then `backup_scheduler.next_run_for_policy`; the React client displays `nextRuns` | Go `GET /api/workspace/backup-policies` uses a transactionally checked `policy` cutover, validates current records and event histories, and returns the existing `{policies,nextRuns}` shape. Go cron handles five fields, IANA zones, DST gap/fold, misfire and deterministic jitter. The Rust production edge checks the original Host/token before proxying; Go separately checks direct callers. **集成通过 locally on Go HTTP, Rust→mock edge and built Rust gateway→deepseekd executables over TCP after an isolated Go-store restart; no default cutover** | `go/internal/api/backup_policies_test.go` (auth, shadow denial, real nonempty fenced import and signed Go write), `go/internal/store/authoritative_list_test.go` (ordered records, orphan/corrupt data refusal), `go/internal/scheduler/backup_cron_test.go` and checked-in Python oracle (11 cases), `rust/crates/deepseek-gateway/tests/backup_policy_auth.rs` (original Host/auth refusal + mock-Go legal response); `go/internal/api/backup_policy_process_integration_test.go` (`native_integration`: signed Go mutation, built deepseekd restart and Rust gateway over TCP, real Go public handler/SQLite, nonempty result and Host/auth refusals) | **Read slice + policy CRUD.** The projection directory is bound in the export manifest, checked by the Go attester and reattested at first promotion; it is not mechanically frozen. Create, update and delete are now served through the same operator-journal channel and driven across real processes (`TestBackupPolicyRustGatewayToGoPolicyCrud`): an update merges only the oracle's 18 patch fields and preserves `createdAt`, a delete tombstones the record and both write verbs then answer the oracle's `404 Backup policy not found`. The edge now checks the original `Host` on the **item** paths too, because the Go-side check cannot see it — the proxy rewrites `Host` to the Go listener. Remaining: `run`/`continuity`, scheduler claims, exact Python error/response parity, installer and browser/device qualification, full native backup path and exact-head CI |
| Python→Go control inventory handback (reverse transfer) | Python `backup_control` writes are fenced by the exporter's triggers; an abandoned transfer must return ownership without hand-editing SQLite | Go `cmd/control-inventory-handback` refuses a promoted, de-promoted, Go-mutated, wrong-transfer or unjournaled domain, removes its imported records/events and provenance row atomically with the v12 handback journal, and emits canonical `control-inventory-handback-v1`; Python `--rollback` verifies those exact bytes, journals an append-only revocation, lifts the fence and republishes the writer. Source rows must be unchanged since fencing. **集成通过 locally** | `go/internal/store/inventory_handback_test.go`, `inventory_handback_fault_test.go`, `inventory_handback_fixture_test.go` (policy **and** target documents), `cmd/control-inventory-handback/main_test.go`; `tests/test_native_control_handback.py` (8 cases against the real Go documents, cross-process restart denial, two-step revocation of the linked fence and re-fencing) | two SQLite stores are not one atomic transaction; existing Go shadow history and the Python state outside the fenced set are still not transferable; no production handback and no exact-head CI |
| Python→Go linked control fence | Python `backup_control_authority` writes the authority tip, its journals, the boot epoch and the linked lifecycle/receipt rows the transfer proof binds; after an export none of them may move in Python. | Python keeps sole authority for its own store; the fence is written by the exporter and verified by the Go source attester, so no runtime is authoritative for both sides. | `control_authority_head`, `control_authority_outbox`, `control_authority_mutations` and `control_boot_state` are frozen by any held fence; `lifecycle_intents` and `target_receipt_mutations` only for rows naming a fenced domain; the linked objects are released only when the last fence is lifted. | `scripts/native_control_handoff.py` `_LINKED_FENCE_TABLES`/`linked_fence_objects()`; `go/internal/store/inventory_source.go` `linkedFenceTables`/`linkedFenceObjects()` requires the same 18 objects byte for byte. | Refreshed Python fixtures (source DB SHA-256 `f11de32e6465c2e3c16b5c9f43a70e8f28da4b74916bfdce393f4bf5e5899a32`, 266240 bytes, 18 linked triggers) are the cross-language contract; `tests/test_native_control_handoff.py`, `tests/test_native_control_handback.py`, and Go `TestLinkedControlStateIsMechanicallyFenced` plus the adapted tamper cases. Windows local; Linux CI pending. | The checkpoint *documents* live in authority anchor files outside the fenced SQLite database, so they cannot be fenced there; the Python control state outside the bound set (target objects, QoS, maintenance, retention) remains Python's and is explicitly not transferred. **集成通过 locally**. |

### Browser-facing backup policy dependencies (2026-09-30 local qualification)

| Capability | Original entry and observable behavior | Target / authority | State and dependency | Implementation and compatibility case | Platform and verification | Evidence and remaining gap |
| --- | --- | --- | --- | --- | --- | --- |
| Automatic backup policy read | React `AutomaticBackupsTab` calls policy, target and mirror lists together; Python `backup_governance.api_backup_policies_list` supplies policies and next runs | Go policy control state, Rust public listener; browser TypeScript presents it | **集成通过 locally for read only**; depends on signed policy cutover, Go store and Rust gateway | Frontend settles the three reads independently, displays a nonempty Go policy and next run, and preserves errors for unavailable dependencies. `frontend/src/features/backup-restore/AutomaticBackupsTab.test.tsx`, `frontend/src/api/httpClient.test.ts`, `go/internal/api/backup_policy_process_integration_test.go` | Windows browser against separate built Rust/Go executables and isolated SQLite; `npm run check --prefix frontend`, `go test -tags native_integration ./internal/api -run '^TestBackupPolicyRustGatewayToGoProcess$' -count=1 -v` | Browser displayed `p-process-boundary` and its next run; mirror remains 501; the subsequent target-health slice now reads native targets and were explicitly marked unavailable. No CRUD, run, scheduler, installer, Android, provider, zero-Python or release qualification. Browser observation used loopback auth-disabled test mode; the normal process test proves Host/token refusals. |
| Backup target list and health | Python `backup_governance.api_backup_targets_list` returns `backup_targets.list_targets()` plus the actual `backup_scheduler.target_health()` history; React displays target status | Go registry and transferred health snapshot, Rust public listener; each source table stays fenced in Python and only Go writes its imported tables | **Integration passed locally for GET and isolated-copy transfer**, with signed target cutover, v14 provenance and real attested empty or nonempty health; production cutover remains incomplete | v2 export preserves v1 corpus, fences the scheduler health table, validates exact SQLite schema/value types and digests, reattests at import/first promotion and supports atomic Go handback plus interrupted Python revocation recovery. `target_health*.go`, `backup_targets.go`, Python handoff/oracle and CLI tests | Windows; pinned Rust/Go processes over TCP and actual browser. `go test -tags native_integration ./internal/api -run ^TestBackupTargetRustGatewayToGoProcess$ -count=1 -v`; `artifacts/native-target-health-browser-detail-v14.jpg` | Browser displayed imported target `t-1` with `blocked`; real process retained 2 health rows including historical null detail. Restart reads only Go state. Provider probe/refresh, CRUD, native scheduler, mirror generations, desktop/Android packages, zero-Python measurements and exact-head CI remain open. Three databases plus projection are not one atomic source; legacy processes must remain stopped during transfer. |
| Backup policy create and update (write channel) | Python `backup_governance.api_backup_policies_{create,patch}` → `backup_policies.create_policy`/`update_policy` → `backup_control` SQLite, plus the browser's toggle and delete buttons | Go control plane: `internal/policy` semantics, the operator mutation channel, and the public `POST`/`PATCH` routes on the Go `/api` surface | **集成通过 locally for create and update**; **delete is refused** (501 by name) until a terminal tombstone state exists, so the flow is not complete | Schema v15 adds the append-only `control_operator_mutations` journal beside the signed `control_operations` one (a separate table, because `result_status` means "signed"); `ApplyOperatorMutation` requires the deployment capability plus a durably Go-authoritative domain and stamps the journal with actor, `actionId`, the live `executionEpoch`, cutover revision/fence and writer fence in one transaction with the record and its event. The routes apply the oracle's 18-field merge list, lazy authoritative target-binding resolution, the 64 000-byte body limit and the oracle's refusal messages; the policy state table allows a disabled create and a rewrite in place. Contract: `release/native_runtime_go_control_store_v1.json` (`operator_mutation`, `policy_write_routes`), asserted by `tests/test_native_runtime_go_control_store.py`. Cases: `go/internal/store/operator_mutation_test.go`, `go/internal/api/backup_policy_writes_test.go` (+ the unit file) | Windows; `go test ./internal/store ./internal/api ./internal/policy`, full `go test ./...`, and the unchanged 95.0% floor at **95.037888% (7776/8182)** | A legal create and update are stored, journalled and readable through the same public plane; refusals cover a foreign Host, a missing token, a non-authoritative store, an unverifiable target binding, an oversized or non-object body, every normalisation refusal including the uncaught `ValueError` as a 500, and an id collision as 409. Gaps: delete needs a tombstone; no browser observation yet; no scheduler/run/continuity; the create revision must be 1 in this store (the oracle would store a later one — recorded as a narrowing). |
| Backup policy write semantics (`normalize_policy`) | Python `backup_policies.normalize_policy` turns a client payload into the stored document and raises every write refusal; `create_policy`/`update_policy`/`delete_policy` then commit it | Go (`internal/policy`), the control plane that owns `policy_crud`; the route that serves it is the write-channel row above | **单测通过 locally** — semantics ported and pinned; the routes that consume it are the row above | The port reproduces the validation order, strict `_require_int`, `str(value or "")`, `re.fullmatch`, `min(4, cpu_count)`, the `policyRevision` coercion, the oracle's uncaught `ValueError`s (kept as 500s), the cron `Invalid cron expression:` wrapper and `loadTimezone`'s refusal of `""`/`Local`. Contract: `scripts/generate_policy_normalization_fixture.py` → `go/internal/policy/testdata/policy_normalization_v1.json` (**81 cases**, SHA-256 `1C76AD3A7002E6C07305E681D5714CEB678093D566071E86D2F809FBBF6BA16C`, `--check` stable). Cases: `go/internal/policy/normalize_test.go` (fixture, delivery order, sub-validator propagation), `semantics_test.go` (Python value semantics) | Windows; `go test ./internal/policy`; fixture regenerated and re-checked | Two real divergences found and fixed by the fixture: Python's `a or b` keeps a falsy last operand (a zero cost objective), and `parse_cron` wraps a `ValueError` while the `int()` sites do not. The operator channel that stores these documents now exists (schema v15) and serves create/update; delete still needs a tombstone, and no browser observation has been made. |
| Backup mirror list, status and upload | Python `workspace.api_workspace_backup_mirrors` / `api_workspace_backup_mirror_get` / `api_workspace_backup_mirror_put` read and seal immutable generations plus `HEAD.json` under `.backup-mirror/`; React lists the latest acknowledged mirror and the browser uploads the sealed replica | Rust owns the store (`frontend_mirror_store`, data, python -> rust at 4.9.4, `rust_data`); the recipient sets stay Go policy control state and arrive over the authenticated loopback plane | **集成通过 locally** for all three routes, with a mechanical Python writer denial and a two-way byte-level oracle parity; no production cutover, and no browser observation of the native route yet | `deepseek_policy::backup_mirror` reproduces generation directories, the `HEAD.json` CAS, epoch-index bookkeeping, idempotent replay, `mirror-stale-epoch`/`-sequence`/`-head-conflict`, variant selection and `mirror-generation-corrupt`; sealing links `backup_crypto` rather than copying it. Routes are mounted only when `may_write_native_store` holds, so Python is never shadowed. `go/internal/api/backup_policy_recipients.go` derives the union over all policies and one group per enabled policy (no `encryption` fallback, empty group preserved). Cases: `crates/deepseek-gateway/tests/backup_mirror_routes.rs`, `crates/deepseek-policy/src/backup_mirror.rs`, `tests/test_native_runtime_mechanical_denial.py`, `tasks/native-runtime/backup_mirror_parity_probe.py` | Windows; pinned Rust 1.85 GNU tests, `go test ./internal/api/`, and `python tasks/native-runtime/backup_mirror_parity_probe.py --rust-example rust/target/debug/examples/backup_mirror_parity_probe.exe` | Parity probe: 8/8 checks, `metadata.json` and `HEAD.json` byte-identical to the oracle after masking the random generation id, clock and ciphertext hashes; the Rust-written ciphertext decrypts to the exact envelope with the recipient identity; each side reads the other's directory identically. Gaps: the generation transfer has no source fence or handback document yet (Rust reads the same directory Python wrote, so a cutover must stop the Python service), provider/restore qualification, a browser observation of the native route, and exact-head CI remain open. |
| Current signed cutover binding | Go `GetCutover` and public authoritative reads formerly accepted a promoted state after its artifact row was removed | Go control store | **单测通过 locally**; all current authoritative rows require matching authorization and promotion artifact digest | `go/internal/store/promotion_schema.go` checks current cutover revision/epoch/fence against journal rows and artifact SHA-256; deletion/digest-tamper regression tests | Go store tests and 95% statement gate; Linux race and exact-head CI pending | Fails closed on missing/altered artifact rows; does not replace signature verification at admission or prove external DB administrator tamper resistance. |

Backup-policy list slice detail (2026-09-29):
`tests/test_native_control_handoff.py` now has 21/21 local cases after adding
projection preflight and directory binding (the earlier 15-case count in the
inventory row describes the prior checkpoint). The reconcile check precedes
installation of a source SQLite fence, and the same pass binds the projection
directory's exact state into the export manifest so the Go attester can
re-derive it.
The original user entry is
`GET /api/workspace/backup-policies` in `backup_governance.py`; the React
`AutomaticBackupsTab` displays every policy and `nextRuns[policyId]`. Go is the
target and only writer of `go-control/policies`; this **GET has no side effect**.
The Rust edge forwards `/api/*` to Go when configured, but a real Rust→Go
process success for this route has not yet been run. It depends on the signed
and attested policy-domain import/promotion, the public token and IANA timezone
data. Implementation: `go/internal/store/authoritative_list.go`,
`go/internal/api/backup_policies.go`, `go/internal/scheduler/backup_cron.go`.
Compatibility: 11 checked-in Python-generated next-run cases, including the
spring DST gap and autumn first fold; Go HTTP tests use both the **nonempty**
Python-fenced policy source and an attested empty source followed by a signed
Go mutation. Auth, shadow, orphan/corrupt row and schema-loss refusals are
tested. Local Windows commands: `go test ./internal/api ./internal/scheduler
./internal/store -run 'TestBackup|TestAuthoritativeList' -count=1`,
`python -m scripts.generate_backup_next_run_fixture --output
go/internal/scheduler/testdata/backup_next_run_python_v1.json --check`, and the
full Go 95% coverage gate. Browser, desktop, Android, Linux race and exact-head
CI have no evidence for this slice. The Python exporter refuses unadopted or
malformed legacy `.backup-policies` and `.backup-targets` projections against
source rows (a nonstandard path is refused without an explicit absolute
projection directory), then binds that
directory's exact state as `legacyProjection` — the file count plus a canonical
digest over each file's name, size and SHA-256. The Go source attester re-derives
that digest from the directory (inferred from the standard `.backup-control`
layout, or named through `--projection-dir`) and fails closed when the directory
appeared, vanished or changed, so the check is now bound end to end. The
scanner includes hidden `*.json` names and rejects `.json` directories, matching
the Python list routes. It also parses each projection and checks its ID against
the fenced SQLite rows, so a resealed manifest with an unadopted, mismatched,
duplicate-key or malformed projection is refused; focused source tests cover
the rejection and a legal reconciled projection.
The directory is **rechecked, not frozen**: the SQLite fence cannot reach it, so the
Python service must stay stopped.
Public CRUD/run/continuity and the active scheduler
are still Python-owned. State: **集成通过 locally for Go HTTP read only**;
**完成切换/完成验收未达到**.

Control-authority slice audit (current checkout): original production entry is
Python's `deepseek_infra/infra/workspace/backup_control_authority.py` checkpoint
export and Python-owned policy/target state. The observable native behavior is
an authenticated local claim of the live head, legal shadow → dual-evaluate →
Go-authoritative transition, signed `policy` apply, persisted snapshot, exact
replay and cross-domain replay refusal. Go uniquely owns `go-control/` tables;
Rust worker parity verifies the frozen v32 request without writing those
tables. Dependencies are the v8/v9 migrations, deployment bearer and signer,
and a valid `control-authority-v1` checkpoint. Implementation is in
`go/internal/api/{shadow,auth}.go` and `go/internal/store/{authority_state,
cutover,operation}.go`. Compatibility checks are v17/v32 oracle and Rust
worker replays; local verification is Go tests, 95.0% coverage gate, the
started-runtime HTTP test, and the contract checker. Platform coverage is
Windows local only; Linux exact-head CI, desktop/Android production callers,
independent external promotion use, export/import and provider recovery remain
unverified. Status: **集成通过 locally**, with no ownership cutover.

Signed promotion slice audit (this worktree):

| Original entry / observable behavior | Target and sole state/effect owner | Dependencies | Native implementation | Compatibility and platform | Local command and evidence | Remaining gap / status |
| --- | --- | --- | --- | --- | --- | --- |
| Python `backup_control_authority.py` exports a checkpoint; the Go `POST /internal/cutover/transition` changes one domain, its epoch and writer. A legal signed `policy` request succeeds and is visible in the cutover record; unsigned, wrong-domain, expired and bad-signature requests leave it unchanged. | Go alone writes `go-control/control.sqlite3` cutover, authorization and promotion artifact tables. Python remains current production owner. | Installed live `control-authority-v1` tip, writer lease, revision/epoch/fence CAS, loopback bearer, configured `DEEPSEEKD_PROMOTION_SIGNER_KEY`, Fleet/environment. | `go/internal/store/promotion.go`, `promotion_schema.go` (v10 append-only artifact), `cutover.go`; `go/internal/config/config.go` and `lifecycle.go` pin trust material. | Existing v17 authority and v32 mutation corpora unchanged. `promotion_test.go` validates the v1 signature domain and v9 unsigned-history refusal; `authority_claim_route_test.go` exercises the HTTP chain with an attested Python source. Windows local; Linux CI pending. | Historical local `go test ./... -count=1` PASS, `go vet ./...` PASS, Python catalog/contract checks PASS; current slice gates are in continuation. | Independent signing/review ceremony, cross-store atomicity, provider-backed recovery, production cutover and exact-head CI remain. **集成通过**, not 完成切换. |
| Python `backup_control.create_policy`/`mutate_policy`/`delete_policy` and target writes persist full user records in `.backup-control/control.sqlite3`; a transfer must preserve nonempty revisions, prove empty domains and refuse later source writes. | Python retains sole authority for the source database until an independently approved cutover; Go writes only `go-control/control.sqlite3`. | Stopped Python service, exact policy/target columns in schema v8, live checkpoint head with exact projection and generation maps, active recovery state, settled authority/outbox/lifecycle effects, secretless payloads; Go live writer lease, installed matching checkpoint, `dual_evaluate`, fresh domain. | `scripts/native_control_handoff.py` reads/fences one source SQLite transaction, including bound linked control tables; `go/internal/store/inventory_source.go` checks the source and 18 trigger definitions read-only; `inventory_import.go` checks manifest/checkpoint, preserves source CAS and atomically writes records/events plus v11 provenance; `cutover.go` requires the attested digests and unchanged shadow event set even when the source is empty; `go/cmd/control-inventory-import` requires explicit source DB and manifest paths. | Windows isolated Python and Go SQLite copies; full Python-created nonempty and empty source fixtures plus manifests are consumed by Go tests. No Android, desktop, provider or production source touched. | `pytest tests/test_native_control_handoff.py -q -p no:cacheprovider --no-cov` 23 PASS, including a fresh Python interpreter denied by the source fence; focused Go source/import/command/provenance tests PASS; full gates tracked in continuation. | Cross-store atomicity, existing shadow history, complete business/API parity and exact-head CI remain. Source→fresh-Go import **集成通过 locally**; ownership cutover **未实现**. |
| Python `backup_control` writes are fenced by the exporter's SQLite triggers; a transfer that is abandoned before any authoritative use must return ownership without hand-editing SQLite or restoring a pre-fence backup. | Go writes only its own store: it removes the imported records, their events and the import provenance row it wrote, and appends the immutable v12 `control_inventory_handbacks` row. Python writes only its own store: it appends the `native_control_handoff_revocations` row, drops the fence row and its guard triggers, and republishes the writer. Neither runtime writes the other's tables. | `dual_evaluate` cutover, no promotion artifact or cutover authorization for the domain, unchanged imported row/event counts and writer/time, exact transfer ID, live Go writer lease; Python side: Go-emitted canonical bytes bound to the fenced manifest, source, authority tip and transfer, and unchanged source rows. | `go/internal/store/inventory_handback.go`, `inventory_handback_schema.go` (v12), `go/cmd/control-inventory-handback`; `scripts/native_control_handoff.py --rollback` (`revoke_handoff`). | `inventory_handback_test.go` (legal handback, promoted/mutated/de-promoted/wrong-transfer/unjournaled refusals, restart, retention, v11→v12 migration), `inventory_handback_fault_test.go` (lease-expiry, tampered digest/schema, four durable-write fault injections, lifted-trigger faults), `cmd/control-inventory-handback/main_test.go`, `tests/test_native_control_handback.py` (8 cases consuming real Go documents, including a Python process restart and linked-fence revocation). Windows local; Linux CI pending. | The two SQLite databases are not one atomic transaction, existing Go shadow history and Python control state outside the fenced set are still not transferable, and no production handback has been performed. Reverse transfer **集成通过 locally**; ownership cutover **未实现**. |

## 6. Rust data / security plane

| Crate | Role | Production | Remaining |
| --- | --- | --- | --- |
| deepseek-gateway | public HTTP | not authoritative | implement routes; proxy `/api` |
| deepseek-worker | gRPC worker | mutation denied | TLS (this slice), signed ops, provider kill |
| deepseek-storage / transfer / federation / proof | libraries | Python still writes | dispatch + evidence |
| deepseek-mcp / rag / policy | libraries | Python HTTP | edge wiring |
| backup-crypto, deepseek-backup | production *helpers* | not control plane | keep as helpers until worker owns bytes |

## 7. CI jobs that native changes must keep green

From `.github/workflows/ci.yml`: `test` (pytest 95%), `frontend`, `rust`
(fmt/clippy/test), `rust-coverage` (80%), `native-protocol`, `native-go`
(gofmt/vet/test/race/coverage 95% + real worker), `native-s3-transport`,
eval/security/docs/release-version/evidence. Do not lower thresholds.

## 8. Python that may remain (must be registered, not a dumping ground)

| Use | Entry | Production reachable? |
| --- | --- | --- |
| Offline eval | `evals/runners/*` | no if images exclude it |
| Frozen oracles | `scripts/native_action_lifecycle_oracle.py`, compat corpora | no |
| Codegen/contract check | `scripts/native_codegen.py`, `native_runtime_contract.py` | no |
| Evidence assembly | `deepseek_infra/infra/diagnostics/*` | no |
| Release version | `scripts/check_release_version.py` | no |

Unmigrated business modules above are **not** oracles.

## 9. Ordered remaining chain

1. TLS transport qualification — landed locally (worker server key, Go CA +
   server-name verify, `TestRustWorkerTLSRealBoundary`); exact-head CI pending.
2. Durable grant sqlite journal + Go coordinator attaching live grants (v31
   document and RPC admission are locally verified).
3. Provider-backed execute/reconcile with process kill.
4. Verification/compensation beyond journal primitives; v30 replay.
5. Edge behavior + Go `/api`. The assembly's last prerequisite is ported
   (`prepare_memory_state` and the command grammar); what remains before wiring
   `chat_execution` onto `build_deepseek_request` is a **Rust provider for the
   memory vector index read path or a narrow refusal** — the paired measurement
   proved `None` is not a bounded divergence — plus the two existing refusals
   (forced-search mode, the file vector index).
6. All 18 chat-tool branches run; native `/mcp` `/a2a` (including SSE/resubscribe) `/api/tool-policy` `/api/budget` `/api/rag/status` `/api/gateway/status` `/api/taint` `/api/title` `/api/download` `/api/file-source` `/api/file-reader` `/api/file-chunk` `/api/file-page-text` `/api/file-page-search` `/api/chat` (ordinary streaming turns + tool rounds; agent mode, cascade and forced search refused); Go `/api/config` subset. Remaining: the eval **report engine** (`eval_report`) and the four actions whose payload embeds its verdict (`upgrade_pack`, `eval_upgrade_gate`, `diff_versions`, `diff_pack_versions`), the online `run`, the rest of the file family (`/api/file-text`, `/api/project-files`, `/api/file-page-image` and `/api/file-page-layout` are wired; project metadata writes only when `python_disabled`; page PNG bytes follow `pdftoppm`), the whole `/api/workspace/*` backup/DR surface, the remaining diagnostics status blocks (`/api/mcp`, `/api/scheduler`, `/api/semantic-cache/status`, `/api/edge/status`, `/api/rust/status` — each needs its Python status function ported first), search prefetch and edge inference for `/api/chat`, A2A Python-task migration/retention/peer clients/telemetry/full parity, launchers.
7. Per-domain cutover shadow → dual-evaluate → Go-authoritative → Python-disabled.
   **The mechanism exists, is authenticated, its consumers check it durably, Go can apply a
   signed production mutation, and the verification has full three-language parity** (slices
   1-4: authority claim + authorized cutover + loopback-bearer `/internal/*` + durable
   production-authority gate + v2 apply with schema v9 + Rust v2 parity). The claim,
   live-head read, cutover and apply are now wired through the internal HTTP plane and
   have isolated local success/refusal tests. No production domain is flipped and the
    deployment gate is off. The per-domain signed artifact and append-only v10 journal
    now pass local Go/HTTP tests, and the reverse transfer (v12 handback: Go
    abandons its imported copy, Python verifies the exact Go document and re-owns
    its fenced tables) passes local Go and Python tests on isolated stores. What
    remains: independent external authorization, cross-store atomicity for
    existing shadow history and linked Python tables, provider-backed
    kill/takeover evidence, exact-head
   CI, and the ownership-contract revision.
8. Launchers/images/Android without Python.
9. Exact-head CI, Evidence Assembly, performance, zero-Python workload.


### 2026-10-12 durable synthesis execution checkpoint

- The authorized cloud branch `codex/rust-cloud/20261010` contains reviewed commit `3cce762ecaa77ea33e280879657b7e3cc5c086d6`, frozen tree `ebe711efa66f4a175c39bc1f0573b62c4ceb0ae5`. The local source checkout, main Git HEAD/index, runtime data and native caches remain separate.
- Go synthesis admission verifies the original signed task settlements, immutable task completion checkpoint, and terminal lease/resource journals. Go selects the synthesis intent and predecessor IDs. Rust executes from original request/confirmed output custody with its own phase grant, live lease, fenced provider exchange, immutable journal and signed content/counters. Transactional worker schema v6 preserves prior journal bytes and all original fencing/immutability guards.
- All 11 local source/format/codegen/boundary checks passed; 863 native and 3631 complete snapshot inputs match the reviewed tree. Rust/Go builds, races, original coverage floors and Docker verification remain cloud-only. Exact current runs: Rust `38243369081`, complete CI `38243510658`; these results are pending and cannot borrow an older commit's qualification.
- Parent `1876a8dc86b888846f1a28fe2677d760810e7bdd` has collected bounded Rust PASS: 1459 tests passed, 0 failed, 1 original Redis ignore; 79668/97236 covered lines (81.932618%, original floor 80%). Its complete CI report has not yet been assembled at this checkpoint.
- Remaining: independently signed final Go synthesis settlement/public done, durable tool continuation, resume/cancel/rerun/final_reset, complete public Agent DAG and live provider proof, all retained capability ownership cutovers, desktop/Android/zero-Python workloads and final Evidence Assembly. Run completion and full product status remain **NOT_READY**.
- Next: collect exact cloud results and repair the first upstream failure, then implement final Go proof settlement and the real synthesis process probe. Do not use local native builds as a fallback.

Evidence: `artifacts/native-20261012-agent-synthesis-execution/{review.md,manifest.json,whole-snapshot-integrity-result.json,ci-dispatch.json}`; parent Rust evidence: `artifacts/native-20261012-agent-claim-writer-replay-fix/cloud-evidence.json`.


### 2026-10-12 synthesis process and cloud repair checkpoint

- Latest reviewed/uploaded source is `f6e531a17ff020cb3c76ea162d06d6e622ebe23c`, frozen tree `0040966ed1a2259683eab063f5c559ab3518a9dc`, on authorized branch `codex/rust-cloud/20261010`. All 11 local source checks passed, including 39 offline probe-boundary tests. 867 native / 3635 complete frozen inputs match; original HEAD/index and source before-images remain intact.
- The production Go synthesis client and independent real process scenario are implemented. The scenario requires completed task phase proof, a separate signed synthesis admission, actual fenced HTTP with both original task summaries, exact signed content/counters and body custody, and unchanged result after Rust/Go restarts without duplicate HTTP. Its actual qualification is still pending: Rust run `38250708129`, full CI `38250805776`.
- Exact parent `13bbf77bc135b95fc5bc1e8c6274f0ea39f68542` passed Go vet/unit tests but coverage was 11558/12169 (94.979045%) below the unchanged 95% floor. The added terminal RPC denial/cancellation tests require an unchanged durable store. Its Rust run failed another old v3 latest-schema assertion (6 actual, 5 expected); the follow-up preserves the identity rollback, epoch bytes and absence of invented grants. Maven protoc-gen-grpc-java download returned HTTP 429; bounded transient GET retries preserve the pinned URL and checksum.
- Previously completed commit `1876a8dc86b888846f1a28fe2677d760810e7bdd` now has collected complete CI PASS, 37 jobs and all 14 Go/Docker gates, default Go coverage 11506/12111 (95.004541%) and Android Go coverage 11332/11921 (95.059139%). Bounded Rust had 1459 PASS / 0 failed / 1 original Redis ignore and 81.932618% coverage. This older proof does not qualify the later synthesis commits.
- Existing disk cleanup remains applied. Current measured free space: C approximately 32.35 GiB, D approximately 85.56 GiB. All native compilation, race, Docker images and caches remain cloud-only; only reports are downloaded.
- Final signed Go synthesis settlement/public done, tools continuation and every retained full-project/native ownership/platform/provider/recovery requirement remain open. No run completion, production cutover or release is claimed. **NOT_READY**.

Evidence: `artifacts/native-20261012-agent-synthesis-process/{review.md,manifest.json,whole-snapshot-integrity-result.json,ci-dispatch.json}` and older exact-revision reports under `artifacts/native-20261012-agent-claim-writer-replay-fix/`.


### 2026-10-13 final synthesis settlement cloud checkpoint

- Reviewed source commit `47fc7f5441e84c8bda67ffb191a2c115b197f2e7`, tree `1f93d294124aeab93eb6a2104e7bd0083d2e05ff`, parent `4618362130ddc65ce9cc8da2bded343c66d57dde`: 25 files, additive typed synthesis projection/settlement, independent Rust signing domain and atomic Go content/done, terminal action and lease/resource release. Generic writers cannot install the private settlement marker. Historical source/task proof and both final immutable checkpoints are rechecked on replay/read. Production key custody remains Rust only.
- Source/format/codegen/contract/type/security checks and 43 Python runner-boundary tests passed. Native tests have not run locally. Exact-head Rust `38325283475` and full CI `38325355485` are running; all original scenarios, 15 crates, Rust80/Go95/Python95 floors and original Redis ignore remain required.
- Parent `4618362` has collected complete CI PASS: 37 jobs, all 14 Go/Docker jobs; Go default 11573/12180 (95.016420%), Android 11400/11990 (95.079233%). Its bounded Rust process gate failed at the low-level custody signer excluding synthesis phase three; actual producer log and failure are retained. Parent success does not qualify this new source.
- Current local free space: C approximately 32.36 GiB, D approximately 85.89 GiB. Compilation/caches/Docker remain cloud only, reports only downloaded. Original local HEAD/index and D:/deepseek source preserved.
- Full objective remains open: complete public durable Agent DAG integration, tool continuation, resume/cancel/rerun/final_reset, live provider/effect recovery, all retained capability ownership, desktop/Android/zero-Python workloads, original exact-head gates and final Evidence Assembly. Final synthesis is implemented but cloud qualification is pending; no full-product completion, production cutover, release or main-branch merge is claimed. **NOT_READY**.

Evidence: `artifacts/native-20261012-agent-synthesis-final-projection/{review.md,manifest.json,whole-snapshot-integrity-result.json,ci-dispatch.json}` and parent `artifacts/native-20261012-agent-synthesis-endpoint-refresh/{cloud-evidence.json,full-ci-evidence.json,go-docker/cloud-evidence.json}`.


### 2026-10-13 final transaction authority repair checkpoint

- Latest reviewed uploaded snapshot `13ca29dbf7ba1fb49572a52110dad9c72d333411`, tree `ab3ffce7ca88d8fe6274b335e84e89321768f5dc`, binds every live Agent phase to its original action deadline at the common final commit. Cloud regressions demonstrated expired writer commits on initial synthesis and exact replay; these failures and the root-cause repair are preserved. Claim responses now advertise the actually committed writer deadline. Delayed historic signed outcome retention keeps its established observation-only semantics.
- All 11 local source checks and 43 offline runner-boundary tests passed; no local Cargo/Go compilation or Docker verification ran. Exact Rust `38329050070` and full CI `38329098161` require original Rust80/Go95/Python95 floors, all 37 CI jobs and 14 Go/Docker jobs. Native/cloud qualification is pending, not inherited from a parent.
- Original checkout HEAD/index and dirty native source remain preserved; compilation and caches stay in cloud, only reports/logs are downloaded.
- Remaining: actual public durable Agent DAG wiring, tool continuation, resume/cancel/rerun/final_reset, real provider/effect recovery, all retained capability ownership, desktop/Android/zero-Python workloads and final Evidence Assembly. **NOT_READY**.

Evidence: `artifacts/native-20261013-agent-phase-final-authority/review.md`, `manifest.json`, `ci-dispatch.json`; demonstrated failure: `artifacts/native-20261013-synthesis-projection-lint-fix/failed-job-115070105139.raw.log`.


### 2026-10-13 confirmed-custody recovery checkpoint

- Current reviewed uploaded commit `04838cf9f597c1c053d78d6821f34d8867b0b6c2`, tree `d60ec5c85042d6422c51ad938fbea1f51c2a6d40`: authenticated original confirmed Rust custody is checked before requesting another Go dispatch. Exact scope, grant, writer and historical signer/realm remain bound; current signed grant and durable epoch checks remain in place. Confirmed results replay without a new effect permit, and unresolved effects remain `EFFECT_UNKNOWN`.
- Actual older synthesis process failed after three HTTP requests and terminal Go settlement at the post-restart Execute replay; its producer log is retained. Older Rust coverage passed 80102/97822 (81.885465%), but does not qualify the new source. Latest required gates: Rust `38331122792`, full CI `38331159871`, 1468 Rust tests with the original one Redis ignore, all 37 CI/14 GoDocker jobs and Rust80/Go95/Python95.
- Parent Go ordinary tests passed, but exact coverage remained 11864/12489 (94.995596%), despite a rounded 95.0% display. New exact-replay writer loss, ignored lease update rollback/retry and malformed digest regressions preserve the 95% floor. Eleven local source checks and 43 offline runner-boundary tests passed; native qualification remains pending.
- Original local source HEAD/index and dirty native files are preserved; no local native compilation, Docker verification or downloaded caches/images/volumes. Public durable Agent wiring, tool continuation, resume/cancel/rerun/final_reset, provider/effect recovery, retained capability ownership, desktop/Android/zero-Python and Evidence Assembly remain open. **NOT_READY**.

Evidence: `artifacts/native-20261013-confirmed-node-replay-fix/review.md`, `manifest.json`, `ci-dispatch.json`; actual failure: `artifacts/native-20261013-synthesis-projection-lint-fix/results/checks/agent-signing-process/synthesis-success-go.log`.


### 2026-10-13 durable node identity recovery checkpoint

- Latest reviewed uploaded snapshot `f2d0f3594ea62e50e9dfcf6bd3042c60c81e68de`, tree `e58165eae8096a742384aec536d3315e3e8f05f4`, parent `04838cf9f597c1c053d78d6821f34d8867b0b6c2`: two Rust files, +66/-4. The current-head process failure showed that the caller's Go operator command ID differs from the deterministic `agent-node-*` ID stored in Rust custody. Retained recovery now uses the existing unique action/epoch/node identity and revalidates the full original scope, exact grant, writer, intent and signer realm. Authentication, current signed grant and installed epoch admission remain required. No retained read returns another provider permit; uncertainty remains `EFFECT_UNKNOWN`.
- The restart regression now uses distinct actual command/custody IDs. Another regression proves changing the command cannot restart an uncertain effect and malformed command/actor inputs are denied. The real three-request process probe and original receipt/projection/terminal settlement assertions are unchanged. Eleven local source checks passed; no native compilation ran locally. Exact-head bounded Rust `38333342473` and complete CI `38333377558` are running. Required inventory is 1469 passed Rust tests plus the original Redis ignore, 15 crates, all 37 CI/14 Go-Docker jobs and original Rust80/Go95/Python95 floors.
- Parent `04838cf9` passed Rust coverage at 80289/98006 lines (81.922535%), but its actual synthesis Execute replay still failed after terminal settlement and Rust restart. Its full CI remains in Go race verification after the original default Go95 gate passed. These parent results do not qualify the new head. Failure log and source hashes are retained under `artifacts/native-20261013-confirmed-node-replay-fix/`.
- Compilation, compiler caches, Docker images and verification containers remain cloud only; only reports are downloaded. Original local HEAD/index, dirty native source and D:/deepseek remain preserved. Public durable Agent creation/DAG execution, tool continuation, resume/cancel/rerun/final_reset, provider/effect recovery, all retained capability ownership, desktop/Android/zero-Python workloads and final Evidence Assembly remain required. **NOT_READY**.

Evidence: `artifacts/native-20261013-node-custody-identity-fix/{review.md,manifest.json,ci-dispatch.json,prior-failure-evidence.json}`.


2026-10-13 exact `f2d0f359` bounded Rust gate collected **PASS**: 1469 passed tests, the original one Redis ignore, all 15 crates, Clippy for all targets/features, and 80343/98067 covered lines (81.926642%, original 80% floor). The real Go/Rust TLS producer, authoritative authorization RPC, controlled three-HTTP synthesis, final `done` at index 8, released resources, immutable outcome/projection and Go/Rust restart replays all passed. This controlled fixture seeds the request body through the offline oracle; live provider and zero-Python/full-DAG product readiness remain unqualified. Complete CI `38333377558` is still running, including Go race and its original coverage floors. Only 4,940,363 bytes of reports were downloaded; no build caches/images/volumes. Evidence: `artifacts/native-20261013-node-custody-identity-fix/{cloud-evidence.json,results/coverage/coverage-evidence.json,results/checks/agent-signing-process/synthesis-success-result.json}`. **NOT_READY**.


### 2026-10-13 cloud checkpoint: public native Agent driver

Reviewed dedicated-branch commit `717465f6fc933bdb738e8000599545615f4799d3`, tree `55927c42d164bd90673204800e99f4925c681d70`, adds actual Rust POST request custody and the default authoritative Go plan/task/synthesis DAG driver. Rust run `38345811943` and full CI run `38345847767` are pending qualification. Local Linux/Win32 type checks cover 961 sources; 82 offline evidence boundaries passed. Source/native builds, Go tests and Docker verification remain cloud only; only reports are downloaded. See `artifacts/native-20261013-agent-public-driver/review.md`. Root executable source has not been applied.

Prior renewal-witness commit `44aceca20ee9736e3a304210e8d5821f0c48f1f1` has exact-head bounded Rust PASS: 1469 passed, one original Redis ignore, 81.9271948608137% line coverage; real grant-expiry/refresh/dependent settlement and Go/Rust restart/replay passed. Its full CI is still pending. The prior process probe seeded input via an offline oracle; the new public probe must create the input through actual Rust HTTP and qualify four actual controlled upstream requests. Neither result qualifies a live provider, all presets/tools/public controls/recovery, default desktop/Android packaging, full zero-Python product ownership or Evidence Assembly. **NOT_READY**.


### 2026-10-13 public process failure and retained confirmation

Commit `717465f6fc933bdb738e8000599545615f4799d3` passed Rust lint/workspace tests and coverage but failed the actual public process gate: Rust POST returned `NATIVE_AGENT_CONTROL_UNAVAILABLE` because test-environment sanitization removed Go control origin/bearer and artifact configuration. Exact failed process evidence is retained in `artifacts/native-20261013-agent-public-driver/results/checks/agent-public-driver/public-driver-go.log`. This revision is not qualified.

Commit `23036c75b780ae4e584caa8b23ed55375ff90a18` adds retained auto/long-query plan confirmation and native public plan/cancel routes. Commit `741521a86f81e424502551aa2c6e3df5362c769b`, tree `a847b66d1c66964a57cd51d150b54bf39c3a9a5e`, fixes only the two test-tooling files by restoring explicit private-loopback Go binding and Rust body custody for the gateway. Private keys/provider credentials remain excluded. Both platform type checks cover 961 sources and 90 offline boundaries passed. New Rust run `38348690552` and full CI await exact-head qualification; required public proof includes actual HTTP creation, no task admission before confirmation, actual HTTP confirmation, four controlled provider calls, nine events and three completed/released Go phases.

Historical `f2d0f3594ea62e50e9dfcf6bd3042c60c81e68de` has collected bounded Rust PASS plus 37/37 full-CI and 14/14 Go/Docker proof; Go default coverage is 95.0196172631916%, Android 95.08090088625092%. It does not qualify later source. Latest root executable source/index remain preserved. Full preset parity, tools, runtime payload updates/rerun/resume, uncertain-effect recovery, real providers, default packages/device behavior, all retained capability ownership and full zero-Python/Evidence Assembly remain outstanding. **NOT_READY**.


<!-- native-20261013-agent-preset-parity checkpoint -->
2026-10-13 cloud checkpoint: `df8b5d8d1b6fd2f6c14862665c2f0fe0a782967b` passed both bounded Rust jobs (1476 passed, original Redis ignore, 15 crates; 81148/98886 = 82.06217260279513%). Actual public creation/confirmation/DAG settlement passed. All three original Python95 gates passed (5834 passed + one skip + 61 subtests each; 95.57/95.51/95.58%). Full 37-job CI remains failed solely at Go's original floor and dependent assembly/RC gates: exact Go coverage 12202/12852 = 94.94242141300965%, eight covered statements short. Go functionality passed; Android Go gate did not execute after the floor failure.

New reviewed cloud snapshot `a1e53a8793b47e73cf9a8d7c546c64a6e9f23a45`, tree `7a678a0a10808a1d7099b246f5f43a12af45b597`, contains fourteen files (+1070/-25). It wires original static full/code/research/reason/critic and automatic selection into actual admitted/attested Rust planning, accepts explicit leader and retained planner agents schema, and keeps Go normalization, confirmation, scheduling and settlement. Added 23 offline parity cases, 13 real public HTTP creation scenarios and actual signing-custody/closed-renewal/lost-reply-query regressions. Linux/Win32 whole source checks (961 Python inputs), 104 offline boundary cases, format, contracts, documentation and exact synthetic-secret reviews passed. Cloud qualification is pending; expected Rust count is1479 plus the original ignore. See `artifacts/native-20261013-agent-preset-parity/review.md` and per-run evidence. Dedicated branch only; root native source, local HEAD/index and D:/deepseek remain preserved. No local Rust/Go compilation/tests or Docker verification; reports only downloaded.

Keep NOT_READY. Required next work: verify latest exact-head Rust1479/native884/all3655, all37 CI/all14 Go-Docker and original Rust80/Go95/Python95 floors; then prove public cancellation, runtime payload updates, resume/rerun/tools, extended takeover/recovery, real providers, all retained capabilities, default server/desktop/Android/worker packages, actual app/device behavior and complete zero-Python product evidence. Controlled providers, offline Go probe and bootstrap HTML do not qualify default CLI, frontend/platform or full migration.


<!-- native-20261013-preset-verifier-fix checkpoint -->
2026-10-13 verifier follow-up: fourteen-file preset snapshot a1e53a8793b47e73cf9a8d7c546c64a6e9f23a45 failed cloud qualification: Go vet rejected two new test closures declared func() rather than the existing func() error callback type; the thirteen-preset process step lacked checks-mode binding and attempted to run without the pinned Go toolchain in coverage mode. Original signing process also could not build its Go producer because of the same test callback error. Preserve these actual failures; they do not qualify presets or Go95.

Two-file follow-up c9d6fc71d41a71a73c13fcfe777a4b79a1a607cb, tree24b5a367778d45d8e8e7bb31271c57e5e6bdff44, corrects both callback return types and binds all thirteen new preset cases to checks mode, which installs Go and builds Rust binaries. Coverage mode keeps full workspace tests and LLVM80. All source/type/offline checks and exact synthetic-secret review passed; source and local index remain preserved. Latest exact-head cloud qualification pending; Rust1479/native884/all3655 and all original 37/14 gates and Rust80/Go95/Python95 remain required. Real-provider, public cancellation/updates/resume/rerun/tools, extended recovery, default CLI/platform packages and complete migration remain open. NOT_READY.


## 2026-10-26 media PATCH implementation candidate — qualification pending

The original authenticated launcher counterexample is retained at source
`b61ac48b49cf13bbb9ef8e33cb2ff504ca2fd19f`: actual native PATCH was HTTP 501 after
healthy control, authentication and media-read prerequisites; the independent
original library accepted the same request. That refusal is not acceptance.

The cumulative `codex/rust-cloud/media-patch-implementation-20261026` candidate
adds typed media v1 gRPC, Go schema-19 operation admission and collection fencing,
Rust-owned media normalization/publication/effect custody, independently verified
purpose-bound Rust receipts and original-operation queries. Go never opens the
media library; Rust never opens the Go control database. Python's retained media
library writer is mechanically denied in `python_disabled` mode. Production
execution has no Python, task-program or optional media delegate.

This is an implementation candidate, not authority/recovery or media completion.
Cloud compilation, regression and actual launcher results remain pending. In
particular an interrupted APPLYING operation without its exact publication
witness remains EFFECT_UNKNOWN, holds the collection and cannot be retried from
an absent/old file. Complete recovery for that case, OS-level path/reparse races,
Windows directory durability, real process-kill/fault/cancellation/takeover tests,
all body/error/large-record parity and Android execution remain open. The bounded
implementation currently limits a library read to 128 MiB and typed messages to
2 MiB; these bounds require compatibility/resource acceptance rather than a
blanket retained-functionality claim. Create/upload/delete/process/index remain
unfinished. Keep all media/product readiness claims false until those pass.

Separately, parent runtime source `b01de5e5ebd6a989c662b23ffff2b3a8feb2aefa`
completed all original 37 CI jobs in workflow_dispatch run 40261365572. Reports
independently retain default Go 95.02168583820479% and Android Go 95.00830922631872%
against their unchanged original 95% floors. Its previously qualified Rust and
platform reports stay bound to that source; they do not qualify this candidate,
a PR merge candidate or 5.0 release. Python/Go/Android-Go 95% and Rust 80% floors
are unchanged. No skip/threshold/ownership/readiness evidence was relaxed.

Native compilation, Go tests and verification containers remain in GitHub Actions;
only reports return locally. Keep primary checkout bytes/index/dirty files intact.
No PR outside the daily 09:00 Asia/Shanghai batch, no main merge, release or real
user/provider-data operation. Full server/desktop/Android/background migration
stays NOT_READY. The original arbitrary pytest engine requirement remains held
unfinished per the human decision; no Python exception or feature reduction.


Media PATCH crash/restart: actual retained-publication RED at df26c547/run40473482975 proves missing autonomous original reconciliation. Shared Go lifecycle recovery is implemented but cloud qualification remains pending. It uses the existing typed query and signed outcome, never redispatches, and keeps ambiguous dispatched operations blocked. This does not complete all media mutations/processing, retained MCP pytest execution or product/platform migration.


Media recovery performance: diagnostic94bcb486 exposed active-claim payload decoding contention at the largest legal input. Store-level metadata filtering now precedes decoding and preserves original pending reads, writer fencing and selected-claim digest validation. Cloud qualification remains pending; no media/all-product completion or power-loss claim.
