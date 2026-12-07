#!/usr/bin/env python3
"""Collect and normalize downloaded GitHub Actions reports into 5.0 native evidence.

Ingests raw downloaded cloud CI artifacts (without touching compiler caches,
binaries, or container images), enforces exact-head SHA binding, zero skipped
or failed jobs, coverage floors from the actual Go/Android/Rust/Python profiles,
and calls `scripts/assemble_native_5_0_evidence.py` to emit a fail-closed
`release/native_runtime_5_0_evidence_v1.json`-compatible assessment.
"""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import sys
from typing import Any

PROJECT_ROOT = Path(__file__).resolve().parents[1]
if str(PROJECT_ROOT) not in sys.path:
    sys.path.insert(0, str(PROJECT_ROOT))

from scripts import assemble_native_5_0_evidence as assembler  # noqa: E402
from scripts import check_go_coverage  # noqa: E402

REQUIRED_WORKFLOWS: tuple[str, ...] = (
    "ci.yml",
    "rust-cloud.yml",
    "native-windows-cloud.yml",
    "native-android-cloud.yml",
)

GATE_REQUIRED_CI_JOBS: dict[str, tuple[str, ...]] = {
    "evidence_assembly": ("evidence-assembly", "release-package"),
    "wire_parity": (
        "gateway-request-parity",
        "mcp-protocol-parity",
        "rag-parity",
        "rag-document-preparation-parity",
        "rag-vector-binary-parity",
        "native-protocol",
    ),
    "security": ("security",),
    "fuzz": ("rust-fuzz",),
    "performance": ("rust-sidecar-performance",),
}


def _sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _write_json(path: Path, payload: dict[str, Any]) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(payload, indent=2, ensure_ascii=False) + "\n", encoding="utf-8", newline="\n")
    return path


def _find_first(root: Path, patterns: tuple[str, ...]) -> Path | None:
    for pattern in patterns:
        matches = sorted(root.glob(pattern))
        for match in matches:
            if match.is_file():
                return match
    return None


def _normalize_ci_manifest(
    *,
    runs_doc: dict[str, Any],
    exact_head: str,
) -> tuple[dict[str, Any], dict[str, str]]:
    """Verify exact-head workflow runs and zero failed/skipped jobs."""
    raw_runs = runs_doc.get("runs")
    if not isinstance(raw_runs, list):
        return (
            {
                "status": "FAIL",
                "testedRevision": exact_head,
                "sourceTreeDirty": False,
                "error": "runs must be a list",
            },
            {},
        )

    by_workflow: dict[str, dict[str, Any]] = {}
    job_conclusions: dict[str, str] = {}
    errors: list[str] = []
    skipped_jobs: list[str] = []
    failed_jobs: list[str] = []
    total_jobs = 0

    for run in raw_runs:
        if not isinstance(run, dict):
            continue
        workflow = str(run.get("workflow") or "").strip()
        head_sha = str(run.get("headSha") or "").strip()
        conclusion = str(run.get("conclusion") or "").lower()
        run_id = run.get("runId")
        if workflow:
            by_workflow[workflow] = run
        if head_sha != exact_head:
            errors.append(f"workflow {workflow or run_id} headSha={head_sha!r} != {exact_head!r}")
        if conclusion != "success":
            errors.append(f"workflow {workflow or run_id} conclusion={conclusion!r}")
        jobs = run.get("jobs")
        if not isinstance(jobs, list) or not jobs:
            errors.append(f"workflow {workflow or run_id} has no recorded jobs")
            continue
        for job in jobs:
            if not isinstance(job, dict):
                continue
            total_jobs += 1
            job_name = str(job.get("name") or "").strip()
            job_conclusion = str(job.get("conclusion") or "").lower()
            if job_name:
                job_conclusions[job_name] = job_conclusion
            if job_conclusion == "skipped":
                skipped_jobs.append(f"{workflow}:{job_name}")
            elif job_conclusion != "success":
                failed_jobs.append(f"{workflow}:{job_name}={job_conclusion}")

    missing_workflows = [wf for wf in REQUIRED_WORKFLOWS if wf not in by_workflow]
    if missing_workflows:
        errors.append(f"missing required workflows: {', '.join(missing_workflows)}")
    if skipped_jobs:
        errors.append(f"skipped jobs present: {', '.join(skipped_jobs[:10])}")
    if failed_jobs:
        errors.append(f"failed jobs present: {', '.join(failed_jobs[:10])}")

    passed = not errors and total_jobs > 0
    manifest: dict[str, Any] = {
        "schema": "native-cloud-ci-manifest-v1",
        "status": "PASS" if passed else "FAIL",
        "testedRevision": exact_head,
        "sourceTreeDirty": False,
        "workflows": {
            wf: {
                "runId": by_workflow[wf].get("runId"),
                "headSha": by_workflow[wf].get("headSha"),
                "conclusion": by_workflow[wf].get("conclusion"),
                "jobCount": len(by_workflow[wf].get("jobs") or []),
            }
            for wf in sorted(by_workflow)
        },
        "totalJobs": total_jobs,
        "skippedJobs": skipped_jobs,
        "failedJobs": failed_jobs,
        "errors": errors,
    }
    return manifest, job_conclusions


