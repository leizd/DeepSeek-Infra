"""Read and validate the frozen control-authority-v1 handoff format."""
from __future__ import annotations

import hashlib
import json
import re
from typing import Any

from deepseek_infra.core.errors import AppError, ErrorCode


AUTHORITY_SCHEMA = "control-authority-v1"


FORBIDDEN_SECRET_KEY_FRAGMENTS = frozenset(
    {
        "secret",
        "password",
        "passwd",
        "token",
        "apikey",
        "api_key",
        "accesskey",
        "access_key",
        "secretkey",
        "secret_key",
        "privatekey",
        "private_key",
        "ageidentity",
        "age_identity",
        "identity",
        "credential",
        "oauth",
        "bearer",
        "session",
    }
)


ALLOWED_SECRET_ADJACENT_KEYS = frozenset(
    {
        "credentialreference",
        "credential_reference",
        "credentialprovidertype",
    }
)


_TARGET_KEEP_KEYS = frozenset(
    {
        "targetId",
        "kind",
        "region",
        "failureDomain",
        "storageTier",
        "storageTierClass",
        "endpointUrl",
        "endpoint",
        "bucket",
        "prefix",
        "provider",
        "jurisdiction",
        "topologyGeneration",
        "credentialReference",
        "status",
        "drainState",
        "quotaBytes",
        "storageCostPerGibMonth",
        "egressCostPerGib",
    }
)


def _canonical_json(value: Any) -> str:
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))


def _sha256_hex(value: str | bytes) -> str:
    raw = value if isinstance(value, bytes) else value.encode("utf-8")
    return hashlib.sha256(raw).hexdigest()


def _key_is_forbidden(key: str) -> bool:
    normalized = re.sub(r"[^a-z0-9_]", "", str(key).casefold())
    if normalized in ALLOWED_SECRET_ADJACENT_KEYS or normalized in {"credentialreference", "credentialprovider"}:
        return False
    return any(frag in normalized for frag in FORBIDDEN_SECRET_KEY_FRAGMENTS if frag != "credential")


def strip_secrets(value: Any) -> Any:
    """Recursively drop secret-bearing keys; fail closed on nested credential material."""
    if isinstance(value, dict):
        out: dict[str, Any] = {}
        for key, item in value.items():
            key_s = str(key)
            norm = re.sub(r"[^a-z0-9_]", "", key_s.casefold())
            if norm == "credentialreference":
                out[key_s] = str(item) if item is not None else None
                continue
            if norm == "credentialprovider" and isinstance(item, dict):
                provider_type = item.get("type") or item.get("providerType")
                if provider_type is not None:
                    out[key_s] = {"type": str(provider_type)}
                continue
            if _key_is_forbidden(key_s):
                continue
            out[key_s] = strip_secrets(item)
        return out
    if isinstance(value, list):
        return [strip_secrets(item) for item in value]
    return value


def sanitize_target_for_authority(target: dict[str, Any]) -> dict[str, Any]:
    """Target metadata for checkpoints: locator + reference, never credentials."""
    cleaned = strip_secrets(dict(target))
    assert isinstance(cleaned, dict)
    out: dict[str, Any] = {}
    for key, value in cleaned.items():
        if key in _TARGET_KEEP_KEYS or key in {"topologyGeneration", "credentialReference"}:
            out[str(key)] = value
    result = strip_secrets(out)
    assert isinstance(result, dict)
    return result


def sanitize_policy_for_authority(policy: dict[str, Any]) -> dict[str, Any]:
    return strip_secrets(dict(policy)) if isinstance(policy, dict) else {}


def _payload_for_digest(checkpoint: dict[str, Any]) -> dict[str, Any]:
    return {
        key: value
        for key, value in checkpoint.items()
        if key not in {"digest", "previousDigest", "payloadDigest"}
    }


def compute_payload_digest(checkpoint: dict[str, Any]) -> str:
    return _sha256_hex(_canonical_json(_payload_for_digest(checkpoint)))


def compute_checkpoint_digest(checkpoint: dict[str, Any]) -> str:
    envelope = {
        "authorityGeneration": int(checkpoint["authorityGeneration"]),
        "previousDigest": checkpoint.get("previousDigest"),
        "payloadDigest": str(checkpoint["payloadDigest"]),
        "schema": str(checkpoint.get("schema") or AUTHORITY_SCHEMA),
    }
    return _sha256_hex(_canonical_json(envelope))


def verify_authority_checkpoint_integrity(checkpoint: dict[str, Any]) -> None:
    """Validate one checkpoint's schema and digests (not full-history contiguity)."""
    if str(checkpoint.get("schema") or "") != AUTHORITY_SCHEMA:
        raise AppError("control-authority-schema-mismatch", code=ErrorCode.INVALID_REQUEST, status=400)
    gen = int(checkpoint.get("authorityGeneration") or 0)
    if gen < 1:
        raise AppError("control-authority-invalid-generation", code=ErrorCode.INVALID_REQUEST, status=400)
    expected_payload = compute_payload_digest(checkpoint)
    if str(checkpoint.get("payloadDigest") or "") != expected_payload:
        raise AppError(
            f"control-authority-payload-digest-mismatch:{gen}",
            code=ErrorCode.INVALID_REQUEST,
            status=409,
        )
    expected_digest = compute_checkpoint_digest(checkpoint)
    if str(checkpoint.get("digest") or "") != expected_digest:
        raise AppError(
            f"control-authority-digest-mismatch:{gen}",
            code=ErrorCode.INVALID_REQUEST,
            status=409,
        )
