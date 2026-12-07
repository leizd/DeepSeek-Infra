"""Tests for scripts/verify_native_control_domain_cutover.py."""

from __future__ import annotations

import json
import sqlite3
from datetime import datetime, timezone
from pathlib import Path
from typing import Any
from unittest import mock

import pytest
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PublicKey

from deepseek_infra.infra.native_runtime.authority import PythonWriterMechanicallyDeniedError
from deepseek_infra.infra.native_runtime.mutation_request import (
    MutationRequestContext,
    MutationRequestError,
    verify_mutation_request_v2_document,
)
from deepseek_infra.infra.workspace import backup_control, backup_scheduler
from scripts import verify_native_control_domain_cutover as verifier


def test_seed_isolated_python_source_fences_policy_and_restores_globals(tmp_path: Path) -> None:
    orig_dir = backup_control.CONTROL_DIR
    orig_db = backup_control.CONTROL_DB
    orig_sched = backup_scheduler.BACKUP_SCHEDULER_DIR

    seeded = verifier._seed_isolated_python_source(tmp_path / "policy-seed", "policy", "test-policy-transfer")

    assert backup_control.CONTROL_DIR == orig_dir
    assert backup_control.CONTROL_DB == orig_db
    assert backup_scheduler.BACKUP_SCHEDULER_DIR == orig_sched

    assert seeded["domain"] == "policy"
    assert seeded["schedulerDb"] is None
    assert seeded["manifest"]["schema"] == "python-control-inventory-export-v1"
    assert seeded["manifest"]["transferId"] == "test-policy-transfer"
    assert len(seeded["manifest"]["rows"]) == 1
    assert seeded["manifest"]["rows"][0]["policy_id"] == "p-legacy-1"
    assert seeded["manifest"]["rows"][0]["revision"] == 2
    assert (seeded["projectionDir"] / "p-legacy-1.json").is_file()

    # Post-fence Python write must stay mechanically denied on the seeded DB.
    try:
        backup_control.CONTROL_DIR = seeded["controlDb"].parent
        backup_control.CONTROL_DB = seeded["controlDb"]
        with pytest.raises(PythonWriterMechanicallyDeniedError):
            backup_control.create_policy({"policyId": "p-extra", "policyRevision": 1})
    finally:
        backup_control.CONTROL_DIR = orig_dir
        backup_control.CONTROL_DB = orig_db


def test_seed_isolated_python_source_fences_target_and_scheduler_health(tmp_path: Path) -> None:
    seeded = verifier._seed_isolated_python_source(tmp_path / "target-seed", "target", "test-target-transfer")

    assert seeded["domain"] == "target"
    assert seeded["schedulerDb"] is not None and seeded["schedulerDb"].is_file()
    assert seeded["manifest"]["schema"] == "python-control-inventory-export-v2"
    assert seeded["manifest"]["transferId"] == "test-target-transfer"
    assert len(seeded["manifest"]["rows"]) == 1
    assert seeded["manifest"]["rows"][0]["target_id"] == "t-legacy-1"
    assert len(seeded["manifest"]["targetHealth"]["rows"]) == 2
    assert (seeded["projectionDir"] / "t-legacy-1.json").is_file()

    with sqlite3.connect(seeded["schedulerDb"]) as conn:
        with pytest.raises(sqlite3.IntegrityError, match="NATIVE_TARGET_HEALTH_HANDOFF"):
            conn.execute(
                "INSERT INTO backup_target_health(target_id, status, checked_at, detail) VALUES ('x', 'ok', '2026-01-01T00:00:00Z', NULL)"
            )


