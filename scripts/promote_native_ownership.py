#!/usr/bin/env python3
"""Evidence-gated ownership promoter for `release/native_runtime_ownership_v1.json`.

Maps every production domain (81/81) in `native_runtime_ownership_v1.json` to
its exact cloud verification proofs (`control-domain-cutover.json`,
`rust-store-cutover.json`, `native-provider-recovery.json`, and
`full-stack-zero-invariants.json`). Refuses to promote any domain whose proof
artifact is missing, stale, dirty, or incomplete.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import json
from pathlib import Path
import sys
from typing import Any

PROJECT_ROOT = Path(__file__).resolve().parents[1]
if str(PROJECT_ROOT) not in sys.path:
    sys.path.insert(0, str(PROJECT_ROOT))

from deepseek_infra.infra.native_runtime import authority  # noqa: E402
from scripts import assemble_native_5_0_evidence as assembler  # noqa: E402
from scripts import native_runtime_contract  # noqa: E402


@dataclass(frozen=True)
class DomainProofRule:
    control_domains: tuple[str, ...] = ()
    rust_stores: tuple[str, ...] = ()
    provider_steps: tuple[str, ...] = ()
    zero_counters: tuple[str, ...] = ()


def _build_domain_proof_rules() -> dict[str, DomainProofRule]:
    rules: dict[str, DomainProofRule] = {
        # --- Control plane (21 Go target domains) ---
        "policy_crud": DomainProofRule(control_domains=("policy",)),
        "target_registry": DomainProofRule(control_domains=("target",)),
        "backup_scheduler": DomainProofRule(
            control_domains=("scheduler_run",),
            zero_counters=("scheduler_status",),
        ),
        "agent_dag_scheduler": DomainProofRule(
            control_domains=("agent_run",),
            zero_counters=("agent_run_lifecycle",),
        ),
        "action_journal": DomainProofRule(
            control_domains=("action",),
            provider_steps=("go_promoted_control_real_providers",),
        ),
        "job_controller": DomainProofRule(
            control_domains=("action", "scheduler_run"),
            provider_steps=("go_promoted_control_real_providers",),
        ),
        "lease_fencing": DomainProofRule(
            control_domains=("action",),
            provider_steps=("go_promoted_control_real_providers",),
        ),
        "wave_scheduler": DomainProofRule(control_domains=("wave",)),
        "risk_lifecycle": DomainProofRule(control_domains=("risk",)),
        "capacity_forecast": DomainProofRule(control_domains=("forecast",)),
        "federation_peer_registry": DomainProofRule(control_domains=("peer",)),
        "federation_session_lifecycle": DomainProofRule(control_domains=("session",)),
        "ingress_grant_lifecycle": DomainProofRule(control_domains=("grant",)),
        "federated_transfer_journal": DomainProofRule(
            control_domains=("transfer",),
            provider_steps=("rust_federation_two_fleet_provider",),
        ),
        "maintenance_controller": DomainProofRule(
            control_domains=("action", "wave", "scheduler_run"),
            rust_stores=("backup_drain_store", "backup_retirement_store"),
        ),
        "resilience_coordinator": DomainProofRule(
            control_domains=("risk", "wave", "forecast"),
            rust_stores=(
                "resilience_slo_store",
                "resilience_risk_store",
                "resilience_wave_store",
                "resilience_capacity_store",
                "resilience_scheduler_store",
                "resilience_optimizer_store",
            ),
        ),
        "dr_orchestration": DomainProofRule(
            control_domains=("policy", "target", "action"),
            provider_steps=("rust_federation_two_fleet_provider",),
            zero_counters=("backup_dr_drill",),
        ),
        "a2a_task_lifecycle": DomainProofRule(zero_counters=("a2a_protocol",)),
        "config_runtime_lifecycle": DomainProofRule(
            control_domains=("policy",),
            zero_counters=("gateway_config",),
        ),
        "control_api": DomainProofRule(
            control_domains=assembler.REQUIRED_GO_CONTROL_DOMAINS,
            zero_counters=("go_control_status", "cutover_status"),
        ),
        "health_readiness": DomainProofRule(
            zero_counters=("go_control_status", "federation_readiness", "observability_and_subsystem_reads"),
        ),
        # --- Data plane stateless/pipeline/worker domains (12) ---
        "public_http_listener": DomainProofRule(zero_counters=("static_ui", "gateway_config")),
        "llm_gateway_sse": DomainProofRule(zero_counters=("streaming_chat_tool_loop",)),
        "chat_completions_fast_path": DomainProofRule(zero_counters=("chat_models_validation",)),
        "mcp_jsonrpc": DomainProofRule(zero_counters=("mcp_jsonrpc",)),
        "rag_hot_path": DomainProofRule(zero_counters=("rag_reindex_and_citation",)),
        "fastcdc_chunk_pipeline": DomainProofRule(
            rust_stores=("backup_index_store",),
            provider_steps=("rust_s3_provider", "rust_authorized_storage_provider"),
        ),
        "s3_minio_streaming": DomainProofRule(
            provider_steps=("rust_s3_provider", "rust_authorized_storage_provider"),
        ),
        "backup_restore_data_movement": DomainProofRule(
            rust_stores=("backup_index_store", "restore_staging_store"),
            provider_steps=("rust_authorized_storage_provider",),
        ),
        "federation_ciphertext_transfer": DomainProofRule(
            provider_steps=("rust_federation_two_fleet_provider",),
        ),
        "transfer_jobs": DomainProofRule(
            control_domains=("transfer",),
            provider_steps=("rust_federation_two_fleet_provider", "go_promoted_control_real_providers"),
        ),
        "data_plane_effect_journal": DomainProofRule(
            provider_steps=("rust_authorized_storage_provider", "go_promoted_control_real_providers"),
        ),
        "worker_checkpoint": DomainProofRule(
            provider_steps=("rust_authorized_storage_provider", "go_promoted_control_real_providers"),
        ),
        # --- Security plane (8 Rust target domains) ---
        "tool_sandbox": DomainProofRule(zero_counters=("streaming_chat_tool_loop",)),
        "url_path_capability_policy": DomainProofRule(
            zero_counters=("ssrf_policy_refusal", "browser_safety_refusal"),
        ),
        "age_crypto": DomainProofRule(
            rust_stores=("backup_index_store",),
            provider_steps=("rust_s3_provider",),
        ),
        "object_set_validation": DomainProofRule(
            rust_stores=("backup_index_store",),
            provider_steps=("rust_s3_provider", "rust_authorized_storage_provider"),
        ),
        "receipt_commit_verification": DomainProofRule(
            rust_stores=("backup_catalog_store", "backup_index_store"),
            provider_steps=("rust_authorized_storage_provider",),
        ),
        "ed25519_sign_verify": DomainProofRule(
            control_domains=("policy", "target"),
            provider_steps=("rust_federation_two_fleet_provider", "go_promoted_control_real_providers"),
        ),
        "evidence_crypto_verifier": DomainProofRule(
            provider_steps=("rust_federation_two_fleet_provider", "go_promoted_control_real_providers"),
        ),
        "federation_private_key_custody": DomainProofRule(
            provider_steps=("rust_federation_two_fleet_provider", "go_promoted_control_real_providers"),
        ),
        # --- Client plane (1 TypeScript domain) ---
        "browser_ui": DomainProofRule(zero_counters=("static_ui",)),
    }
    # All 40 durable Rust data stores in authority.RUST_DATA_DOMAINS map 1-to-1.
    for store_domain in authority.RUST_DATA_DOMAINS:
        rules[store_domain] = DomainProofRule(rust_stores=(store_domain,))
    return rules


DOMAIN_PROOF_RULES: dict[str, DomainProofRule] = _build_domain_proof_rules()


def _extract_verified_evidence(
    *,
    root: Path,
    exact_head: str,
    control_cutover_path: Path | None,
    rust_cutover_path: Path | None,
    provider_recovery_path: Path | None,
    zero_invariants_path: Path | None,
) -> tuple[set[str], set[str], set[str], set[str], list[dict[str, str]]]:
    blockers: list[dict[str, str]] = []
    verified_control: set[str] = set()
    verified_rust_stores: set[str] = set()
    verified_provider_steps: set[str] = set()
    verified_zero_counters: set[str] = set()

    if control_cutover_path is not None:
        doc, _ = assembler._load_bound_artifact(
            root=root,
            path=control_cutover_path,
            exact_head=exact_head,
            label="control_cutover",
            blockers=blockers,
        )
        if doc is not None and assembler._report_passed(doc):
            primary = doc.get("domains")
            if isinstance(primary, dict):
                verified_control.update(str(k) for k in primary)
            additional = doc.get("additionalControlDomains")
            if (
                isinstance(additional, dict)
                and assembler._report_passed(additional)
                and isinstance(additional.get("domains"), dict)
            ):
                verified_control.update(str(k) for k in additional["domains"])

    if rust_cutover_path is not None:
        doc, _ = assembler._load_bound_artifact(
            root=root,
            path=rust_cutover_path,
            exact_head=exact_head,
            label="rust_cutover",
            blockers=blockers,
        )
        if doc is not None and assembler._report_passed(doc):
            denials = int(doc.get("mechanicalDenialsVerified") or 0)
            domains_map = doc.get("domains")
            if isinstance(domains_map, dict) and denials >= len(domains_map):
                verified_rust_stores.update(str(k) for k in domains_map)

    if provider_recovery_path is not None:
        doc, _ = assembler._load_bound_artifact(
            root=root,
            path=provider_recovery_path,
            exact_head=exact_head,
            label="provider_recovery",
            blockers=blockers,
        )
        if doc is not None and assembler._report_passed(doc):
            for step in doc.get("steps") or []:
                if isinstance(step, dict) and int(step.get("exitCode", 1)) == 0 and step.get("name"):
                    verified_provider_steps.add(str(step["name"]))

    if zero_invariants_path is not None:
        doc, _ = assembler._load_bound_artifact(
            root=root,
            path=zero_invariants_path,
            exact_head=exact_head,
            label="zero_invariants",
            blockers=blockers,
        )
        if (
            doc is not None
            and doc.get("topologyMode") == "full_stack"
            and doc.get("authorityMode") == "python_disabled"
        ):
            meas = doc.get("measurements")
            if isinstance(meas, dict):
                all_zero = all(
                    isinstance(meas.get(inv), dict)
                    and meas[inv].get("value") == 0
                    and int(meas[inv].get("samples") or 0) > 0
                    and int(meas[inv].get("workload_operations") or 0) > 0
                    and (meas[inv].get("evidence") or {}).get("pythonProcessesObserved") == []
                    for inv in (
                        "pythonProductionHttpRequests",
                        "pythonProductionMutations",
                        "pythonProductionSchedulerRuns",
                        "pythonProductionStorageWrites",
                        "pythonProductionFederationSigns",
                        "sharedDatabaseWrites",
                        "crossLanguageCgoAllocations",
                    )
                )
                if all_zero:
                    succeeded = ((meas.get("pythonProductionHttpRequests") or {}).get("evidence") or {}).get(
                        "succeeded"
                    ) or {}
                    for key, val in succeeded.items():
                        if isinstance(val, int) and val > 0:
                            verified_zero_counters.add(str(key))

    return (
        verified_control,
        verified_rust_stores,
        verified_provider_steps,
        verified_zero_counters,
        blockers,
    )


def evaluate_ownership_promotion(
    *,
    root: Path,
    exact_head: str,
    ownership_path: Path | None = None,
    control_cutover_path: Path | None = None,
    rust_cutover_path: Path | None = None,
    provider_recovery_path: Path | None = None,
    zero_invariants_path: Path | None = None,
    apply: bool = False,
) -> dict[str, Any]:
    resolved_root = root.resolve()
    resolved_ownership = ownership_path or (resolved_root / "release" / "native_runtime_ownership_v1.json")
    doc = json.loads(resolved_ownership.read_text(encoding="utf-8"))

    (
        verified_control,
        verified_rust_stores,
        verified_provider_steps,
        verified_zero_counters,
        artifact_blockers,
    ) = _extract_verified_evidence(
        root=resolved_root,
        exact_head=exact_head,
        control_cutover_path=control_cutover_path,
        rust_cutover_path=rust_cutover_path,
        provider_recovery_path=provider_recovery_path,
        zero_invariants_path=zero_invariants_path,
    )

    already_native: list[str] = []
    promoted: list[str] = []
    blocked: dict[str, list[str]] = {}
    reference_preserved: list[str] = []

    for item in doc.get("domains", []):
        if not isinstance(item, dict):
            continue
        domain_id = str(item.get("id") or "")
        if item.get("production") is False and item.get("target_owner") == "python":
            reference_preserved.append(domain_id)
            continue
        if item.get("current_owner") == item.get("target_owner"):
            already_native.append(domain_id)
            continue

        rule = DOMAIN_PROOF_RULES.get(domain_id)
        if rule is None:
            blocked[domain_id] = ["no declared proof rule for domain"]
            continue

        missing: list[str] = []
        for c in rule.control_domains:
            if c not in verified_control:
                missing.append(f"control_domain:{c}")
        for r in rule.rust_stores:
            if r not in verified_rust_stores:
                missing.append(f"rust_store:{r}")
        for p in rule.provider_steps:
            if p not in verified_provider_steps:
                missing.append(f"provider_step:{p}")
        for z in rule.zero_counters:
            if z not in verified_zero_counters:
                missing.append(f"zero_counter:{z}")

        if missing:
            blocked[domain_id] = missing
        else:
            promoted.append(domain_id)
            if apply:
                item["current_owner"] = item["target_owner"]

    all_native = len(blocked) == 0 and not artifact_blockers
    if apply and (promoted or (all_native and doc.get("current_production_authority") != "rust_go")):
        if all_native:
            doc["current_production_authority"] = "rust_go"
        native_runtime_contract.validate_ownership(doc)
        resolved_ownership.write_text(
            json.dumps(doc, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
            newline="\n",
        )

    return {
        "exactHead": exact_head,
        "applied": apply,
        "alreadyNativeCount": len(already_native),
        "promotedCount": len(promoted),
        "blockedCount": len(blocked),
        "referencePreserved": sorted(reference_preserved),
        "promoted": sorted(promoted),
        "blocked": blocked,
        "artifactBlockers": artifact_blockers,
        "allProductionNative": all_native,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=PROJECT_ROOT)
    parser.add_argument("--exact-head", required=True)
    parser.add_argument("--ownership", type=Path, default=None)
    parser.add_argument("--control-cutover", type=Path, default=None)
    parser.add_argument("--rust-cutover", type=Path, default=None)
    parser.add_argument("--provider-recovery", type=Path, default=None)
    parser.add_argument("--zero-invariants", type=Path, default=None)
    parser.add_argument("--apply", action="store_true", help="Write verified promotions to native_runtime_ownership_v1.json")
    args = parser.parse_args(argv)

    summary = evaluate_ownership_promotion(
        root=args.root,
        exact_head=args.exact_head.strip(),
        ownership_path=args.ownership,
        control_cutover_path=args.control_cutover,
        rust_cutover_path=args.rust_cutover,
        provider_recovery_path=args.provider_recovery,
        zero_invariants_path=args.zero_invariants,
        apply=bool(args.apply),
    )
    print(json.dumps(summary, indent=2, ensure_ascii=False))
    return 0 if summary["allProductionNative"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
