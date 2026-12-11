"""Required real-provider executions for the native S3 CI report."""

from __future__ import annotations

from typing import Any


REPORT_SCHEMA = "native-s3-provider-recovery-e2e-v1"
REQUIRED_CASES = {
    "rust_s3_provider": frozenset({
        "missing_bucket_is_not_evidence_of_a_conditional_write_rejection",
        "rust_moves_and_verifies_payload_on_three_real_providers",
        "real_provider_specific_key_rejection_is_never_reported_as_success",
        "real_provider_reads_fail_closed_on_integrity_and_sink_errors",
        "lost_success_response_is_unknown_even_when_real_minio_committed_bytes",
        "conditional_verified_read_binds_bytes_and_metadata_to_the_observed_object",
        "versioned_verified_read_keeps_the_exact_observed_bytes_after_overwrite",
    }),
    "rust_authorized_storage_provider": frozenset({
        "authorized_storage_put_reaches_real_minio_and_is_durable",
        "takeover_fencing_token_rejects_storage_put_on_real_minio",
        "confirmed_effect_is_not_reused_for_a_different_provider_target",
        "dropped_ack_unknown_effect_reconciles_against_real_minio",
        "temporarily_absent_unknown_effect_stays_unknown_before_late_provider_write",
        "mismatched_old_object_stays_unknown_before_late_provider_overwrite",
        "cancelled_put_cannot_be_redispatched_before_original_minio_commit",
    }),
    "rust_federation_two_fleet_provider": frozenset({"two_fleet_four_minio_sigkill_rotation_and_signed_proofs"}),
    "go_promoted_control_real_providers": frozenset({
        "TestRustWorkerPromotedControlWritesAndRecoversRealProviders",
        "TestRustWorkerControllerTakeoverAndSignerRotationRealProviders",
    }),
}


def complete_provider_run(steps: Any, *, require_case_results: bool = True) -> bool:
    if not isinstance(steps, list) or len(steps) != len(REQUIRED_CASES):
        return False
    completed = set()
    for step in steps:
        if not isinstance(step, dict) or type(step.get("exitCode")) is not int or step["exitCode"] != 0:
            return False
        name = step.get("name")
        if not isinstance(name, str) or name not in REQUIRED_CASES or name in completed:
            return False
        if require_case_results:
            cases = step.get("passedCases")
            if not isinstance(cases, list) or not all(isinstance(case, str) for case in cases):
                return False
            observed = set(cases)
            if len(observed) != len(cases) or not REQUIRED_CASES[name] <= observed:
                return False
        completed.add(name)
    return True



def valid_provider_report(report: dict[str, Any], *, require_case_results: bool = True) -> bool:
    return (
        report.get("schema") == REPORT_SCHEMA
        and report.get("ok") is True
        and report.get("status") == "PASS"
        and complete_provider_run(report.get("steps"), require_case_results=require_case_results)
    )
