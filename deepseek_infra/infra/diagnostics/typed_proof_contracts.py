"""Typed proof contracts for the offline evidence gate.

The Python backup / resilience / federation engine that originally owned these five
typed proof payloads was retired in Wave 2 (archive tag ``archive/python-oracle-v5.0.0``).
Signature verification (Ed25519 document, ingress-grant, attestation) is now owned by
the Rust ``deepseek-proof`` / ``deepseek-federation`` crates, which replay the frozen
``compat/native-runtime`` vectors in their own tests. This module keeps what the
release evidence gate still needs from Python, without any engine import:

* the frozen ``schema`` constant and ``*_CHECKS`` tuple for each typed proof;
* the object shape every consumer reads (required top-level keys and the nested
  documents that must be objects);
* the canonical ``proofDigest`` binding, recomputed independently here so a payload
  whose body was edited after signing fails closed even before Rust sees it.

After the structural checks, the released validator verifies historical proof
semantics in isolation. Current native evidence has a separate producer.
"""

from __future__ import annotations

import hashlib
import json
import math
from collections.abc import Iterable
from functools import lru_cache
from subprocess import SubprocessError
from typing import Any

# ── Canonical JSON ─────────────────────────────────────────────────────────


def canonical_json_bytes(value: Any) -> bytes:
    """Sort-keyed, compact, UTF-8 JSON with non-finite numbers rejected.

    Mirrors the 4.8.0 ``federation_identity.canonical_federation_json`` domain so the
    frozen ``proofDigest`` values stay byte-identical.
    """
    return json.dumps(_normalize(value), ensure_ascii=False, sort_keys=True, separators=(",", ":"), allow_nan=False).encode("utf-8")


def _normalize(value: Any) -> Any:
    kind = type(value)
    if value is None or kind in {str, bool, int}:
        return value
    if kind is float:
        if not math.isfinite(value):
            raise ValueError("non-finite float")
        return value
    if kind is list:
        return [_normalize(item) for item in value]
    if kind is dict:
        for key in value:
            if type(key) is not str:
                raise ValueError("non-string object key")
        return {key: _normalize(item) for key, item in value.items()}
    raise ValueError(f"non-JSON value: {kind.__name__}")


def _typed_digest(proof: dict[str, Any]) -> str:
    body = {key: value for key, value in proof.items() if key != "proofDigest"}
    return "sha256:" + hashlib.sha256(canonical_json_bytes(body)).hexdigest()



@lru_cache(maxsize=32)
def _validate_released_proof(module: str, validator: str, payload: bytes) -> tuple[str, ...]:
    from scripts.archived_workspace_oracle import run_source

    try:
        result = run_source(
            """
import importlib, json, sys
module, validator = sys.argv[1:]
legacy = importlib.import_module("deepseek_infra.infra.workspace." + module)
print(json.dumps(getattr(legacy, validator)(json.load(sys.stdin))))
""",
            [module, validator],
            stdin=payload.decode("utf-8"),
        )
        if result.returncode == 0:
            errors = json.loads(result.stdout)
            if isinstance(errors, list) and all(isinstance(error, str) for error in errors):
                return tuple(errors)
    except (OSError, ValueError, SubprocessError):
        pass
    return ("archived-proof-validation-unavailable",)


# ── Federation trust proof ─────────────────────────────────────────────────