def test_main_orchestrates_all_eight_phases_and_writes_report(tmp_path: Path) -> None:
    bins = tmp_path / "bin"
    static = tmp_path / "static"
    bins.mkdir()
    (static / "ui").mkdir(parents=True)
    (static / "ui" / "index.html").write_text("<html></html>", encoding="utf-8")
    for stem in ("deepseekd", "deepseek-gateway", "control-inventory-import", "control-domain-promotion"):
        (bins / verifier._executable_name(stem, windows=False)).write_text("#!/bin/sh\n", encoding="utf-8")

    all_domains = ("policy", "target", *verifier.ADDITIONAL_CONTROL_DOMAINS)
    state: dict[str, Any] = {
        "fence": 0,
        "active_store": "",
        "claimed_stores": set(),
        "domains": {
            dom: {
                "domain": dom,
                "state": "shadow",
                "owner": "python",
                "previousOwner": "python",
                "revision": 1,
                "epoch": 1,
                "fencingToken": 1,
            }
            for dom in all_domains
        },
        "imported": {"policy": False, "target": False},
        "policies": {},
        "targets": {},
        "records": {},
        "operations": {},
        "next_target_seq": 0,
        "mutation_signer_public_key": "",
    }

    class FakeStack:
        def __init__(self, **kwargs: Any) -> None:
            state["fence"] += 1
            state["active_store"] = str(kwargs["go_store_dir"])
            if kwargs.get("mutation_signer_public_key"):
                state["mutation_signer_public_key"] = str(kwargs["mutation_signer_public_key"])
            self.writer_fence = state["fence"]
            self.go_url = "http://127.0.0.1:18090"
            self.gateway_url = "http://127.0.0.1:18000"

        def __enter__(self) -> FakeStack:
            return self

        def __exit__(self, *_args: Any) -> None:
            return None

    def fake_run_cli(binary: Path, args: list[str], **_kwargs: Any) -> dict[str, Any]:
        if binary.name == "control-domain-promotion":
            if "-print-public-key" in args:
                return {"publicKey": "pub-key-1", "signerKeyId": "key-id-1"}
            output_path = Path(args[args.index("-output") + 1])
            promo_doc = {"schema": "control-domain-promotion-v1", "signerKeyId": "key-id-1", "signature": "sig"}
            output_path.write_text(json.dumps(promo_doc, separators=(",", ":")), encoding="utf-8")
            return {"artifactDigest": "a" * 64, "signerKeyId": "key-id-1"}
        if binary.name == "control-inventory-import":
            manifest = json.loads(Path(args[args.index("-manifest") + 1]).read_text(encoding="utf-8"))
            dom = manifest["domain"]
            state["imported"][dom] = True
            if dom == "policy":
                state["policies"]["p-legacy-1"] = {"policyId": "p-legacy-1", "policyRevision": 2, "enabled": False}
            else:
                state["targets"]["t-legacy-1"] = {"targetId": "t-legacy-1", "kind": "s3"}
            return {
                "domain": dom,
                "transferId": manifest["transferId"],
                "manifestDigest": manifest["manifestDigest"],
                "sourceDigest": manifest["sourceDigest"],
                "imported": len(manifest["rows"]),
            }
        raise AssertionError(f"unexpected CLI binary: {binary}")

    def fake_http(
        url: str,
        *,
        method: str = "GET",
        host: str | None = None,
        token: str | None = None,
        payload: Any | None = None,
        raw_body: bytes | None = None,
        timeout: float = 10.0,
    ) -> tuple[int, dict[str, str], str]:
        _ = timeout
        is_internal = ":18090/" in url
        path_part = url.split(":18090", 1)[1] if is_internal else url.split(":18000", 1)[1]
        if is_internal:
            if not token or token.startswith("wrong-"):
                return 401, {}, json.dumps({"error": "INTERNAL_API_UNAUTHORIZED"})
            if path_part.startswith("/internal/cutover/status?domain="):
                dom = path_part.split("=", 1)[1]
                return 200, {}, json.dumps(state["domains"][dom])
            if path_part == "/internal/authority/claim":
                claimed_stores: set[str] = state["claimed_stores"]
                active = str(state["active_store"])
                already = active in claimed_stores
                claimed_stores.add(active)
                return 200, {}, json.dumps({"head": {"generation": 1}, "advanced": not already})
            if path_part == "/internal/action/dispatch":
                assert isinstance(payload, dict) and payload.get("kind") == "ExecuteRepair"
                return 409, {}, json.dumps({"error": "FENCE_MISMATCH"})
            if path_part == "/internal/cutover/transition":
                req: dict[str, Any] = json.loads(raw_body.decode("utf-8")) if raw_body is not None else dict(payload or {})
                dom = req["Domain"]
                cur = state["domains"][dom]
                tid = req["TransferID"]
                history = state.setdefault("transitions", {})
                if (dom, tid) in history:
                    if history[(dom, tid)]["to"] != req["To"]:
                        return 409, {}, json.dumps({"error": "CUTOVER_REPLAY_CONFLICT"})
                    return 200, {}, json.dumps(cur)
                if req["ExpectedRevision"] != cur["revision"]:
                    return 409, {}, json.dumps({"error": "REVISION_CONFLICT"})
                if req["ExpectedEpoch"] != cur["epoch"]:
                    return 409, {}, json.dumps({"error": "STALE_EXECUTION_EPOCH"})
                if req["FencingToken"] != cur["fencingToken"]:
                    return 409, {}, json.dumps({"error": "STALE_CUTOVER_FENCE"})
                if req["To"] == "go_authoritative" and "promotion" not in req:
                    return 409, {}, json.dumps({"error": "PROMOTION_ARTIFACT_INVALID"})
                nxt = {
                    "domain": dom,
                    "state": req["To"],
                    "revision": cur["revision"] + 1,
                    "epoch": cur["epoch"] + 1,
                    "fencingToken": cur["fencingToken"] + 1,
                    "previousOwner": cur["owner"],
                    "owner": "go" if req["To"] == "go_authoritative" else "python",
                    "transferId": tid,
                }
                state["domains"][dom] = nxt
                history[(dom, tid)] = {"to": req["To"]}
                return 200, {}, json.dumps(nxt)
            if path_part == "/internal/shadow/snapshot":
                return 200, {}, json.dumps({"schemaVersion": 16, "records": list(state["records"].values())})
            if path_part == "/internal/mutation/apply":
                assert raw_body is not None
                doc = json.loads(raw_body.decode("utf-8"))
                dom = doc["domain"]
                if dom in verifier.FENCED_ADDITIONAL_DOMAINS:
                    return 409, {}, json.dumps({"error": "MUTATION_REQUEST_DOMAIN_FENCED"})
                cur = state["domains"][dom]
                if cur["state"] != "go_authoritative":
                    return 409, {}, json.dumps({"error": "CUTOVER_NOT_AUTHORIZED"})
                try:
                    verify_mutation_request_v2_document(
                        raw_body,
                        MutationRequestContext(
                            now=datetime.now(timezone.utc),
                            signer_public_key=state["mutation_signer_public_key"],
                            signer_key_id=doc["signerKeyId"],
                            expected_domain=dom,
                            expected_operation="apply-mutation",
                            expected_runtime="go",
                            expected_mode="shadow",
                            expected_fleet_id=verifier.FLEET_ID,
                            expected_environment=verifier.ENVIRONMENT,
                            expected_role="control-plane",
                            current_fencing_token=cur["fencingToken"],
                            live_epoch=cur["epoch"],
                            seen_request_ids=frozenset(),
                            seen_nonces=frozenset(),
                            seen_operation_digests={},
                        ),
                    )
                except MutationRequestError as exc:
                    return 409, {}, json.dumps({"error": str(exc)})
                op_id = doc["operationId"]
                existing_op = state["operations"].get(op_id)
                if existing_op is not None:
                    if existing_op["domain"] != dom or existing_op["payloadDigest"] != doc["payloadDigest"]:
                        return 409, {}, json.dumps({"error": "MUTATION_REQUEST_REPLAY_CONFLICT"})
                    return 200, {}, json.dumps({**existing_op["result"], "status": "ALREADY_APPLIED"})
                pay = doc["payload"]
                state["records"][(dom, pay["recordId"])] = {
                    "domain": dom,
                    "id": pay["recordId"],
                    "revision": pay["revision"],
                    "state": pay["state"],
                    "payload": pay["recordPayload"],
                }
                res = {
                    "status": "APPLIED",
                    "operationId": op_id,
                    "requestId": doc["requestId"],
                    "domain": dom,
                    "payloadDigest": doc["payloadDigest"],
                    "requestDigest": doc["digest"],
                }
                state["operations"][op_id] = {"domain": dom, "payloadDigest": doc["payloadDigest"], "result": res}
                return 200, {}, json.dumps(res)

        # Public gateway routes
        if host == "evil.example":
            return 403, {}, json.dumps({"error": "Host not allowed"})
        if not token or token.startswith("wrong-"):
            return 401, {}, json.dumps({"error": "Auth required"})
        if path_part == "/api/config":
            current_version = (Path(__file__).resolve().parents[1] / "VERSION").read_text(encoding="utf-8").strip()
            return 200, {}, json.dumps({"version": current_version, "models": ["deepseek-v4-pro", "deepseek-v4-flash"]})
        if path_part == "/api/control/status":
            return 200, {}, json.dumps({"ok": True, "mode": "authoritative", "mutationAuthority": "go", "productionMutation": True})
        if path_part == "/api/a2a":
            return 200, {}, json.dumps({"ok": True, "a2a": {"enabled": True}})
        if path_part.startswith("/api/cutover/status?domain="):
            dom = path_part.split("=", 1)[1]
            return 200, {}, json.dumps(state["domains"][dom])
        if path_part.startswith("/api/workspace/backup-policies"):
            if state["domains"]["policy"]["owner"] != "go":
                return 503, {}, json.dumps({"code": "GO_CONTROL_NOT_AUTHORITATIVE"})
            if path_part == "/api/workspace/backup-policies":
                if method == "GET":
                    return 200, {}, json.dumps({"policies": list(state["policies"].values()), "nextRuns": {}})
                if method == "POST":
                    body_dict: dict[str, Any] = dict(payload or {})
                    pid = str(body_dict["policyId"])
                    if pid in state["policies"]:
                        return 409, {}, json.dumps({"code": "invalid_request"})
                    doc = {**body_dict, "policyRevision": 1}
                    state["policies"][pid] = doc
                    return 200, {}, json.dumps(doc)
            pid = path_part.rsplit("/", 1)[1]
            if pid not in state["policies"]:
                return 404, {}, json.dumps({"code": "not_found"})
            if method == "PATCH":
                patch_dict: dict[str, Any] = dict(payload or {})
                doc = {**state["policies"][pid], **patch_dict, "policyRevision": state["policies"][pid]["policyRevision"] + 1}
                state["policies"][pid] = doc
                return 200, {}, json.dumps(doc)
            if method == "DELETE":
                del state["policies"][pid]
                return 200, {}, json.dumps({"deleted": True, "policyId": pid})
        if path_part.startswith("/api/workspace/backup-targets"):
            if state["domains"]["target"]["owner"] != "go":
                return 503, {}, json.dumps({"code": "GO_CONTROL_NOT_AUTHORITATIVE"})
            if path_part == "/api/workspace/backup-targets":
                if method == "GET":
                    return 200, {}, json.dumps({"targets": list(state["targets"].values()), "health": [{}, {}]})
                if method == "POST":
                    state["next_target_seq"] += 1
                    tid = f"target_{state['next_target_seq']}"
                    doc = {"targetId": tid, "kind": "filesystem", "drainState": "active"}
                    state["targets"][tid] = doc
                    return 200, {}, json.dumps(doc)
            parts = path_part.removeprefix("/api/workspace/backup-targets/").split("/")
            tid = parts[0]
            if tid not in state["targets"]:
                return 404, {}, json.dumps({"code": "not_found"})
            if len(parts) == 1 and method == "DELETE":
                del state["targets"][tid]
                return 200, {}, json.dumps({"deleted": True, "targetId": tid})
            if len(parts) == 2 and parts[1] == "probe":
                return 200, {}, json.dumps({"targetId": tid, "ready": True, "status": "ok"})
            if len(parts) == 2 and parts[1] == "adopt":
                return 200, {}, json.dumps({"targetId": tid, "adopted": True})
            if len(parts) == 2 and parts[1] == "activate":
                return 200, {}, json.dumps({**state["targets"][tid], "drainState": "active"})
        raise AssertionError(f"unexpected HTTP call: {method} {url} host={host}")

    out_path = tmp_path / "out" / "cutover.json"
    with (
        mock.patch.object(
            verifier,
            "_load_source_context",
            return_value={"testedRevision": "abc123", "sourceTreeDirty": False},
        ),
        mock.patch.object(verifier, "_NativeStack", FakeStack),
        mock.patch.object(verifier, "_run_cli", side_effect=fake_run_cli),
        mock.patch.object(verifier, "_http_request", side_effect=fake_http),
    ):
        rc = verifier.main(
            [
                "--binaries-dir",
                str(bins),
                "--static-dir",
                str(static),
                "--domains",
                "policy,target",
                "--include-all-control-domains",
                "--posix",
                "--out",
                str(out_path),
            ]
        )

    assert rc == 0
    report = json.loads(out_path.read_text(encoding="utf-8"))
    assert report["schema"] == verifier.REPORT_SCHEMA
    assert report["status"] == "PASS"
    assert set(report["domains"]) == {"policy", "target"}
    for dom in ("policy", "target"):
        dom_report = report["domains"][dom]
        assert dom_report["status"] == "PASS"
        assert dom_report["imported"]["imported"] == 1
        assert dom_report["rollback"]["state"] == "shadow"
        assert dom_report["rollback"]["owner"] == "python"
        assert dom_report["rollback"]["previousOwner"] == "go"
        assert len(dom_report["writerFences"]) == 4
        assert dom_report["writerFences"] == sorted(set(dom_report["writerFences"]))
    additional = report["additionalControlDomains"]
    assert additional["status"] == "PASS"
    assert additional["publicSurface"]["unauthenticatedRefused"] is True
    assert additional["publicSurface"]["controlStatusAuthority"] == "go"
    assert len(additional["writerFences"]) == 3
    assert additional["writerFences"] == sorted(set(additional["writerFences"]))
    assert set(additional["domains"]) == set(verifier.ADDITIONAL_CONTROL_DOMAINS)
    for dom in verifier.ADDITIONAL_CONTROL_DOMAINS:
        entry = additional["domains"][dom]
        assert entry["rollback"]["state"] == "shadow"
        assert entry["rollback"]["owner"] == "python"
        assert entry["rollback"]["previousOwner"] == "go"
        if dom in verifier.FENCED_ADDITIONAL_DOMAINS:
            assert entry["fencedDomainRefused"] is True
            assert entry["unfencedDispatchRefused"] is True
        else:
            assert entry["persistedAfterRestart"] is True
            assert entry["postRollbackApplyRefused"] is True
            assert entry["mutation"]["replayIdempotent"] is True
            assert entry["mutation"]["conflictRefused"] is True
            assert entry["mutation"]["staleEpochRefused"] is True
            assert entry["mutation"]["tamperedSignatureRefused"] is True


