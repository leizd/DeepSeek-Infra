"""Frozen native-runtime corpus integrity checks.

The JSON vectors under ``compat/native-runtime/vNN/`` plus their ``manifest.json``
files are the real deliverables: they are consumed by the Rust frozen tests
(``rust/crates/deepseek-proof/tests/*.rs``, ``deepseek-transfer``, ``deepseek-federation``).

The Python backup/resilience/federation engine that originally produced and replayed
those vectors was retired in Wave 2 (the engine source is preserved at the
``archive/python-oracle-<VERSION>`` tag). This module therefore no longer replays the
Python oracle. It only protects what is language independent: every versioned
manifest is registered exactly once, the manifest sha256 digests match the bytes
on disk (``validate_corpus``/``validate_corpora``), the digests are stable across
CRLF checkouts, and the one Python oracle that still exists (MCP protocol
preparation) keeps replaying its canonical fixture.
"""

from __future__ import annotations

from pathlib import Path

from deepseek_infra.infra.mcp.protocol_preparation import prepare_mcp_protocol_json
from scripts import check_mcp_protocol_parity as mcp_parity
from scripts.native_runtime_contract import CORPUS_MANIFESTS, sha256_file, validate_corpus, validate_corpora

ROOT = Path(__file__).resolve().parents[1]
SOURCE_COMMIT = "a37735c68398fc8f795babaa269e2de6a5acd567"
V1_CANONICAL_CORPUS_IDS = frozenset(
    {
        "mcp-protocol-preparation",
        "gateway-request-preparation",
        "rag-parity",
        "storage-wire-inventory",
        "federation-wire-inventory",
        "evidence-envelope",
        "state-legal-transitions",
        "http-rest-inventory",
        "control-shadow-decisions",
        "control-authority-checkpoints",
    }
)


def test_every_versioned_corpus_manifest_is_registered_exactly_once() -> None:
    discovered = set((ROOT / "compat/native-runtime").glob("v*/manifest.json"))
    registered = set(CORPUS_MANIFESTS)
    assert len(CORPUS_MANIFESTS) == len(registered), "duplicate corpus manifest registration"
    assert registered == discovered, {
        "missing": sorted(str(path.relative_to(ROOT)) for path in discovered - registered),
        "unexpected": sorted(str(path.relative_to(ROOT)) for path in registered - discovered),
    }


def test_corpus_hash_is_stable_across_crlf_checkouts(tmp_path: Path) -> None:
    lf = tmp_path / "lf.json"
    crlf = tmp_path / "crlf.json"
    lf.write_bytes(b'{"ok":true}\n')
    crlf.write_bytes(b'{"ok":true}\r\n')
    assert sha256_file(lf) == sha256_file(crlf)


def test_canonical_corpora_match_frozen_digests() -> None:
    manifest = validate_corpus()
    ids = {item["id"] for item in manifest["corpora"]}
    assert V1_CANONICAL_CORPUS_IDS <= ids
    assert manifest["schema_version"] == 1
    assert manifest["source_version"] == "4.8.0"
    assert manifest["source_commit"] == SOURCE_COMMIT

    manifests = validate_corpora()
    assert len(manifests) == 32
    for index, versioned in enumerate(manifests):
        assert versioned["source_commit"] == SOURCE_COMMIT, CORPUS_MANIFESTS[index]
        if index == 0:
            continue
        assert versioned["compatibility_reason"], CORPUS_MANIFESTS[index]
    # v32 is the approved additive control-mutation-request-v2 corpus: it must
    # carry its own compatibility reason and stay disjoint from the v17 vector.
    assert manifests[31]["compatibility_reason"]
    assert manifests[31]["corpora"][0]["id"] == "control-mutation-request-v2-semantics-v32"
    v17_ids = {item["id"] for item in manifests[16]["corpora"]}
    assert "control-mutation-request-semantics-v17" in v17_ids
    assert manifests[31]["corpora"][0]["id"] not in v17_ids


def test_control_authority_corpus_is_frozen_at_python_4_8_0() -> None:
    manifest = validate_corpus()
    path = next(item["path"] for item in manifest["corpora"] if item["id"] == "control-authority-checkpoints")
    corpus = json_loads(ROOT / path)
    assert corpus["schema_version"] == 1
    assert corpus["source_version"] == "4.8.0"
    assert corpus["source_commit"] == SOURCE_COMMIT
    checkpoints = corpus["checkpoints"]
    assert isinstance(checkpoints, list) and len(checkpoints) == 2
    generations = [checkpoint["authorityGeneration"] for checkpoint in checkpoints if isinstance(checkpoint, dict)]
    assert len(generations) == 2
    assert generations == sorted(generations)
    for checkpoint in checkpoints:
        assert isinstance(checkpoint, dict)
        assert checkpoint["payloadDigest"]
        assert checkpoint["digest"]


def json_loads(path: Path) -> dict[str, object]:
    import json

    data = json.loads(path.read_text(encoding="utf-8"))
    assert isinstance(data, dict)
    return data


def test_python_mcp_oracle_still_replays_canonical_fixture() -> None:
    case = next(item for item in mcp_parity.load_fixture() if item["name"] == "ping_integer_id")
    result = prepare_mcp_protocol_json(mcp_parity.raw_case(case))
    assert mcp_parity._matches_expectation(result, case["expect"])