FEDERATION_TRUST_PROOF_SCHEMA = "federation-trust-proof-v1"
FEDERATION_TRUST_PROOF_CHECKS = (
    "fleetIdentityUsesDedicatedFederationSigningKey",
    "federationKeyIsDistinctFromAgeIdentity",
    "federationKeyIsDistinctFromAuthorityIdentity",
    "peerTrustRequiresPinnedRoot",
    "trustOnFirstUseIsRejected",
    "rotatedOnlineSignerRequiresPinnedRootCertificate",
    "revokedFederationSignerIsRejected",
    "federationReadinessSignatureIsVerified",
    "readinessAttestationBindsFullCanonicalPayload",
    "readinessSequenceReplayIsRejected",
    "expiredReadinessAttestationIsRejected",
    "futureReadinessAttestationBeyondSkewIsRejected",
    "challengeResponseBindsBothFleetIds",
    "challengeNonceReplayIsRejected",
    "federationTrustProofIsSemanticallyValidated",
)
_TRUST_OBJECTS = (
    "ageRecipients",
    "authorityIdentityDigests",
    "readinessHighWater",
    "challenge",
    "challengeResponse",
    "readinessAttestation",
    "sourceFleetIdentity",
    "destinationFleetIdentity",
    "sourcePeerTrust",
    "destinationPeerTrust",
    "sourceSignerTrust",
    "destinationSignerTrust",
    "revokedDestinationSignerTrust",
)


def validate_federation_trust_proof(value: Any) -> list[str]:
    errors = _validate_typed(value, FEDERATION_TRUST_PROOF_SCHEMA, _TRUST_OBJECTS)
    return errors or list(_validate_released_proof("federation_trust_proof", "validate_federation_trust_proof", canonical_json_bytes(value)))


# ── Federated replica proof ────────────────────────────────────────────────

FEDERATED_REPLICA_PROOF_SCHEMA = "federated-replica-proof-v1"
FEDERATED_REPLICA_PROOF_CHECKS = (
    "ingressGrantIsReceiverSigned",
    "ingressGrantBindsSourceFleet",
    "ingressGrantBindsDestinationFleet",
    "ingressGrantBindsBackupId",
    "ingressGrantBindsObjectSetDigest",
    "ingressGrantBindsTransferId",
    "expiredIngressGrantCannotWrite",
    "ingressGrantCannotEscapeObjectPrefix",
    "ingressGrantCannotExceedMaxBytes",
    "sameTransferIdSameDigestIsIdempotent",
    "sameTransferIdDifferentDigestFailsClosed",
    "receiverRestartResumesExistingTransfer",
    "federatedReplicaUsesExistingObjectSetV1",
    "federatedReplicaCreatesReceiptV4",
    "federatedReplicaCreatesCommitV4",
    "federatedReplicaAttestationBindsReceiptDigest",
    "federatedReplicaAttestationBindsCommitDigest",
    "federatedReplicaAttestationBindsObjectSetDigest",
    "remoteCopyRecordedOnlyAfterAttestationVerification",
    "federatedCopyDoesNotReduceLocalMinCommittedCopies",
    "federatedCopyDoesNotReduceLocalMinFailureDomains",
    "federatedCopyCannotAuthorizePrimaryPromotion",
    "federatedTransferNeverDeletesLocalReplica",
    "peerFailureDomainIsCheckedAgainstPinnedMetadata",
    "replayedIngressGrantFailsClosed",
    "tamperedReplicaAttestationFailsClosed",
    "objectSetV1WireFormatUnchanged",
    "receiptV4Unchanged",
    "commitV4Unchanged",
    "fastCdcV3Unchanged",
    "randomizedAgeUnchanged",
    "federatedReplicaProofIsSemanticallyValidated",
)
_REPLICA_OBJECTS = (
    "receiverTransfer",
    "senderTransfer",
    "ingressGrant",
    "objectSetDeclaration",
    "sourceReceipt",
    "replicaAttestation",
    "acceptedReplicaRecord",
    "federatedCopyRecord",
    "localDurabilityBefore",
    "localDurabilityAfter",
    "federatedDurabilityStatus",
    "wireContracts",
    "peerTrustRecord",
    "destinationFleetIdentity",
)
_REPLICA_B64_FIELDS = ("remoteReceiptBytesBase64", "remoteCommitBytesBase64")