def test_main_fails_closed_when_binaries_or_domains_are_invalid(tmp_path: Path) -> None:
    bins = tmp_path / "empty-bin"
    static = tmp_path / "static"
    bins.mkdir()
    (static / "ui").mkdir(parents=True)
    (static / "ui" / "index.html").write_text("<html></html>", encoding="utf-8")
    out_path = tmp_path / "out.json"

    assert (
        verifier.main(["--binaries-dir", str(bins), "--static-dir", str(static), "--posix", "--out", str(out_path)])
        == 1
    )
    assert (
        verifier.main(
            [
                "--binaries-dir",
                str(bins),
                "--static-dir",
                str(static),
                "--domains",
                "unknown_domain",
                "--posix",
                "--out",
                str(out_path),
            ]
        )
        == 1
    )
    assert not out_path.exists()


def test_sign_control_mutation_v2_matches_v32_contract_and_pure_rfc8032() -> None:
    import base64

    seed = bytes.fromhex("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
    _, pub_b64, key_id = verifier._derive_ed25519_signer(seed)
    assert verifier._b64url_nopad(verifier._ed25519_public_from_seed_pure(seed)) == pub_b64
    assert key_id.startswith("ctrl-signer-")

    doc, raw = verifier._sign_control_mutation_v2(
        seed=seed,
        public_key=pub_b64,
        domain="risk",
        action_id="act-risk-1",
        execution_epoch=4,
        revision=3,
        fencing_token=3,
        operation_id="a" * 64,
        request_id="b" * 64,
        nonce="c" * 64,
        record_id="rec-risk-1",
        record_revision=1,
        state="ACTIVE",
        record_payload={"domain": "risk", "kind": "cutover-verify", "seq": 1},
    )
    verified = verify_mutation_request_v2_document(
        raw,
        MutationRequestContext(
            now=datetime.now(timezone.utc),
            signer_public_key=pub_b64,
            signer_key_id=key_id,
            expected_domain="risk",
            expected_operation="apply-mutation",
            expected_runtime="go",
            expected_mode="shadow",
            expected_fleet_id=verifier.FLEET_ID,
            expected_environment=verifier.ENVIRONMENT,
            expected_role="control-plane",
            current_fencing_token=3,
            live_epoch=3,
            seen_request_ids=frozenset(),
            seen_nonces=frozenset(),
            seen_operation_digests={},
        ),
    )
    assert verified == doc

    # Verify pure-Python RFC 8032 signature matches cryptography verification and tamper fails.
    pub_raw = base64.urlsafe_b64decode(pub_b64 + "=" * (-len(pub_b64) % 4))
    unsigned = {k: v for k, v in doc.items() if k != "signature"}
    msg = verifier.MUTATION_V2_SIGNATURE_DOMAIN + verifier._canonical_signing_json(unsigned)
    pure_sig = verifier._ed25519_sign_pure(seed, msg)
    Ed25519PublicKey.from_public_bytes(pub_raw).verify(pure_sig, msg)
    assert verifier._b64url_nopad(pure_sig) == doc["signature"]

    tampered = dict(doc)
    tampered["signature"] = ("A" if doc["signature"][0] != "A" else "B") + doc["signature"][1:]
    with pytest.raises(MutationRequestError, match="MUTATION_REQUEST_SIGNATURE_INVALID"):
        verify_mutation_request_v2_document(
            verifier._canonical_signing_json(tampered),
            MutationRequestContext(
                now=datetime.now(timezone.utc),
                signer_public_key=pub_b64,
                signer_key_id=key_id,
                expected_domain="risk",
                expected_operation="apply-mutation",
                expected_runtime="go",
                expected_mode="shadow",
                expected_fleet_id=verifier.FLEET_ID,
                expected_environment=verifier.ENVIRONMENT,
                expected_role="control-plane",
                current_fencing_token=3,
                live_epoch=3,
                seen_request_ids=frozenset(),
                seen_nonces=frozenset(),
                seen_operation_digests={},
            ),
        )
