"""Single source of truth for release Evidence ownership and release tier."""

from __future__ import annotations

from dataclasses import dataclass
from typing import Literal

EvidenceTier = Literal["candidate", "exact-merge", "optional"]
EvidencePayloadKind = Literal["report", "proof"]


@dataclass(frozen=True)
class EvidenceSpec:
    path_template: str
    producer: str
    tier: EvidenceTier
    required_for_ga: bool = True
    payload_kind: EvidencePayloadKind = "report"
    scenario: str | None = None
    required_checks: tuple[str, ...] = ()

    def path(self, version: str) -> str:
        return self.path_template.format(version=version)


FEDERATION_TRUST_REQUIRED_CHECKS = (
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
FEDERATED_REPLICA_REQUIRED_CHECKS = (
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
FEDERATED_DR_REQUIRED_CHECKS = (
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
FEDERATION_RUNTIME_REQUIRED_CHECKS = (
    "realTwoFleetFourMinioReplicationE2E",
    "realReceiverProcessSigkillResumesTransfer",
    "realReceiverRestartDoesNotDuplicateCommit",
    "revokedPeerCannotStartTransfer",
    "fleetProcessesUseDistinctStorageCredentials",
)


WAVE2_EVIDENCE_REVISIONS = frozenset({
    "e2359f878dd85161a9e879a944ef99ccfa8ed05a",
    "7f85d5e39e60e5500e88adc9f27ff1a37041f26f",
    "dcd5ebb832c292826de83fdc49228e1b3ee66085",
})
RETIRED_PRODUCERS = frozenset({"release-readiness", "frontend-browser", "hybrid-runtime-e2e"})
RETIRED_EVALS = frozenset({"skills", "media", "browser", "automation"})

ARCHIVED_RELEASE_REVISION = "ebd3b5be296cc03719e2e28da290c56c6242f5e1"
ARCHIVED_PYTHON_PRODUCERS = frozenset({
    "packed-delta-s3-e2e",
    "object-set-s3-e2e",
    "recovery-fault-evidence",
    "replica-healing-s3-e2e",
    "storage-control-plane-minio-e2e",
})


HISTORICAL_EVIDENCE_SPECS = (
    EvidenceSpec("docs/evidence/headless-mcp-bridge.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/a2a-external-peer.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/ga-v{version}.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/workspace-v{version}.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/edge-router-v{version}.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/media-v{version}.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/browser-v{version}.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/automation-v{version}.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/skills-v{version}.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/skills-ui-v{version}.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/skill-builder-v{version}.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/skill-packs-v{version}.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/skill-eval-dashboard-v{version}.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/skill-versioning-v{version}.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/skill-analytics-v{version}.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/skill-security-v{version}.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/skill-catalog-v{version}.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/context-taint-v{version}.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/semantic-cache-onnx-v{version}.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/upgrade-rollback-v{version}.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/protocol-contract-v{version}.json", "release-readiness", "candidate"),
    EvidenceSpec("docs/evidence/frontend-bundle-v{version}.json", "frontend", "candidate"),
    EvidenceSpec("docs/evidence/frontend-browser-v{version}.json", "frontend-browser", "candidate"),
    EvidenceSpec("evals/reports/latest.json", "eval", "candidate"),
    EvidenceSpec("evals/reports/agent-latest.json", "eval", "candidate"),
    EvidenceSpec("evals/reports/baseline-compare-latest.json", "eval", "candidate"),
    EvidenceSpec("evals/reports/security-latest.json", "eval", "candidate"),
    EvidenceSpec("evals/reports/skills-v{version}.json", "eval", "candidate"),
    EvidenceSpec("evals/reports/media-v{version}.json", "eval", "candidate"),
    EvidenceSpec("evals/reports/browser-v{version}.json", "eval", "candidate"),
    EvidenceSpec("evals/reports/automation-v{version}.json", "eval", "candidate"),
    EvidenceSpec("docs/evidence/rust-sidecar-image-v{version}.json", "rust-docker", "exact-merge"),
    EvidenceSpec("docs/evidence/hybrid-runtime-e2e-v{version}.json", "hybrid-runtime-e2e", "exact-merge"),
    EvidenceSpec("docs/evidence/gateway-request-parity-v{version}.json", "gateway-request-parity", "exact-merge"),
    EvidenceSpec("docs/evidence/mcp-protocol-parity-v{version}.json", "mcp-protocol-parity", "exact-merge"),
    EvidenceSpec("docs/evidence/rag-parity-v{version}.json", "rag-parity", "exact-merge"),
    EvidenceSpec(
        "docs/evidence/rag-document-preparation-parity-v{version}.json",
        "rag-document-preparation-parity",
        "exact-merge",
    ),
    EvidenceSpec("docs/evidence/rag-vector-binary-parity-v{version}.json", "rag-vector-binary-parity", "exact-merge"),
    EvidenceSpec("docs/evidence/rust-coverage-v{version}.json", "rust-coverage", "exact-merge"),
    EvidenceSpec("docs/evidence/rust-sidecar-performance-v{version}.json", "rust-sidecar-performance", "exact-merge"),
    EvidenceSpec("docs/evidence/native-s3-provider-recovery-v{version}.json", "native-s3-transport", "exact-merge"),

    # Historical producers are replayed on the archive ref. Retain the old tier
    # for their reports, while current packages require exact-revision native
    # provider executions. The two suites have separate scenario inventories.
    EvidenceSpec("docs/evidence/packed-delta-s3-v{version}.json", "packed-delta-s3-e2e", "exact-merge", required_for_ga=False),
    EvidenceSpec("docs/evidence/object-set-s3-v{version}.json", "object-set-s3-e2e", "exact-merge", required_for_ga=False),
    EvidenceSpec("docs/evidence/recovery-faults-v{version}.json", "recovery-fault-evidence", "exact-merge", required_for_ga=False),
    EvidenceSpec("docs/evidence/replica-healing-s3-v{version}.json", "replica-healing-s3-e2e", "exact-merge", required_for_ga=False),
    EvidenceSpec(
        "docs/evidence/storage-control-plane-minio-v{version}.json",
        "storage-control-plane-minio-e2e",
        "exact-merge",
        required_for_ga=False,
    ),
    EvidenceSpec(
        "docs/evidence/storage-control-plane-autonomous-proof-v{version}.json",
        "storage-control-plane-minio-e2e",
        "exact-merge",
        required_for_ga=False,
        payload_kind="proof",
        scenario="real-three-minio-autonomous-remediation",
    ),
    EvidenceSpec(
        "docs/evidence/storage-control-plane-predictive-proof-v{version}.json",
        "storage-control-plane-minio-e2e",
        "exact-merge",
        required_for_ga=False,
        payload_kind="proof",
        scenario="real-three-minio-predictive-planning",
        required_checks=(
            "realThreeMinioPredictivePlanningE2E",
            "realCapacityChangesDriveForecast",
            "realMinioInventoryUnchangedByWhatIf",
            "predictiveProofBindsCapacityObservationSet",
            "predictiveProofBindsForecastRecord",
            "predictiveProofBindsForecastBacktest",
            "predictiveProofBindsFreshStateBundle",
            "predictiveProofBindsPreAndPostState",
            "predictiveProofRejectsSelfReportedZeroMutation",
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
        ),
    ),
    EvidenceSpec(
        "docs/evidence/federation-trust-proof-v{version}.json",
        "storage-control-plane-minio-e2e",
        "exact-merge",
        required_for_ga=False,
        payload_kind="proof",
        scenario="real-two-fleet-four-minio-signed-federation-trust",
        required_checks=FEDERATION_TRUST_REQUIRED_CHECKS,
    ),
    EvidenceSpec(
        "docs/evidence/federated-replica-proof-v{version}.json",
        "storage-control-plane-minio-e2e",
        "exact-merge",
        required_for_ga=False,
        payload_kind="proof",
        scenario="real-two-fleet-four-minio-signed-federation-replica",
        required_checks=(*FEDERATED_REPLICA_REQUIRED_CHECKS, *FEDERATION_RUNTIME_REQUIRED_CHECKS),
    ),
    EvidenceSpec(
        "docs/evidence/federated-dr-proof-v{version}.json",
        "storage-control-plane-minio-e2e",
        "exact-merge",
        required_for_ga=False,
        payload_kind="proof",
        scenario="real-two-fleet-four-minio-signed-federation-dr",
        required_checks=FEDERATED_DR_REQUIRED_CHECKS,
    ),
    EvidenceSpec("docs/evidence/python-coverage-stability-v{version}.json", "test", "optional", required_for_ga=False),
)



NATIVE_DOCKER_SPEC = EvidenceSpec("docs/evidence/native-docker-v{version}.json", "docker", "exact-merge")
EVIDENCE_SPECS = (*HISTORICAL_EVIDENCE_SPECS, NATIVE_DOCKER_SPEC)


def _active(spec: EvidenceSpec) -> bool:
    return (
        spec.required_for_ga
        and spec.producer not in RETIRED_PRODUCERS
        and not any(spec.path_template == f"evals/reports/{name}-v{{version}}.json" for name in RETIRED_EVALS)
    )


def evidence_specs(*, required_only: bool = True) -> tuple[EvidenceSpec, ...]:
    if not required_only:
        return EVIDENCE_SPECS
    return tuple(spec for spec in EVIDENCE_SPECS if _active(spec))


def evidence_specs_for_producer(producer: str, *, required_only: bool = True) -> tuple[EvidenceSpec, ...]:
    return tuple(spec for spec in evidence_specs(required_only=required_only) if spec.producer == producer)


def evidence_paths(
    version: str, *, required_only: bool = True, tested_revision: str | None = None,
) -> tuple[str, ...]:
    if required_only and (version, tested_revision) in {
        ("5.0.0", ARCHIVED_RELEASE_REVISION),
        ("4.8.0", "7c0713ccb09484587ca0a3c15dde3847a2af5186"),
    }:
        return tuple(
            spec.path(version)
            for spec in HISTORICAL_EVIDENCE_SPECS
            if spec.producer in ARCHIVED_PYTHON_PRODUCERS
            or (spec.required_for_ga and spec.producer != "native-s3-transport")
        )
    if required_only and version == "5.0.0" and tested_revision in WAVE2_EVIDENCE_REVISIONS:
        return tuple(spec.path(version) for spec in HISTORICAL_EVIDENCE_SPECS if spec.required_for_ga)
    return tuple(spec.path(version) for spec in evidence_specs(required_only=required_only))


def evidence_paths_for_producer(producer: str, version: str, *, required_only: bool = True) -> tuple[str, ...]:
    return tuple(spec.path(version) for spec in evidence_specs_for_producer(producer, required_only=required_only))


def evidence_producers(*, required_only: bool = True) -> tuple[str, ...]:
    return tuple(dict.fromkeys(spec.producer for spec in evidence_specs(required_only=required_only)))


def evidence_spec_by_path(version: str, *, required_only: bool = True) -> dict[str, EvidenceSpec]:
    return {spec.path(version): spec for spec in evidence_specs(required_only=required_only)}
