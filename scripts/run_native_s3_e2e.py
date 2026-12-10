#!/usr/bin/env python3
"""Provision real MinIO for Rust bytes, federation recovery, and Go control tests."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time
from typing import Any
import uuid

import boto3
from botocore.config import Config

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))
if str(ROOT / "tests") not in sys.path:
    sys.path.insert(0, str(ROOT / "tests"))

from real_storage_environment import ENDPOINT_NAMES, RealStorageEnvironment  # noqa: E402
from deepseek_infra.infra.diagnostics.native_s3_evidence import REPORT_SCHEMA, REQUIRED_CASES, complete_provider_run  # noqa: E402
from scripts.release_evidence import stamp_release_report  # noqa: E402
from scripts.rust_build import cache_environment, run_guarded  # noqa: E402

def _sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def build_report(
    *,
    worker_sha256: str,
    worker_bytes: int,
    federation_node_sha256: str,
    federation_node_bytes: int,
    cargo_version: str,
    go_version: str,
    steps: list[dict[str, Any]],
) -> dict[str, Any]:
    """Assemble a stamped report from recorded real-provider test executions."""
    payload: dict[str, Any] = {
        "schema": REPORT_SCHEMA,
        "ok": complete_provider_run(steps),
        "scope": (
            "isolated 5-MinIO provider qualification (3-MinIO storage/Go control + "
            "2-fleet/4-MinIO federation SIGKILL, credential rotation, and signed proofs)"
        ),
        "binaries": {
            "deepseek-worker": {
                "sha256": worker_sha256,
                "bytes": worker_bytes,
            },
            "deepseek-federation-node": {
                "sha256": federation_node_sha256,
                "bytes": federation_node_bytes,
            },
        },
        "toolchain": {
            "cargo": cargo_version,
            "go": go_version,
        },
        "steps": steps,
    }
    return stamp_release_report(payload, root=ROOT)


def _provider_step(name: str, process: subprocess.CompletedProcess[str], started: float, *, go: bool = False) -> dict[str, Any]:
    print(process.stdout, end="", flush=True)
    print(process.stderr, end="", file=sys.stderr, flush=True)
    skip_detected = False
    if go:
        events = [json.loads(line) for line in process.stdout.splitlines()]
        passed = [event["Test"] for event in events if event.get("Action") == "pass" and "Test" in event]
        skip_detected = any(event.get("Action") == "skip" for event in events)
    else:
        passed = re.findall(r"^test (\S+) \.\.\. ok\s*$", process.stdout, flags=re.MULTILINE)
        skip_detected = re.search(r"^test \S+ \.\.\. ignored\b", process.stdout, flags=re.MULTILINE) is not None
    exit_code = process.returncode
    if not exit_code and (skip_detected or not REQUIRED_CASES[name] <= set(passed) or len(set(passed)) != len(passed)):
        print(f"{name}: required provider cases did not all execute and pass", file=sys.stderr, flush=True)
        exit_code = 1
    return {
        "name": name,
        "exitCode": exit_code,
        "durationSeconds": round(time.monotonic() - started, 3),
        "passedCases": sorted(passed),
    }


def _create_bucket(
    endpoint: str,
    bucket: str,
    *,
    access_key: str,
    secret_key: str,
    versioned: bool = False,
) -> None:
    # Administrative setup only. No Python put/get/copy/hash of payloads.
    client = boto3.client(
        "s3",
        endpoint_url=endpoint,
        region_name="us-east-1",
        aws_access_key_id=access_key,
        aws_secret_access_key=secret_key,
        config=Config(retries={"max_attempts": 0}, proxies={}, s3={"addressing_style": "path"}),
    )
    client.create_bucket(Bucket=bucket)
    if versioned:
        client.put_bucket_versioning(Bucket=bucket, VersioningConfiguration={"Status": "Enabled"})


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--toolchain", help="rustup toolchain override (without the leading +)")
    parser.add_argument("--out", type=Path, help="optional path to write native provider evidence JSON")
    options = parser.parse_args(argv)

    cargo = ["cargo", *([f"+{options.toolchain}"] if options.toolchain else [])]
    build_env = cache_environment(ROOT, toolchain=options.toolchain or "current")
    command1 = [
        *cargo,
        "test",
        "--locked",
        "-p",
        "deepseek-storage",
        "--features",
        "s3-e2e",
        "--test",
        "s3_provider",
    ]
    command2 = [
        *cargo,
        "test",
        "--locked",
        "-p",
        "deepseek-worker",
        "--features",
        "s3-e2e",
        "--test",
        "authorized_storage_provider",
    ]
    command3 = [
        "go",
        "test",
        "-tags=integration",
        "-race",
        "-run",
        "^(TestRustWorkerPromotedControlWritesAndRecoversRealProviders|TestRustWorkerControllerTakeoverAndSignerRotationRealProviders)$",
        "-count=1",
        "-json",
        "-timeout=15m",
        "./internal/worker",
    ]
    command4 = [
        *cargo,
        "test",
        "--locked",
        "-p",
        "deepseek-worker",
        "--features",
        "s3-e2e",
        "--test",
        "federation_two_fleet_provider",
    ]

    with tempfile.TemporaryDirectory(prefix="deepseek-native-s3-") as directory:
        # Keep the actual default production binary separate from test features.
        # Build before provisioning: provider lifetime is bounded by the tests.
        run_guarded(
            [*cargo, "build", "--locked", "-p", "deepseek-worker", "--bins"],
            cwd=ROOT / "rust",
            env=build_env,
            check=True,
            timeout=1200,
        )
        metadata = json.loads(
            subprocess.run(
                [*cargo, "metadata", "--locked", "--no-deps", "--format-version=1"],
                cwd=ROOT / "rust",
                env=build_env,
                check=True,
                capture_output=True,
                text=True,
                timeout=60,
            ).stdout
        )
        suffix = ".exe" if os.name == "nt" else ""
        build_directory = Path(metadata["target_directory"]) / "debug"
        # Keep execution in the build tree, including on Windows where identical
        # executables from workspace artifacts can be denied directory writes.
        binary_directory = tempfile.TemporaryDirectory(prefix="provider-default-", dir=build_directory)
        try:
            worker_bin = Path(binary_directory.name) / f"deepseek-worker{suffix}"
            signer_bin = Path(binary_directory.name) / f"deepseek-control-signer-init{suffix}"
            fed_bin = Path(binary_directory.name) / f"deepseek-federation-node{suffix}"
            shutil.copy2(build_directory / f"deepseek-worker{suffix}", worker_bin)
            shutil.copy2(build_directory / f"deepseek-control-signer-init{suffix}", signer_bin)
            shutil.copy2(build_directory / f"deepseek-federation-node{suffix}", fed_bin)

            worker_sha256 = _sha256_file(worker_bin)
            worker_bytes = worker_bin.stat().st_size
            fed_sha256 = _sha256_file(fed_bin)
            fed_bytes = fed_bin.stat().st_size
            cargo_version = subprocess.run(
                [*cargo, "--version"],
                check=True,
                capture_output=True,
                text=True,
                timeout=60,
            ).stdout.strip()
            go_version = subprocess.run(
                ["go", "version"],
                check=True,
                capture_output=True,
                text=True,
                timeout=60,
            ).stdout.strip()
            print(
                json.dumps(
                    {
                        "schema": "native-s3-default-worker-input-v1",
                        "production_binary_sha256": worker_sha256,
                        "production_binary_bytes": worker_bytes,
                        "federation_node_sha256": fed_sha256,
                        "federation_node_bytes": fed_bytes,
                        "cargo_version": cargo_version,
                        "go_version": go_version,
                        "scope": "isolated provider qualification; default binary built without test features",
                    }
                ),
                flush=True,
            )

            run_guarded([*command1, "--no-run"], cwd=ROOT / "rust", env=build_env, check=True, timeout=1200)
            run_guarded([*command2, "--no-run"], cwd=ROOT / "rust", env=build_env, check=True, timeout=1200)
            run_guarded([*command4, "--no-run"], cwd=ROOT / "rust", env=build_env, check=True, timeout=1200)
            harness = RealStorageEnvironment.acquire(ROOT, Path(directory))
        except BaseException:
            binary_directory.cleanup()
            raise

        steps_log: list[dict[str, Any]] = []
        exit_code = 0
        try:
            environment = {**build_env, **harness.values}
            environment["DEEPSEEK_TEST_RUST_WORKER_BINARY"] = str(worker_bin)
            environment["DEEPSEEK_TEST_FEDERATION_NODE_BINARY"] = str(fed_bin)

            endpoints_a = [environment[name] for name in ENDPOINT_NAMES[:3]]
            endpoints_b = [environment[name] for name in ENDPOINT_NAMES[3:5]]
            bucket = f"native-s3-{uuid.uuid4().hex}"
            fed_bucket = f"native-fed-{uuid.uuid4().hex}"

            ak_a = environment["AWS_ACCESS_KEY_ID"]
            sk_a = environment["AWS_SECRET_ACCESS_KEY"]
            ak_b = environment["FEDERATION_MINIO_ROOT_USER"]
            sk_b = environment["FEDERATION_MINIO_ROOT_PASSWORD"]

            for index, endpoint in enumerate(endpoints_a):
                _create_bucket(endpoint, bucket, access_key=ak_a, secret_key=sk_a, versioned=(index == 2))
            for endpoint in endpoints_a[:2]:
                _create_bucket(endpoint, fed_bucket, access_key=ak_a, secret_key=sk_a)
            for endpoint in endpoints_b:
                _create_bucket(endpoint, fed_bucket, access_key=ak_b, secret_key=sk_b)

            environment["DEEPSEEK_NATIVE_S3_ENDPOINTS"] = ",".join(endpoints_a)
            environment["DEEPSEEK_NATIVE_S3_BUCKET"] = bucket
            environment["DEEPSEEK_TEST_VERSIONED_PROVIDER_INDEX"] = "2"
            environment["DEEPSEEK_NATIVE_FED_FLEET_A_ENDPOINTS"] = ",".join(endpoints_a[:2])
            environment["DEEPSEEK_NATIVE_FED_FLEET_B_ENDPOINTS"] = ",".join(endpoints_b)
            environment["DEEPSEEK_NATIVE_FED_BUCKET"] = fed_bucket
            environment["DEEPSEEK_REQUIRE_REAL_S3_TESTS"] = "1"

            # Prove native transport ignores ambient proxies, even without NO_PROXY.
            for variable in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"):
                environment[variable] = "http://127.0.0.1:1"
            environment["NO_PROXY"] = environment["no_proxy"] = ""

            rust_specs: list[tuple[str, list[str], int]] = [
                ("rust_s3_provider", command1, 300),
                ("rust_authorized_storage_provider", command2, 300),
                ("rust_federation_two_fleet_provider", command4, 480),
            ]

            for name, cmd, timeout_s in rust_specs:
                started = time.monotonic()
                proc = run_guarded(cmd, cwd=ROOT / "rust", env=environment, capture_output=True, text=True, timeout=timeout_s)
                step = _provider_step(name, proc, started)
                steps_log.append(step)
                if step["exitCode"]:
                    exit_code = step["exitCode"]
                    break

            if exit_code == 0:
                environment["CGO_ENABLED"] = "1"
                environment["GOTOOLCHAIN"] = "local"
                started = time.monotonic()
                proc = subprocess.run(command3, cwd=ROOT / "go", env=environment, capture_output=True, text=True, timeout=1500)
                step = _provider_step("go_promoted_control_real_providers", proc, started, go=True)
                steps_log.append(step)
                exit_code = step["exitCode"]

            if options.out is not None:
                out_path = options.out if options.out.is_absolute() else ROOT / options.out
                report = build_report(
                    worker_sha256=worker_sha256,
                    worker_bytes=worker_bytes,
                    federation_node_sha256=fed_sha256,
                    federation_node_bytes=fed_bytes,
                    cargo_version=cargo_version,
                    go_version=go_version,
                    steps=steps_log,
                )
                out_path.parent.mkdir(parents=True, exist_ok=True)
                out_path.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8", newline="\n")

            return exit_code
        finally:
            try:
                harness.close()
            finally:
                binary_directory.cleanup()


if __name__ == "__main__":
    raise SystemExit(main())