def validate_federated_replica_proof(value: Any) -> list[str]:
    errors = _validate_typed(value, FEDERATED_REPLICA_PROOF_SCHEMA, _REPLICA_OBJECTS)
    if errors or not isinstance(value, dict):
        return errors
    for field in _REPLICA_B64_FIELDS:
        raw = value.get(field)
        if not isinstance(raw, str) or not raw:
            errors.append(f"invalid-{_kebab(field)}")
    return errors or list(_validate_released_proof("federated_replica_proof", "validate_federated_replica_proof", canonical_json_bytes(value)))


# ── Federated DR proof ─────────────────────────────────────────────────────

FEDERATED_DR_PROOF_SCHEMA = "federated-dr-proof-v1"
FEDERATED_DR_PROOF_CHECKS = (
    "coldCustodyCannotClaimRecoveryReady",
    "recoveryCapablePeerRequiresPreprovisionedAgeIdentity",
    "agePrivateIdentityNeverCrossesFederationBoundary",
    "federatedDrDrillUsesProductionRestore",
    "federatedDrProofBindsTransferId",
    "federatedDrProofBindsBackupId",
    "federatedDrProofBindsObjectSetDigest",
    "federatedDrProofBindsRemoteReceiptAndCommit",
    "federatedDrProofRequiresCleanupSuccess",
    "federatedDrProofIsSemanticallyValidated",
)
_DR_OBJECTS = (
    "senderTransfer",
    "acceptedReplicaRecord",
    "drAttestation",
    "acceptedDrRecord",
    "recoveryCapability",
    "productionRestoreResult",
    "peerTrustRecord",
    "sourceFleetIdentity",
    "destinationFleetIdentity",
)


def validate_federated_dr_proof(value: Any) -> list[str]:
    errors = _validate_typed(value, FEDERATED_DR_PROOF_SCHEMA, _DR_OBJECTS)
    return errors or list(_validate_released_proof("federated_dr_proof", "validate_federated_dr_proof", canonical_json_bytes(value)))


# ── Federation runtime (real two-fleet four-MinIO) proof ────────────────────

FEDERATION_RUNTIME_PROOF_SCHEMA = "federation-runtime-e2e-proof-v1"
FEDERATION_RUNTIME_PROOF_CHECKS = (
    "realTwoFleetFourMinioReplicationE2E",
    "realReceiverProcessSigkillResumesTransfer",
    "realReceiverRestartDoesNotDuplicateCommit",
    "revokedPeerCannotStartTransfer",
    "fleetProcessesUseDistinctStorageCredentials",
)
_RUNTIME_OBJECTS = ("dr", "failClosed", "storagePrincipalIsolation", "transferRecovery", "minioTopology", "fleetProcesses")
_RUNTIME_PROCESS_ROLES = ("source", "receiverBefore", "receiverAfter")
_RUNTIME_FAIL_CLOSED = ("replayedIngressGrant", "revokedPeer", "tamperedReplicaAttestation")


def validate_federation_runtime_proof(value: Any) -> list[str]:
    errors = _validate_typed(value, FEDERATION_RUNTIME_PROOF_SCHEMA, _RUNTIME_OBJECTS)
    if errors or not isinstance(value, dict):
        return errors
    processes = value["fleetProcesses"]
    for role in _RUNTIME_PROCESS_ROLES:
        if not isinstance(processes.get(role), dict):
            errors.append(f"fleet-process-{_kebab(role)}-must-be-object")
    if value["dr"] and value["dr"].get("schema") != "federated-dr-drill-attestation-v1":
        errors.append("dr-attestation-schema-mismatch")
    for field in _RUNTIME_FAIL_CLOSED:
        if not str(value["failClosed"].get(field) or ""):
            errors.append(f"fail-closed-{_kebab(field)}-not-observed")
    return errors or list(_validate_released_proof("federation_runtime_proof", "validate_federation_runtime_proof", canonical_json_bytes(value)))


# ── Predictive planning proof ──────────────────────────────────────────────

