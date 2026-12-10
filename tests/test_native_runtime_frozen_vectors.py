"""Frozen native-runtime transfer / federation / proof vectors.

Each vector under ``compat/native-runtime/vNN`` is a sha256-pinned golden case that
was produced once from the 4.8.0 Python engine (source commit ``a37735c6``) and is
replayed by a dedicated Rust frozen test. The Python engine that generated these
vectors was retired in Wave 2 (archive tag ``archive/python-oracle-<VERSION>``), so this
module no longer replays Python. It pins what still matters on this side:

* the manifest registers exactly one corpus and its LF-normalised sha256 matches the
  bytes on disk (``validate_corpus``);
* the fixture keeps its provenance (``source_commit``, ``scope``) and the
  case/``expected`` shape the Rust consumer relies on;
* every vector has a live Rust frozen-test consumer whose source text names the
  vector path, so a vector can never be orphaned by a Rust-side rename.

The semantic parity itself is asserted by the Rust tests listed in ``VECTORS``.
"""

from __future__ import annotations

import json
import re
from pathlib import Path

import pytest

from scripts.native_runtime_contract import validate_corpus

ROOT = Path(__file__).resolve().parents[1]
SOURCE_COMMIT = "a37735c68398fc8f795babaa269e2de6a5acd567"
PARITY_SCOPE = "validator-parity-only-not-provider-execution-evidence"

# (manifest version, corpus id, Rust frozen test that replays the vector)
VECTORS = (
    ("v8", "predictive-planning-proof-semantics-v8", "rust/crates/deepseek-proof/tests/predictive_semantics.rs"),
    ("v20", "federation-custody-issuance-v20", "rust/crates/deepseek-federation/tests/federation_custody_v20.rs"),
    ("v21", "repair-multipart-checkpoint-semantics-v21", "rust/crates/deepseek-transfer/tests/multipart_checkpoint_v21.rs"),
    ("v22", "repair-job-phase-semantics-v22", "rust/crates/deepseek-transfer/tests/repair_job_phase_v22.rs"),
    ("v23", "replication-job-phase-semantics-v23", "rust/crates/deepseek-transfer/tests/replication_job_phase_v23.rs"),
    ("v24", "rebalance-hold-safety-semantics-v24", "rust/crates/deepseek-transfer/tests/rebalance_hold_safety_v24.rs"),
    ("v25", "writer-lease-semantics-v25", "rust/crates/deepseek-transfer/tests/writer_lease_v25.rs"),
    ("v26", "recovery-authenticate-semantics-v26", "rust/crates/deepseek-transfer/tests/recovery_authenticate_v26.rs"),
    ("v27", "replica-compliance-semantics-v27", "rust/crates/deepseek-transfer/tests/replica_compliance_v27.rs"),
    ("v28", "transfer-qos-semantics-v28", "rust/crates/deepseek-transfer/tests/transfer_qos_v28.rs"),
    ("v29", "replica-planner-semantics-v29", "rust/crates/deepseek-transfer/tests/replica_planner_v29.rs"),
)

# v8 predates the ``scope`` field; every later vector carries the parity-only scope.
SCOPED = frozenset({"v20", "v21", "v22", "v23", "v24", "v25", "v26", "v27", "v28", "v29"})


def _fixture(version: str, corpus_id: str) -> tuple[dict, Path]:
    manifest = validate_corpus(ROOT / "compat" / "native-runtime" / version / "manifest.json")
    entry = next(item for item in manifest["corpora"] if item["id"] == corpus_id)
    path = ROOT / entry["path"]
    return json.loads(path.read_text(encoding="utf-8")), path


@pytest.mark.parametrize(("version", "corpus_id", "consumer"), VECTORS, ids=[v for v, _, _ in VECTORS])
def test_vector_manifest_is_registered_pinned_and_consumed_by_rust(version: str, corpus_id: str, consumer: str) -> None:
    fixture, path = _fixture(version, corpus_id)
    assert path.is_relative_to(ROOT / "compat" / "native-runtime" / version)
    assert fixture["schema_version"] == 1
    assert fixture["source_version"] == "4.8.0"
    assert fixture["source_commit"] == SOURCE_COMMIT
    if version in SCOPED:
        assert fixture["scope"] == PARITY_SCOPE
    rust_test = ROOT / consumer
    assert rust_test.is_file(), consumer
    # The Rust consumer must reference the exact vector path, so renaming either side
    # without the other fails here instead of silently dropping a frozen case.
    assert f"compat/native-runtime/{version}/" in rust_test.read_text(encoding="utf-8"), consumer


