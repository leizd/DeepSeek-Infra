#!/usr/bin/env python3
"""Fail-closed assembler for DeepSeek Infra 5.0 native runtime release evidence.

Ingests downloaded cloud CI, provider recovery, cutover, zero-invariant, and
platform acceptance reports under a workspace root, enforces exact-head SHA
binding, coverage floors, ownership cutover completeness, and platform parity,
and validates the assembled document with `scripts/native_runtime_evidence.py`.

Any missing, stale, dirty, or non-passing input keeps `status: "NOT_READY"`
with explicit machine-readable blockers.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import subprocess
import sys
from pathlib import Path
from typing import Any

PROJECT_ROOT = Path(__file__).resolve().parents[1]
if str(PROJECT_ROOT) not in sys.path:
    sys.path.insert(0, str(PROJECT_ROOT))

from deepseek_infra.infra.native_runtime import authority  # noqa: E402
from scripts import native_runtime_evidence as evidence_validator  # noqa: E402

REQUIRED_GO_CONTROL_DOMAINS: tuple[str, ...] = (
    "action",
    "agent_run",
    "forecast",
    "grant",
    "peer",
    "policy",
    "risk",
    "scheduler_run",
    "session",
    "target",
    "transfer",
    "wave",
)
REQUIRED_PARITY_COUNTERS: tuple[str, ...] = (
    "streaming_chat_tool_loop",
    "agent_run_lifecycle",
    "mcp_jsonrpc",
    "a2a_protocol",
    "rag_reindex_and_citation",
    "gateway_skills",
    "automation_lifecycle",
    "backup_dr_drill",
    "media_lifecycle",
    "file_upload_and_reader",
    "browser_safety_refusal",
    "ssrf_policy_refusal",
)
REQUIRED_PROVIDER_STEPS: tuple[str, ...] = (
    "rust_s3_provider",
    "rust_authorized_storage_provider",
    "rust_federation_two_fleet_provider",
    "go_promoted_control_real_providers",
)
REQUIRED_PLATFORMS: tuple[str, ...] = (
    "linux_bundle",
    "windows_webview2",
    "macos_intel",
    "macos_arm64",
    "android_emulator",
    "android_arm64_device",
)
COVERAGE_FLOORS: dict[str, float] = {
    "goDefaultPercent": 95.0,
    "goAndroidPercent": 95.0,
    "rustLinePercent": 80.0,
    "pythonPercent": 95.0,
}


def _sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _git_head(root: Path) -> str:
    proc = subprocess.run(
        ["git", "-C", str(root), "rev-parse", "HEAD"],
        check=False,
        capture_output=True,
        text=True,
    )
    return proc.stdout.strip() if proc.returncode == 0 else ""


def _extract_revision(doc: dict[str, Any]) -> str:
    for key in ("exact_head", "testedRevision", "sourceCommit", "commit", "sha"):
        val = doc.get(key)
        if isinstance(val, str) and val.strip():
            return val.strip()
    ctx = doc.get("sourceContext")
    if isinstance(ctx, dict):
        for key in ("testedRevision", "sourceCommit", "exact_head"):
            val = ctx.get(key)
            if isinstance(val, str) and val.strip():
                return val.strip()
    return ""


def _extract_dirty(doc: dict[str, Any]) -> bool:
    if doc.get("sourceTreeDirty") is True:
        return True
    ctx = doc.get("sourceContext")
    return isinstance(ctx, dict) and ctx.get("sourceTreeDirty") is True


def _load_bound_artifact(
    *,
    root: Path,
    path: Path | None,
    exact_head: str,
    label: str,
    blockers: list[dict[str, str]],
    require_revision: bool = True,
) -> tuple[dict[str, Any] | None, dict[str, str] | None]:
    if path is None:
        blockers.append({"code": f"MISSING_{label.upper()}", "detail": f"Required artifact for {label} was not provided."})
        return None, None
    resolved_root = root.resolve()
    resolved = path.resolve() if path.is_absolute() else (resolved_root / path).resolve()
    try:
        rel_path = resolved.relative_to(resolved_root).as_posix()
    except ValueError:
        blockers.append(
            {
                "code": f"OUTSIDE_ROOT_{label.upper()}",
                "detail": f"Artifact {path} escapes workspace root {resolved_root}.",
            }
        )
        return None, None
    if not resolved.is_file():
        blockers.append({"code": f"MISSING_{label.upper()}", "detail": f"Artifact file not found: {rel_path}"})
        return None, None
    try:
        parsed = json.loads(resolved.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        blockers.append({"code": f"INVALID_{label.upper()}", "detail": f"Failed to parse {rel_path}: {exc}"})
        return None, None
    if not isinstance(parsed, dict):
        blockers.append({"code": f"INVALID_{label.upper()}", "detail": f"Artifact {rel_path} must be a JSON object."})
        return None, None
    if _extract_dirty(parsed):
        blockers.append({"code": f"DIRTY_TREE_{label.upper()}", "detail": f"Artifact {rel_path} was produced from a dirty source tree."})
        return None, None
    revision = _extract_revision(parsed)
    if require_revision and (not revision or revision != exact_head):
        blockers.append(
            {
                "code": f"REVISION_MISMATCH_{label.upper()}",
                "detail": f"Artifact {rel_path} revision {revision!r} does not match exact_head {exact_head!r}.",
            }
        )
        return None, None
    if revision and revision != exact_head:
        blockers.append(
            {
                "code": f"REVISION_MISMATCH_{label.upper()}",
                "detail": f"Artifact {rel_path} revision {revision!r} does not match exact_head {exact_head!r}.",
            }
        )
        return None, None
    ref = {"path": rel_path, "sha256": _sha256_file(resolved)}
    return parsed, ref


def _gate_entry(exact_head: str, artifact_ref: dict[str, str], **extra: Any) -> dict[str, Any]:
    return {
        "status": "PASS",
        "exact_head": exact_head,
        "artifact": artifact_ref,
        **extra,
    }


def _report_passed(doc: dict[str, Any]) -> bool:
    if doc.get("ok") is True:
        return True
    status = str(doc.get("status") or "").upper()
    return status in {"PASS", "PASSED", "SUCCESS"}


def _validate_platform_report(plat_name: str, doc: dict[str, Any]) -> str | None:
    """Validate platform-specific zero-Python and restart/device invariants."""
    if not _report_passed(doc):
        return f"Platform report {plat_name} status did not pass."
    if doc.get("zeroPythonVerified") is False or doc.get("productionPythonObserved") is True:
        return f"Platform report {plat_name} reported Python runtime presence."

    if plat_name == "windows_webview2":
        if doc.get("platform") != "windows-amd64-webview2":
            return f"Windows WebView2 report platform={doc.get('platform')!r}, expected 'windows-amd64-webview2'."
        for field in (
            "originalFileRetainedAfterAppRestart",
            "firstWindowCloseStoppedNativeTree",
            "secondWindowCloseStoppedNativeTree",
        ):
            if doc.get(field) is not True:
                return f"Windows WebView2 report missing {field}=True."
        return None

    if plat_name in ("macos_intel", "macos_arm64"):
        expected_arch = "amd64" if plat_name == "macos_intel" else "arm64"
        if doc.get("architecture") != expected_arch:
            return f"{plat_name} report architecture={doc.get('architecture')!r}, expected {expected_arch!r}."
        if doc.get("productionPythonObserved") is not False:
            return f"{plat_name} report must explicitly record productionPythonObserved=False."
        for field in (
            "originalFileRetainedAfterAppRestart",
            "firstGracefulShutdownStoppedOriginalNativeTree",
            "secondGracefulShutdownStoppedOriginalNativeTree",
        ):
            if doc.get(field) is not True:
                return f"{plat_name} report missing {field}=True."
        return None

    if plat_name == "android_emulator":
        if doc.get("deviceExecutionVerified") is not True:
            return "android_emulator report missing deviceExecutionVerified=True."
        if doc.get("apkPythonEntries") != []:
            return f"android_emulator report apkPythonEntries must be empty, got {doc.get('apkPythonEntries')!r}."
        if doc.get("custodyFixtureInProduct") is not False:
            return "android_emulator report must record custodyFixtureInProduct=False."
        return None

    if plat_name == "android_arm64_device":
        if doc.get("deviceExecutionVerified") is not True:
            return "android_arm64_device report missing deviceExecutionVerified=True."
        if doc.get("arm64DeviceExecutionVerified") is not True:
            return "android_arm64_device report missing arm64DeviceExecutionVerified=True."
        if doc.get("apkPythonEntries") != []:
            return f"android_arm64_device report apkPythonEntries must be empty, got {doc.get('apkPythonEntries')!r}."
        if doc.get("custodyFixtureInProduct") is not False:
            return "android_arm64_device report must record custodyFixtureInProduct=False."
        return None

    return None


def assemble_native_5_0_evidence(
    *,
    root: Path,
    exact_head: str,
    release: str = "5.0.0",
    ownership_path: Path | None = None,
    zero_invariants_path: Path | None = None,
    control_cutover_path: Path | None = None,
    rust_cutover_path: Path | None = None,
    provider_recovery_path: Path | None = None,
    package_bundle_path: Path | None = None,
    ci_manifest_path: Path | None = None,
    evidence_assembly_path: Path | None = None,
    wire_parity_path: Path | None = None,
    security_path: Path | None = None,
    coverage_path: Path | None = None,
    fuzz_path: Path | None = None,
    performance_path: Path | None = None,
    windows_path: Path | None = None,
    macos_intel_path: Path | None = None,
    macos_arm64_path: Path | None = None,
    android_emulator_path: Path | None = None,
    android_device_path: Path | None = None,
) -> dict[str, Any]:
    """Assemble and validate a 5.0 native runtime evidence assessment."""
    resolved_root = root.resolve()
    blockers: list[dict[str, str]] = []
    measurements: dict[str, Any] = {}
    gates: dict[str, Any] = {}
    platforms: dict[str, Any] = {}

    if not exact_head.strip():
        blockers.append({"code": "EXACT_HEAD_MISSING", "detail": "exact_head commit SHA is required."})

    version_file = resolved_root / "VERSION"
    repo_version = version_file.read_text(encoding="utf-8").strip() if version_file.is_file() else ""
    if repo_version != release:
        blockers.append(
            {
                "code": "RELEASE_VERSION_MISMATCH",
                "detail": f"Repository VERSION is {repo_version!r}, expected {release!r} for DELIVERED release.",
            }
        )

    # 1. Formal ownership table completeness check (non-production reference domains may stay python).
    resolved_ownership = ownership_path or (resolved_root / "release" / "native_runtime_ownership_v1.json")
    if resolved_ownership.is_file():
        own_doc = json.loads(resolved_ownership.read_text(encoding="utf-8"))
        unmigrated_domains: list[str] = []
        for item in own_doc.get("domains", []):
            if not isinstance(item, dict):
                continue
            is_reference = item.get("production") is False and item.get("target_owner") == "python"
            if is_reference:
                continue
            current_owner = item.get("current_owner")
            target_owner = item.get("target_owner")
            if current_owner == "python" or (isinstance(target_owner, str) and current_owner != target_owner):
                unmigrated_domains.append(str(item.get("id")))
        unmigrated_domains.sort()
        if unmigrated_domains:
            blockers.append(
                {
                    "code": "OWNERSHIP_CUTOVER_INCOMPLETE",
                    "detail": (
                        f"{len(unmigrated_domains)} production domains in native_runtime_ownership_v1.json are not "
                        f"cut over to their native target owner (first 10: {', '.join(unmigrated_domains[:10])})."
                    ),
                }
            )
    else:
        blockers.append(
            {
                "code": "OWNERSHIP_MATRIX_MISSING",
                "detail": f"Ownership matrix not found: {resolved_ownership}",
            }
        )

    # 2. Zero-Python full-stack measurements + public_http_sse_mcp_a2a_parity.
    zero_doc, zero_ref = _load_bound_artifact(
        root=resolved_root,
        path=zero_invariants_path,
        exact_head=exact_head,
        label="zero_invariants",
        blockers=blockers,
        require_revision=True,
    )
    if zero_doc is not None and zero_ref is not None:
        if zero_doc.get("topologyMode") != "full_stack" or zero_doc.get("authorityMode") != "python_disabled":
            blockers.append(
                {
                    "code": "ZERO_INVARIANTS_MODE_INVALID",
                    "detail": (
                        f"Expected full_stack/python_disabled measurement, got "
                        f"{zero_doc.get('topologyMode')!r}/{zero_doc.get('authorityMode')!r}."
                    ),
                }
            )
        else:
            raw_meas = zero_doc.get("measurements")
            if isinstance(raw_meas, dict):
                all_zero_ok = True
                for inv in evidence_validator.REQUIRED_ZERO_INVARIANTS:
                    entry = raw_meas.get(inv)
                    if (
                        isinstance(entry, dict)
                        and entry.get("value") == 0
                        and isinstance(entry.get("samples"), int)
                        and entry["samples"] > 0
                        and isinstance(entry.get("workload_operations"), int)
                        and entry["workload_operations"] > 0
                        and (entry.get("evidence") or {}).get("pythonProcessesObserved") == []
                    ):
                        measurements[inv] = {
                            "value": 0,
                            "samples": entry["samples"],
                            "workload_operations": entry["workload_operations"],
                            "artifact": zero_ref,
                        }
                    else:
                        all_zero_ok = False
                        blockers.append(
                            {
                                "code": f"ZERO_INVARIANT_FAILED_{inv.upper()}",
                                "detail": f"Invariant {inv} missing, non-zero, vacuous, or observed Python processes.",
                            }
                        )
                if all_zero_ok:
                    http_ev = (raw_meas.get("pythonProductionHttpRequests") or {}).get("evidence") or {}
                    succeeded = http_ev.get("succeeded") or {}
                    missing_parity = [
                        counter
                        for counter in REQUIRED_PARITY_COUNTERS
                        if not isinstance(succeeded.get(counter), int) or int(succeeded[counter]) <= 0
                    ]
                    if missing_parity:
                        blockers.append(
                            {
                                "code": "PUBLIC_PARITY_INCOMPLETE",
                                "detail": f"Full-stack parity workload missing positive counts for: {', '.join(missing_parity)}.",
                            }
                        )
                    else:
                        gates["public_http_sse_mcp_a2a_parity"] = _gate_entry(
                            exact_head,
                            zero_ref,
                            counters={k: int(succeeded[k]) for k in REQUIRED_PARITY_COUNTERS},
                        )
            else:
                blockers.append(
                    {
                        "code": "ZERO_INVARIANTS_MALFORMED",
                        "detail": "zero-invariants report is missing 'measurements' mapping.",
                    }
                )

    # 3. Go control authority (12/12 DomainTables).
    ctrl_doc, ctrl_ref = _load_bound_artifact(
        root=resolved_root,
        path=control_cutover_path,
        exact_head=exact_head,
        label="go_control_authority",
        blockers=blockers,
    )
    if ctrl_doc is not None and ctrl_ref is not None:
        observed_go_domains: dict[str, Any] = {}
        primary_domains = ctrl_doc.get("domains")
        if isinstance(primary_domains, dict):
            observed_go_domains.update(primary_domains)
        additional = ctrl_doc.get("additionalControlDomains")
        additional_ok = True
        if additional is not None:
            if isinstance(additional, dict) and _report_passed(additional) and isinstance(additional.get("domains"), dict):
                observed_go_domains.update(additional["domains"])
            else:
                additional_ok = False
        missing_go = [d for d in REQUIRED_GO_CONTROL_DOMAINS if d not in observed_go_domains]
        if not _report_passed(ctrl_doc) or not additional_ok or missing_go:
            blockers.append(
                {
                    "code": "GO_CONTROL_AUTHORITY_INCOMPLETE",
                    "detail": f"Go control cutover failed or missing domains: {missing_go}.",
                }
            )
        else:
            gates["go_control_authority"] = _gate_entry(
                exact_head,
                ctrl_ref,
                verifiedDomains=len(REQUIRED_GO_CONTROL_DOMAINS),
            )

    # 4. Rust data authority (40/40 RUST_DATA_DOMAINS).
    rust_doc, rust_ref = _load_bound_artifact(
        root=resolved_root,
        path=rust_cutover_path,
        exact_head=exact_head,
        label="rust_data_authority",
        blockers=blockers,
    )
    if rust_doc is not None and rust_ref is not None:
        rust_domains = rust_doc.get("domains")
        missing_rust = sorted(
            d for d in authority.RUST_DATA_DOMAINS if not isinstance(rust_domains, dict) or d not in rust_domains
        )
        denials = int(rust_doc.get("mechanicalDenialsVerified") or 0)
        if not _report_passed(rust_doc) or missing_rust or denials < len(authority.RUST_DATA_DOMAINS):
            blockers.append(
                {
                    "code": "RUST_DATA_AUTHORITY_INCOMPLETE",
                    "detail": (
                        f"Rust store cutover failed, denials={denials}/{len(authority.RUST_DATA_DOMAINS)}, "
                        f"missing={missing_rust[:10]}."
                    ),
                }
            )
        else:
            gates["rust_data_authority"] = _gate_entry(
                exact_head,
                rust_ref,
                verifiedDomains=len(authority.RUST_DATA_DOMAINS),
                mechanicalDenialsVerified=denials,
            )

    # 5. Real MinIO provider + SIGKILL/takeover + two-fleet/four-MinIO + credential rotation.
    prov_doc, prov_ref = _load_bound_artifact(
        root=resolved_root,
        path=provider_recovery_path,
        exact_head=exact_head,
        label="provider_recovery",
        blockers=blockers,
    )
    if prov_doc is not None and prov_ref is not None:
        steps_by_name = {
            str(step.get("name")): int(step.get("exitCode", 1))
            for step in prov_doc.get("steps", [])
            if isinstance(step, dict)
        }
        failed_steps = [name for name in REQUIRED_PROVIDER_STEPS if steps_by_name.get(name) != 0]
        if not _report_passed(prov_doc) or failed_steps:
            blockers.append(
                {
                    "code": "PROVIDER_RECOVERY_INCOMPLETE",
                    "detail": f"Provider recovery failed or missing passed steps: {failed_steps}.",
                }
            )
        else:
            for gate_name in (
                "native_two_fleet_four_minio",
                "go_controller_sigkill",
                "rust_worker_sigkill",
                "rust_receiver_sigkill",
            ):
                gates[gate_name] = _gate_entry(exact_head, prov_ref, steps=list(REQUIRED_PROVIDER_STEPS))

    # 6. Zero-Python package bundle + all platform acceptance reports.
    pkg_doc, pkg_ref = _load_bound_artifact(
        root=resolved_root,
        path=package_bundle_path,
        exact_head=exact_head,
        label="linux_package_bundle",
        blockers=blockers,
    )
    linux_ok = False
    if pkg_doc is not None and pkg_ref is not None:
        boot = pkg_doc.get("boot") or {}
        if (
            _report_passed(pkg_doc)
            and pkg_doc.get("zeroPythonBundleVerified") is True
            and pkg_doc.get("zeroPythonArchiveVerified") is True
            and isinstance(boot, dict)
            and boot.get("booted") is True
        ):
            linux_ok = True
            platforms["linux_bundle"] = _gate_entry(exact_head, pkg_ref)
        else:
            blockers.append(
                {
                    "code": "LINUX_PACKAGE_BUNDLE_INCOMPLETE",
                    "detail": "Linux native bundle report did not verify zero-Python bundle, archive, and live boot.",
                }
            )

    platform_inputs: tuple[tuple[str, Path | None], ...] = (
        ("windows_webview2", windows_path),
        ("macos_intel", macos_intel_path),
        ("macos_arm64", macos_arm64_path),
        ("android_emulator", android_emulator_path),
        ("android_arm64_device", android_device_path),
    )
    for plat_name, plat_path in platform_inputs:
        plat_doc, plat_ref = _load_bound_artifact(
            root=resolved_root,
            path=plat_path,
            exact_head=exact_head,
            label=plat_name,
            blockers=blockers,
        )
        if plat_doc is not None and plat_ref is not None:
            plat_error = _validate_platform_report(plat_name, plat_doc)
            if plat_error is None:
                platforms[plat_name] = _gate_entry(exact_head, plat_ref)
            else:
                blockers.append(
                    {
                        "code": f"PLATFORM_FAILED_{plat_name.upper()}",
                        "detail": plat_error,
                    }
                )

    if linux_ok and all(p in platforms for p in REQUIRED_PLATFORMS) and pkg_ref is not None:
        gates["production_artifact_zero_python"] = _gate_entry(
            exact_head,
            pkg_ref,
            platforms=list(REQUIRED_PLATFORMS),
        )

    # 7. Coverage floor enforcement (Go >= 95%, Android Go >= 95%, Rust >= 80%, Python >= 95%).
    cov_doc, cov_ref = _load_bound_artifact(
        root=resolved_root,
        path=coverage_path,
        exact_head=exact_head,
        label="coverage",
        blockers=blockers,
    )
    if cov_doc is not None and cov_ref is not None:
        below_floor = [
            f"{metric}={cov_doc.get(metric)}<{floor}"
            for metric, floor in COVERAGE_FLOORS.items()
            if not isinstance(cov_doc.get(metric), (int, float))
            or isinstance(cov_doc.get(metric), bool)
            or float(cov_doc[metric]) < floor
        ]
        if not _report_passed(cov_doc) or below_floor:
            blockers.append(
                {
                    "code": "COVERAGE_FLOOR_UNMET",
                    "detail": f"Coverage floors failed: {', '.join(below_floor) or 'status != PASS'}.",
                }
            )
        else:
            gates["coverage"] = _gate_entry(
                exact_head,
                cov_ref,
                metrics={metric: float(cov_doc[metric]) for metric in COVERAGE_FLOORS},
            )

    # 8. Remaining exact-head CI, assembly, wire parity, security, fuzz, and performance gates.
    for gate_name, gate_path in (
        ("exact_head_ci", ci_manifest_path),
        ("evidence_assembly", evidence_assembly_path),
        ("frozen_wire_parity", wire_parity_path),
        ("security", security_path),
        ("fuzz", fuzz_path),
        ("performance", performance_path),
    ):
        g_doc, g_ref = _load_bound_artifact(
            root=resolved_root,
            path=gate_path,
            exact_head=exact_head,
            label=gate_name,
            blockers=blockers,
        )
        if g_doc is not None and g_ref is not None:
            if not _report_passed(g_doc):
                blockers.append(
                    {
                        "code": f"GATE_FAILED_{gate_name.upper()}",
                        "detail": f"Gate {gate_name} report did not pass.",
                    }
                )
            else:
                gates[gate_name] = _gate_entry(exact_head, g_ref)

    status = "DELIVERED" if not blockers else "NOT_READY"
    assembled: dict[str, Any] = {
        "schema_version": 1,
        "release": release,
        "status": status,
        "title": "DeepSeek Infra 5.0 Native Rust/Go Runtime Readiness Assessment",
        "provenance": {
            "exact_head": exact_head if exact_head else None,
            "repository_version": repo_version,
        },
        "required_invariants": {name: 0 for name in evidence_validator.REQUIRED_ZERO_INVARIANTS},
        "measurements": measurements,
        "gates": gates,
        "platforms": platforms,
        "blockers": blockers,
    }
    evidence_validator.validate_native_runtime_evidence(
        assembled,
        root=resolved_root,
        current_head=exact_head,
    )
    return assembled


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=PROJECT_ROOT)
    parser.add_argument("--exact-head", default="")
    parser.add_argument("--release", default="5.0.0")
    parser.add_argument("--ownership", type=Path, default=None)
    parser.add_argument("--zero-invariants", type=Path, default=None)
    parser.add_argument("--control-cutover", type=Path, default=None)
    parser.add_argument("--rust-cutover", type=Path, default=None)
    parser.add_argument("--provider-recovery", type=Path, default=None)
    parser.add_argument("--package-bundle", type=Path, default=None)
    parser.add_argument("--ci-manifest", type=Path, default=None)
    parser.add_argument("--evidence-assembly", type=Path, default=None)
    parser.add_argument("--wire-parity", type=Path, default=None)
    parser.add_argument("--security", type=Path, default=None)
    parser.add_argument("--coverage", type=Path, default=None)
    parser.add_argument("--fuzz", type=Path, default=None)
    parser.add_argument("--performance", type=Path, default=None)
    parser.add_argument("--windows", type=Path, default=None)
    parser.add_argument("--macos-intel", type=Path, default=None)
    parser.add_argument("--macos-arm64", type=Path, default=None)
    parser.add_argument("--android-emulator", type=Path, default=None)
    parser.add_argument("--android-device", type=Path, default=None)
    parser.add_argument("--out", type=Path, default=None)
    args = parser.parse_args(argv)

    exact_head = args.exact_head.strip() or _git_head(args.root)
    assembled = assemble_native_5_0_evidence(
        root=args.root,
        exact_head=exact_head,
        release=args.release,
        ownership_path=args.ownership,
        zero_invariants_path=args.zero_invariants,
        control_cutover_path=args.control_cutover,
        rust_cutover_path=args.rust_cutover,
        provider_recovery_path=args.provider_recovery,
        package_bundle_path=args.package_bundle,
        ci_manifest_path=args.ci_manifest,
        evidence_assembly_path=args.evidence_assembly,
        wire_parity_path=args.wire_parity,
        security_path=args.security,
        coverage_path=args.coverage,
        fuzz_path=args.fuzz,
        performance_path=args.performance,
        windows_path=args.windows,
        macos_intel_path=args.macos_intel,
        macos_arm64_path=args.macos_arm64,
        android_emulator_path=args.android_emulator,
        android_device_path=args.android_device,
    )
    rendered = json.dumps(assembled, indent=2, ensure_ascii=False) + "\n"
    if args.out is not None:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(rendered, encoding="utf-8", newline="\n")
    print(
        json.dumps(
            {
                "status": assembled["status"],
                "gatesPassed": len(assembled["gates"]),
                "measurementsPassed": len(assembled["measurements"]),
                "platformsPassed": len(assembled["platforms"]),
                "blockerCount": len(assembled["blockers"]),
            },
            ensure_ascii=False,
        )
    )
    return 0 if assembled["status"] == "DELIVERED" else 1


if __name__ == "__main__":
    raise SystemExit(main())