def _normalize_coverage(
    *,
    downloads_dir: Path,
    exact_head: str,
) -> dict[str, Any]:
    """Parse real Go, Android Go, Rust, and Python coverage artifacts."""
    errors: list[str] = []
    sources: dict[str, dict[str, Any]] = {}
    metrics: dict[str, float] = {}

    go_default_path = _find_first(
        downloads_dir,
        ("go-coverage-profile-*/coverage.out", "**/go-coverage-profile-*/coverage.out", "**/coverage.out"),
    )
    if go_default_path is not None:
        try:
            covered, total = check_go_coverage.profile_statement_counts(go_default_path)
            pct = round((covered * 100.0) / total, 6)
            metrics["goDefaultPercent"] = pct
            sources["goDefault"] = {
                "path": go_default_path.relative_to(downloads_dir).as_posix(),
                "sha256": _sha256_file(go_default_path),
                "covered": covered,
                "total": total,
            }
        except (OSError, ValueError) as exc:
            errors.append(f"goDefault parse failed: {exc}")
    else:
        errors.append("missing Go default coverage profile (coverage.out)")

    go_android_path = _find_first(
        downloads_dir,
        (
            "go-android-coverage-profile-*/android-coverage.out",
            "**/go-android-coverage-profile-*/android-coverage.out",
            "**/android-coverage.out",
        ),
    )
    if go_android_path is not None:
        try:
            covered, total = check_go_coverage.profile_statement_counts(go_android_path)
            pct = round((covered * 100.0) / total, 6)
            metrics["goAndroidPercent"] = pct
            sources["goAndroid"] = {
                "path": go_android_path.relative_to(downloads_dir).as_posix(),
                "sha256": _sha256_file(go_android_path),
                "covered": covered,
                "total": total,
            }
        except (OSError, ValueError) as exc:
            errors.append(f"goAndroid parse failed: {exc}")
    else:
        errors.append("missing Android Go coverage profile (android-coverage.out)")

    rust_cov_path = _find_first(
        downloads_dir,
        ("rust-coverage/rust-coverage.json", "**/rust-coverage.json"),
    )
    if rust_cov_path is not None:
        try:
            rust_doc = json.loads(rust_cov_path.read_text(encoding="utf-8"))
            if rust_doc.get("testedRevision") != exact_head or rust_doc.get("sourceTreeDirty") is not False:
                errors.append("rust-coverage.json revision/cleanliness mismatch")
            elif str(rust_doc.get("status") or "").upper() != "PASS":
                errors.append(f"rust-coverage.json status={rust_doc.get('status')!r}")
            else:
                lines_metric = ((rust_doc.get("coverage") or {}).get("lines")) or {}
                pct = float(lines_metric["percent"])
                metrics["rustLinePercent"] = pct
                sources["rustLine"] = {
                    "path": rust_cov_path.relative_to(downloads_dir).as_posix(),
                    "sha256": _sha256_file(rust_cov_path),
                    "covered": lines_metric.get("covered"),
                    "count": lines_metric.get("count"),
                    "rustTestCount": rust_doc.get("rustTestCount"),
                }
        except (OSError, ValueError, KeyError, TypeError) as exc:
            errors.append(f"rust-coverage.json parse failed: {exc}")
    else:
        errors.append("missing rust-coverage.json")

    py_cov_path = _find_first(
        downloads_dir,
        ("**/coverage.json",),
    )
    if py_cov_path is not None:
        try:
            py_doc = json.loads(py_cov_path.read_text(encoding="utf-8"))
            totals = py_doc.get("totals") or {}
            pct = float(totals["percent_covered"])
            metrics["pythonPercent"] = pct
            sources["python"] = {
                "path": py_cov_path.relative_to(downloads_dir).as_posix(),
                "sha256": _sha256_file(py_cov_path),
                "coveredLines": totals.get("covered_lines"),
                "numStatements": totals.get("num_statements"),
            }
        except (OSError, ValueError, KeyError, TypeError) as exc:
            errors.append(f"coverage.json parse failed: {exc}")
    else:
        errors.append("missing Python coverage.json")

    for metric_name, floor in assembler.COVERAGE_FLOORS.items():
        if metric_name not in metrics:
            errors.append(f"missing coverage metric {metric_name}")
        elif metrics[metric_name] < floor:
            errors.append(f"{metric_name}={metrics[metric_name]} < floor {floor}")

    return {
        "schema": "native-cloud-coverage-summary-v1",
        "status": "PASS" if not errors else "FAIL",
        "testedRevision": exact_head,
        "sourceTreeDirty": False,
        **metrics,
        "sources": sources,
        "errors": errors,
    }