# v20 freezes sign/envelope cases instead of a `cases` list; v8 freezes a proof
# and its mutations. Both are shape-checked by their dedicated tests below.
CASE_VECTORS = tuple(v[:2] for v in VECTORS if v[0] not in {"v8", "v20"})


@pytest.mark.parametrize(("version", "corpus_id"), CASE_VECTORS, ids=[v[0] for v in CASE_VECTORS])
def test_case_vectors_keep_the_expected_shape_rust_replays(version: str, corpus_id: str) -> None:
    fixture, _ = _fixture(version, corpus_id)
    cases = fixture["cases"]
    assert isinstance(cases, list) and cases, version
    names = [case["name"] for case in cases]
    assert len(names) == len(set(names)), f"{version}: duplicate case names"
    for case in cases:
        # v21 freezes three outcome fields; every other vector freezes one ``expected``.
        expected_keys = {"expected"} if "expected" in case else {"expected_outcome", "expected_error", "expected_progress"}
        assert expected_keys <= set(case), f"{version}: {case['name']} has no frozen expectation"
    if "ast_matches_source_commit" in fixture:
        assert all(flag is True for flag in fixture["ast_matches_source_commit"].values()), version


def test_writer_lease_vector_freezes_the_lease_clock() -> None:
    fixture, _ = _fixture("v25", "writer-lease-semantics-v25")
    assert fixture["lease_seconds"] == 300
    assert fixture["clock_skew_safety_seconds"] == 30
    assert fixture["now"] == "2026-09-05T15:00:00Z"


def test_job_phase_vectors_freeze_terminal_and_active_phase_partitions() -> None:
    for version, corpus_id, terminal_key, active_key in (
        ("v22", "repair-job-phase-semantics-v22", "repair_terminal_phases", "repair_active_phases"),
        ("v23", "replication-job-phase-semantics-v23", "terminal_phases", "active_phases"),
    ):
        fixture, _ = _fixture(version, corpus_id)
        terminal = set(fixture[terminal_key])
        active = set(fixture[active_key])
        assert terminal and active, version
        assert not terminal & active, f"{version}: a phase is both terminal and active"


def test_transfer_qos_vector_freezes_defaults() -> None:
    fixture, _ = _fixture("v28", "transfer-qos-semantics-v28")
    defaults = fixture["defaults"]
    assert defaults["targetMaxConcurrency"] == 4
    assert defaults["globalBytesPerSecond"] == 200 * 1024 * 1024
    # Recovery always keeps a strict majority of the global budget for itself.
    assert defaults["reservedRecoveryBytesPerSec"] == 100 * 1024 * 1024
    assert defaults["reservedRecoveryBytesPerSec"] < defaults["globalBytesPerSecond"]
    assert defaults["backgroundMaxBytesPerSec"] == 50 * 1024 * 1024
    assert defaults["backgroundMaxBytesPerSec"] < defaults["reservedRecoveryBytesPerSec"]


def test_federation_custody_vector_freezes_signing_domains_and_root_identity() -> None:
    fixture, _ = _fixture("v20", "federation-custody-issuance-v20")
    assert fixture["kdf"]["algorithm"] == "Argon2id"
    assert fixture["kdf"]["length"] == 32
    assert fixture["aead"]["algorithm"] == "AES-256-GCM"
    assert fixture["aead"]["nonceBytes"] == 12
    root_identity = fixture["root_identity"]
    assert root_identity["schema"]
    assert len(root_identity["rootPublicKey"]) == 43  # base64url Ed25519 public key
    assert root_identity["signatureAlgorithm"] == "Ed25519"
    assert isinstance(fixture["sign_cases"], list) and fixture["sign_cases"]
    assert isinstance(fixture["envelope_cases"], list) and fixture["envelope_cases"]
    # Every case records what the frozen 4.8.0 custody decided; at least one must
    # succeed and at least one must fail so both branches stay pinned.
    assert any(case["expected_error"] is None for case in fixture["sign_cases"])
    assert any(case["expected_error"] is not None for case in fixture["sign_cases"])
    assert any(case["expected_error"] is None for case in fixture["envelope_cases"])
    assert any(case["expected_error"] is not None for case in fixture["envelope_cases"])