PREDICTIVE_PLANNING_PROOF_SCHEMA = "predictive-planning-proof-v1"
CORE_PREDICTIVE_PROOF_CHECKS = (
    "realCapacityChangesDriveForecast",
    "realMinioInventoryUnchangedByWhatIf",
    "predictiveProofBindsCapacityObservationSet",
    "predictiveProofBindsForecastRecord",
    "predictiveProofBindsForecastBacktest",
    "predictiveProofBindsFreshStateBundle",
    "predictiveProofBindsPreAndPostState",
    "predictiveProofRejectsSelfReportedZeroMutation",
)
PROMOTED_PREDICTIVE_CLAIM_CHECKS = (
    "capacityForecastUsesDurableObservations",
    "forecastBacktestErrorIsPersisted",
    "costModelUsesVersionedPriceCatalog",
    "optimizerNeverReducesMinCommittedCopies",
    "optimizerNeverReducesMinFailureDomains",
    "whatIfProducesNoStorageWrites",
    "whatIfProducesNoStorageDeletes",
    "whatIfDoesNotMutateAuthority",
    "whatIfDoesNotMutateActionJournal",
    "whatIfBindsObservedFleetSnapshot",
    "whatIfIncludesRunningEffects",
    "whatIfIncludesMaintenanceWindows",
    "optimizationProofBindsForecastDigest",
    "optimizationProofBindsPriceCatalogDigest",
    "optimizationProofBindsAuthorityHead",
    "optimizationProofRecomputesSafetyConstraints",
)
PREDICTIVE_PLANNING_PROOF_CHECKS = CORE_PREDICTIVE_PROOF_CHECKS + PROMOTED_PREDICTIVE_CLAIM_CHECKS
_PREDICTIVE_OBJECTS = (
    "sourceSnapshot",
    "forecastRecord",
    "freshStateBundle",
    "priceCatalog",
    "candidatePlan",
    "simulation",
    "whatIfResult",
)
# Arrays (not objects) in the predictive proof.
_PREDICTIVE_LISTS = ("capacityObservations", "forecastBacktests")


def validate_predictive_planning_proof(value: Any) -> list[str]:
    errors = _validate_typed(value, PREDICTIVE_PLANNING_PROOF_SCHEMA, _PREDICTIVE_OBJECTS, digest_prefix="")
    if errors or not isinstance(value, dict):
        return errors
    for field in _PREDICTIVE_LISTS:
        if not isinstance(value.get(field), list):
            errors.append(f"invalid-{_kebab(field)}")
    return errors or list(_validate_released_proof("resilience_predictive_proof", "validate_predictive_planning_proof", canonical_json_bytes(value)))


# ── Shared validator ───────────────────────────────────────────────────────

_SHA256_PREFIXED = "sha256:"


def _kebab(field: str) -> str:
    out: list[str] = []
    for index, char in enumerate(field):
        if char.isupper() and index:
            out.append("-")
        out.append(char.lower())
    return "".join(out)


def _validate_typed(value: Any, schema: str, required_objects: Iterable[str], *, digest_prefix: str = _SHA256_PREFIXED) -> list[str]:
    if not isinstance(value, dict):
        return ["proof-must-be-object"]
    errors: list[str] = []
    if value.get("schema") != schema:
        errors.append(f"schema-mismatch:{value.get('schema')!r}")
    for field in required_objects:
        if not isinstance(value.get(field), dict):
            errors.append(f"invalid-{_kebab(field)}")
    declared = value.get("proofDigest")
    if not isinstance(declared, str) or not declared.startswith(digest_prefix) or len(declared) != len(digest_prefix) + 64:
        errors.append("invalid-proofDigest")
    else:
        try:
            recomputed = digest_prefix + _typed_digest(value)[len(_SHA256_PREFIXED):]
        except (TypeError, ValueError, UnicodeEncodeError) as exc:
            errors.append(f"proof-digest-not-computable:{type(exc).__name__}")
        else:
            if recomputed != declared:
                errors.append("proof-digest-mismatch")
    return errors