def _normalize_job_gate(
    *,
    gate_name: str,
    required_jobs: tuple[str, ...],
    job_conclusions: dict[str, str],
    exact_head: str,
    evidence_file: Path | None = None,
    downloads_dir: Path | None = None,
) -> dict[str, Any]:
    errors: list[str] = []
    observed: dict[str, str] = {}
    for job in required_jobs:
        conclusion = job_conclusions.get(job, "missing")
        observed[job] = conclusion
        if conclusion != "success":
            errors.append(f"CI job {job!r} conclusion={conclusion!r}")

    source_info: dict[str, Any] | None = None
    if evidence_file is not None and downloads_dir is not None:
        try:
            doc = json.loads(evidence_file.read_text(encoding="utf-8"))
            rev = assembler._extract_revision(doc)
            if rev and rev != exact_head:
                errors.append(f"{evidence_file.name} revision {rev!r} != {exact_head!r}")
            if assembler._extract_dirty(doc):
                errors.append(f"{evidence_file.name} marked sourceTreeDirty=True")
            if "status" in doc and not assembler._report_passed(doc):
                errors.append(f"{evidence_file.name} status={doc.get('status')!r}")
            source_info = {
                "path": evidence_file.relative_to(downloads_dir).as_posix(),
                "sha256": _sha256_file(evidence_file),
            }
        except (OSError, ValueError, json.JSONDecodeError) as exc:
            errors.append(f"failed parsing {evidence_file.name}: {exc}")

    payload: dict[str, Any] = {
        "schema": f"native-cloud-gate-{gate_name}-v1",
        "status": "PASS" if not errors else "FAIL",
        "testedRevision": exact_head,
        "sourceTreeDirty": False,
        "jobs": observed,
        "errors": errors,
    }
    if source_info is not None:
        payload["sourceArtifact"] = source_info
    return payload