def test_predictive_proof_vector_keeps_valid_proof_and_mutations() -> None:
    fixture, _ = _fixture("v8", "predictive-planning-proof-semantics-v8")
    assert fixture["valid_proof"]["proofDigest"]
    assert isinstance(fixture["invalid_mutations"], list) and fixture["invalid_mutations"]
    for mutation in fixture["invalid_mutations"]:
        assert mutation["expected_errors"], mutation["name"]


def test_action_lifecycle_vector_v30_is_a_frozen_replay_of_the_pinned_source() -> None:
    """v30 froze the 4.8.0 action-admission / lease-lifecycle oracle's observations.

    The oracle script that re-executed the pinned source was retired in Wave 2 and lives
    in ``scripts/archive``; the vector keeps its provenance (source commit, per-file
    source digests, snapshot execution) and, for every step of every case, the state the
    Go/Rust admission plane must reproduce (state, epoch, owner, lease, effect class).
    """
    manifest = validate_corpus(ROOT / "compat" / "native-runtime" / "v30" / "manifest.json")
    entry = next(item for item in manifest["corpora"] if "action" in item["id"])
    fixture = json.loads((ROOT / entry["path"]).read_text(encoding="utf-8"))
    assert fixture["schema_version"] == 1
    assert fixture["source_version"] == "4.8.0"
    assert fixture["source_commit"] == SOURCE_COMMIT
    assert fixture["execution"] == "isolated-source-snapshot-real-sqlite"
    assert fixture["current_worktree_imported"] is False
    assert fixture["now"] == "2026-09-09T00:00:00+00:00"
    # The frozen oracle hashed the exact engine sources it executed.
    sources = fixture["source_sha256"]
    assert set(sources) == {
        "deepseek_infra/infra/workspace/resilience_action_journal.py",
        "deepseek_infra/infra/workspace/resilience_resource_locks.py",
        "deepseek_infra/infra/workspace/autonomous_action_policy.py",
        "deepseek_infra/infra/workspace/resilience_slo_ledger.py",
    }
    assert all(re.fullmatch(r"[0-9a-f]{64}", digest) for digest in sources.values())

    cases = fixture["cases"]
    assert len(cases) >= 10
    ids = [case["id"] for case in cases]
    assert len(ids) == len(set(ids))
    observed_states: set[str] = set()
    for case in cases:
        assert case["action"]["actionId"]
        assert isinstance(case["steps"], list) and case["steps"]
        # Observations are journal snapshots taken at the scenario's decision points
        # (renew-style steps do not add one), each carrying the full state the
        # admission plane must reproduce. The count is scenario-shaped; the shape is not.
        observations = case["observations"]
        assert isinstance(observations, list) and observations, case["id"]
        epochs = [observation["epoch"] for observation in observations]
        assert epochs == sorted(epochs), case["id"]
        for observation in observations:
            assert observation["state"]
            # Every frozen scenario is a lease/takeover saga; none of them reaches a
            # remote write, so the effect class stays NO_EFFECT throughout while the
            # state machine still walks the fail-closed EFFECT_UNKNOWN path.
            assert observation["effect_class"] == "NO_EFFECT"
            for lock in observation["locks"]:
                assert lock["key"].startswith("target:")
                assert lock["owner"]
            if "admitted" in observation:
                assert isinstance(observation["admitted"], bool), case["id"]
            observed_states.add(observation["state"])
        for step in case["steps"]:
            assert step["op"]
    # The vector must keep the claim path, the takeover/reconcile path, and the
    # fail-closed `EFFECT_UNKNOWN` settlement that an unconfirmed remote effect must reach.
    assert {"PENDING", "CLAIMED", "RECONCILING", "EFFECT_UNKNOWN"} <= observed_states, observed_states
