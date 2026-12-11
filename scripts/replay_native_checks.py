#!/usr/bin/env python3
"""Replay pinned compatibility checks against the current native build."""

from __future__ import annotations

import argparse
import os
import subprocess
import sys

from archived_workspace_oracle import ROOT, WAVE2_COMMIT, archived_checkout, extract_tracked_paths


TOOLS = {
    "gateway-request-parity": "scripts/check_gateway_request_parity.py",
    "mcp-protocol-parity": "scripts/check_mcp_protocol_parity.py",
    "rag-parity": "scripts/check_rag_parity.py",
    "rag-document-preparation-parity": "scripts/check_rag_document_preparation_parity.py",
    "rag-vector-binary-parity": "scripts/check_rag_vector_binary_parity.py",
    "rust-performance": "scripts/run_rust_sidecar_benchmarks.py",
    "control-cutover": "scripts/verify_native_control_domain_cutover.py",
    "store-cutover": "scripts/verify_native_rust_store_cutover.py",
    "browser-engine-parity": "tasks/native-runtime/browser_engine_parity_probe.py",
    "probe-pairs": "tasks/native-runtime/check_probe_pairs.py",
    "skill-payload": "tasks/native-runtime/skills_online_payload_oracle.py",
    "skill-http": "tasks/native-runtime/skills_run_routes_e2e.py",
    "media-loopback-preflight": "tests/test_native_media_patch_verifier.py",
}
for tool in (
    "verify_agent_signing_process",
    "verify_native_agent_daemon_public",
    "verify_native_agent_failed_tasks",
    "verify_native_agent_public_driver",
    "verify_native_agent_terminal_failures",
    "verify_native_default_bootstrap",
    "verify_native_media_patch",
    "verify_native_media_reads",
):
    TOOLS[tool] = "scripts/" + tool + ".py"

# Only the harness is historical. Its executable inputs, fixtures, and Git
# provenance come from the checked-out candidate.
CANDIDATE_PATHS = (
    "VERSION", "rust", "frontend", "static", "skills", "compat", "proto",
    "release", "docs", "fixtures", "tests/fixtures", "tests/native",
)
GO_OVERLAY_TOOLS = {
    "verify_agent_signing_process",
    "verify_native_agent_daemon_public",
    "verify_native_agent_failed_tasks",
    "verify_native_agent_public_driver",
    "verify_native_agent_terminal_failures",
}


def git_value(*args: str) -> str:
    return subprocess.check_output(["git", "-C", str(ROOT), *args], text=True, timeout=30).strip()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tool", choices=sorted(TOOLS))
    parser.add_argument("args", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    revision = git_value("rev-parse", "HEAD")
    expected = os.environ.get("GITHUB_SHA")
    if expected != revision or sys.platform != "linux" or os.environ.get("GITHUB_ACTIONS") != "true":
        parser.error("replay requires the cloud runner's checked-out candidate")
    if git_value("status", "--porcelain"):
        parser.error("replay requires a clean candidate checkout")
    print(f"Native revision {revision}; frozen verifier revision {WAVE2_COMMIT}", flush=True)
    with archived_checkout(
        WAVE2_COMMIT, "scripts", "benchmarks", "deepseek_infra", "tasks/native-runtime",
        "tests/__init__.py", "tests/test_web_media_routes.py", "tests/test_native_media_patch_verifier.py",
    ) as snapshot:
        if args.tool in GO_OVERLAY_TOOLS:
            # Go matches overlays against canonical package paths.
            extract_tracked_paths(revision, snapshot, "go")
        else:
            (snapshot / "go").symlink_to(ROOT / "go", target_is_directory=True)
        for name in CANDIDATE_PATHS:
            target = ROOT / name
            (snapshot / name).symlink_to(target, target_is_directory=target.is_dir())
        (snapshot / ".git").write_text(f"gitdir: {git_value('rev-parse', '--absolute-git-dir')}\n", encoding="utf-8")
        env = {
            **os.environ,
            "GIT_WORK_TREE": str(ROOT),
            "DEEPSEEK_INFRA_ROOT": str(snapshot),
            "PYTHONPATH": str(snapshot),
        }
        if args.tool == "probe-pairs":
            # Both page probes must resolve file URLs from the candidate checkout.
            browser = snapshot / "tasks/native-runtime/browser_page_parity_probe.py"
            reference = browser.rename(browser.with_suffix(".archived.py"))
            browser.write_text(
                "from pathlib import Path\n"
                "from runpy import run_path\n"
                f"main = run_path({str(reference)!r})['main']\n"
                f"main.__globals__['REPO'] = Path({str(ROOT)!r})\n"
                "raise SystemExit(main())\n",
                encoding="utf-8",
            )
        path = snapshot / TOOLS[args.tool]
        if args.tool == "media-loopback-preflight":
            return subprocess.run(
                [sys.executable, "-m", "pytest", "--noconftest", str(path), *args.args],
                cwd=snapshot, env=env, check=False,
            ).returncode
        return subprocess.run([sys.executable, str(path), *args.args], cwd=ROOT, env=env, check=False).returncode


if __name__ == "__main__":
    raise SystemExit(main())