def collect_and_assemble(
    *,
    root: Path,
    downloads_dir: Path,
    normalized_dir: Path,
    exact_head: str,
    release: str = "5.0.0",
    ownership_path: Path | None = None,
) -> dict[str, Any]:
    """Normalize downloaded cloud reports and run fail-closed 5.0 evidence assembly."""
    resolved_root = root.resolve()
    resolved_downloads = downloads_dir.resolve()
    resolved_norm = normalized_dir.resolve()
    resolved_norm.mkdir(parents=True, exist_ok=True)

    runs_path = _find_first(resolved_downloads, ("ci-runs.json", "**/ci-runs.json"))
    ci_manifest_path: Path | None = None
    job_conclusions: dict[str, str] = {}
    if runs_path is not None:
        runs_doc = json.loads(runs_path.read_text(encoding="utf-8"))
        manifest, job_conclusions = _normalize_ci_manifest(runs_doc=runs_doc, exact_head=exact_head)
        ci_manifest_path = _write_json(resolved_norm / "ci-manifest.json", manifest)

    coverage_doc = _normalize_coverage(downloads_dir=resolved_downloads, exact_head=exact_head)
    coverage_path = _write_json(resolved_norm / "coverage.json", coverage_doc)

    perf_evidence = _find_first(resolved_downloads, ("**/rust-sidecar-performance*.json",))
    ev_assembly_file = _find_first(resolved_downloads, ("**/release-evidence-*/manifest.json", "**/evidence-manifest*.json"))

    gate_paths: dict[str, Path] = {}
    for gate_name, req_jobs in GATE_REQUIRED_CI_JOBS.items():
        extra_file = perf_evidence if gate_name == "performance" else (ev_assembly_file if gate_name == "evidence_assembly" else None)
        gate_doc = _normalize_job_gate(
            gate_name=gate_name,
            required_jobs=req_jobs,
            job_conclusions=job_conclusions,
            exact_head=exact_head,
            evidence_file=extra_file,
            downloads_dir=resolved_downloads,
        )
        gate_paths[gate_name] = _write_json(resolved_norm / f"{gate_name.replace('_', '-')}.json", gate_doc)

    zero_invariants = _find_first(
        resolved_downloads,
        (f"native-default-image-{exact_head}/full-stack-zero-invariants.json", "**/full-stack-zero-invariants.json"),
    )
    control_cutover = _find_first(
        resolved_downloads,
        (f"native-default-image-{exact_head}/control-domain-cutover.json", "**/control-domain-cutover.json"),
    )
    rust_cutover = _find_first(
        resolved_downloads,
        (f"native-default-image-{exact_head}/rust-store-cutover.json", "**/rust-store-cutover.json"),
    )
    package_bundle = _find_first(
        resolved_downloads,
        (f"native-default-image-{exact_head}/native-package-bundle.json", "**/native-package-bundle.json"),
    )
    provider_recovery = _find_first(
        resolved_downloads,
        ("**/native-provider-recovery.json",),
    )
    windows_report = _find_first(
        resolved_downloads,
        (f"native-windows-platform-{exact_head}/result.json", "native-windows-platform-*/result.json"),
    )
    macos_intel_report = _find_first(
        resolved_downloads,
        (f"native-macos-product-amd64-{exact_head}/result.json", "native-macos-product-amd64-*/result.json"),
    )
    macos_arm64_report = _find_first(
        resolved_downloads,
        (f"native-macos-product-arm64-{exact_head}/result.json", "native-macos-product-arm64-*/result.json"),
    )
    android_emulator_report = _find_first(
        resolved_downloads,
        (
            f"native-android-device-api34-{exact_head}/result.json",
            "native-android-device-api34-*/result.json",
            "native-android-device-api*/result.json",
        ),
    )
    android_device_report = _find_first(
        resolved_downloads,
        (f"native-android-arm64-device-{exact_head}/result.json", "native-android-arm64-device-*/result.json"),
    )

    return assembler.assemble_native_5_0_evidence(
        root=resolved_root,
        exact_head=exact_head,
        release=release,
        ownership_path=ownership_path,
        zero_invariants_path=zero_invariants,
        control_cutover_path=control_cutover,
        rust_cutover_path=rust_cutover,
        provider_recovery_path=provider_recovery,
        package_bundle_path=package_bundle,
        ci_manifest_path=ci_manifest_path,
        evidence_assembly_path=gate_paths["evidence_assembly"],
        wire_parity_path=gate_paths["wire_parity"],
        security_path=gate_paths["security"],
        coverage_path=coverage_path,
        fuzz_path=gate_paths["fuzz"],
        performance_path=gate_paths["performance"],
        windows_path=windows_report,
        macos_intel_path=macos_intel_report,
        macos_arm64_path=macos_arm64_report,
        android_emulator_path=android_emulator_report,
        android_device_path=android_device_report,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=PROJECT_ROOT)
    parser.add_argument("--downloads-dir", type=Path, required=True)
    parser.add_argument("--normalized-dir", type=Path, required=True)
    parser.add_argument("--exact-head", required=True)
    parser.add_argument("--release", default="5.0.0")
    parser.add_argument("--ownership", type=Path, default=None)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args(argv)

    assembled = collect_and_assemble(
        root=args.root,
        downloads_dir=args.downloads_dir,
        normalized_dir=args.normalized_dir,
        exact_head=args.exact_head.strip(),
        release=args.release,
        ownership_path=args.ownership,
    )
    _write_json(args.out, assembled)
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
