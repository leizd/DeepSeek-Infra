"""Offline unit tests for `scripts/run_native_s3_e2e.py`."""

from __future__ import annotations

import json
from pathlib import Path
from subprocess import CompletedProcess
from types import SimpleNamespace
from typing import Any

import pytest

from scripts import run_native_s3_e2e as s3_e2e
from deepseek_infra.infra.diagnostics.native_s3_evidence import REQUIRED_CASES, complete_provider_run, valid_provider_report


def test_build_report_passes_only_when_all_steps_pass() -> None:
    steps = [
        {"name": name, "exitCode": 0, "durationSeconds": 1.2, "passedCases": sorted(cases)}
        for name, cases in REQUIRED_CASES.items()
    ]
    passed = s3_e2e.build_report(
        worker_sha256="a" * 64,
        worker_bytes=1024,
        federation_node_sha256="b" * 64,
        federation_node_bytes=2048,
        cargo_version="cargo 1.85.0",
        go_version="go version go1.27.1 linux/amd64",
        steps=steps,
    )
    assert passed["schema"] == s3_e2e.REPORT_SCHEMA
    assert passed["ok"] is True
    assert passed["status"] == "PASS"
    assert valid_provider_report(passed)
    assert not valid_provider_report({**passed, "status": "FAIL"})
    legacy_steps = [{"name": name, "exitCode": 0} for name in REQUIRED_CASES]
    assert valid_provider_report({**passed, "steps": legacy_steps}, require_case_results=False)
    assert not valid_provider_report({**passed, "steps": legacy_steps})
    assert not valid_provider_report({**passed, "steps": [legacy_steps[0], *legacy_steps[:-1]]}, require_case_results=False)
    assert passed["binaries"]["deepseek-federation-node"]["sha256"] == "b" * 64

    failed = s3_e2e.build_report(
        worker_sha256="a" * 64,
        worker_bytes=1024,
        federation_node_sha256="b" * 64,
        federation_node_bytes=2048,
        cargo_version="cargo 1.85.0",
        go_version="go version go1.27.1 linux/amd64",
        steps=[{**steps[0], "exitCode": 1}, *steps[1:]],
    )
    assert failed["ok"] is False
    assert failed["status"] == "FAIL"
    assert not complete_provider_run(None)
    assert not complete_provider_run(steps[:-1])
    assert not complete_provider_run([steps[0], *steps[:-1]])
    assert not complete_provider_run([None, *steps[1:]])
    assert not complete_provider_run([{**steps[0], "passedCases": ""}, *steps[1:]])
    assert not complete_provider_run([{**steps[0], "passedCases": [1]}, *steps[1:]])
    assert not complete_provider_run([{**steps[0], "passedCases": []}, *steps[1:]])
    assert not complete_provider_run([{**steps[0], "passedCases": ["f", "f"]}, *steps[1:]])


def test_go_success_requires_named_tests_and_rejects_skips() -> None:
    suite = "go_promoted_control_real_providers"
    events = [json.dumps({"Action": "pass", "Test": name}) for name in REQUIRED_CASES[suite]]
    process = CompletedProcess([], 0, "\n".join(events), "")
    assert s3_e2e._provider_step(suite, process, 0, go=True)["exitCode"] == 0
    process.stdout = "\n".join([*events, '{"Action":"skip","Test":"child"}'])
    assert s3_e2e._provider_step(suite, process, 0, go=True)["exitCode"] == 1
    process.stdout = '{"Action":"pass","Package":"worker"}'
    assert s3_e2e._provider_step(suite, process, 0, go=True)["exitCode"] == 1


def test_main_provisions_five_buckets_writes_report_and_fails_closed(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    target_dir = tmp_path / "rust-target"
    debug_dir = target_dir / "debug"
    debug_dir.mkdir(parents=True)
    suffix = ".exe" if s3_e2e.os.name == "nt" else ""
    for stem in ("deepseek-worker", "deepseek-control-signer-init", "deepseek-federation-node"):
        (debug_dir / f"{stem}{suffix}").write_bytes(stem.encode("utf-8"))

    created_buckets: list[tuple[str, str, str, bool]] = []

    def fake_create_bucket(
        endpoint: str,
        bucket: str,
        *,
        access_key: str,
        secret_key: str,
        versioned: bool = False,
    ) -> None:
        _ = secret_key
        created_buckets.append((endpoint, bucket, access_key, versioned))

    harness_closed = False

    class _FakeHarness:
        values = {
            "DEEPSEEK_TEST_S3_ENDPOINT_A": "http://127.0.0.1:9101",
            "DEEPSEEK_TEST_S3_ENDPOINT_B": "http://127.0.0.1:9102",
            "DEEPSEEK_TEST_S3_ENDPOINT_C": "http://127.0.0.1:9103",
            "DEEPSEEK_TEST_S3_ENDPOINT_D": "http://127.0.0.1:9104",
            "DEEPSEEK_TEST_S3_ENDPOINT_E": "http://127.0.0.1:9105",
            "AWS_ACCESS_KEY_ID": "fleet-a-ak",
            "AWS_SECRET_ACCESS_KEY": "fleet-a-sk",
            "FEDERATION_MINIO_ROOT_USER": "fleet-b-ak",
            "FEDERATION_MINIO_ROOT_PASSWORD": "fleet-b-sk",
        }

        def close(self) -> None:
            nonlocal harness_closed
            harness_closed = True

    executed_envs: list[dict[str, str]] = []
    executed_cmds: list[list[str]] = []

    def fake_run_guarded(cmd: list[str], *, cwd: Path, env: dict[str, str], timeout: int, **kwargs: Any) -> Any:
        _ = cwd, timeout
        stdout = ""
        if kwargs.get("capture_output"):
            executed_envs.append(dict(env))
            executed_cmds.append(list(cmd))
            suite = f"rust_{cmd[-1]}"
            stdout = "\n".join(f"test {name} ... ok" for name in REQUIRED_CASES[suite])
        return SimpleNamespace(returncode=0, stdout=stdout, stderr="")

    real_subproc_run = s3_e2e.subprocess.run

    def fake_subproc_run(cmd: list[str], **kwargs: Any) -> Any:
        if cmd[:1] == ["git"]:
            return real_subproc_run(cmd, **kwargs)
        if cmd[:2] == ["cargo", "metadata"]:
            return SimpleNamespace(returncode=0, stdout=json.dumps({"target_directory": str(target_dir)}))
        if cmd[:2] == ["cargo", "--version"]:
            return SimpleNamespace(returncode=0, stdout="cargo 1.85.0\n")
        if cmd[:2] == ["go", "version"]:
            return SimpleNamespace(returncode=0, stdout="go version go1.27.1 linux/amd64\n")
        if cmd[:2] == ["go", "test"]:
            executed_envs.append(dict(kwargs["env"]))
            executed_cmds.append(list(cmd))
            return SimpleNamespace(returncode=2, stdout="", stderr="")
        raise AssertionError(f"unexpected subprocess command: {cmd}")

    monkeypatch.setattr(s3_e2e, "cache_environment", lambda root, toolchain="current": {"PATH": "x"})
    monkeypatch.setattr(s3_e2e, "run_guarded", fake_run_guarded)
    monkeypatch.setattr(s3_e2e.subprocess, "run", fake_subproc_run)
    monkeypatch.setattr(s3_e2e.RealStorageEnvironment, "acquire", classmethod(lambda cls, root, d: _FakeHarness()))
    monkeypatch.setattr(s3_e2e, "_create_bucket", fake_create_bucket)

    out_path = tmp_path / "evidence.json"
    code = s3_e2e.main(["--out", str(out_path)])

    assert code == 2
    assert harness_closed is True
    assert len(executed_envs) == 4
    fed_env = executed_envs[2]
    assert fed_env["DEEPSEEK_NATIVE_FED_FLEET_A_ENDPOINTS"] == "http://127.0.0.1:9101,http://127.0.0.1:9102"
    assert fed_env["DEEPSEEK_NATIVE_FED_FLEET_B_ENDPOINTS"] == "http://127.0.0.1:9104,http://127.0.0.1:9105"
    assert fed_env["DEEPSEEK_NATIVE_FED_BUCKET"].startswith("native-fed-")
    assert any("ControllerTakeoverAndSignerRotation" in " ".join(cmd) for cmd in executed_cmds)
    assert len(created_buckets) == 7
    assert any(ep == "http://127.0.0.1:9104" and ak == "fleet-b-ak" for ep, _, ak, _ in created_buckets)

    report = json.loads(out_path.read_text(encoding="utf-8"))
    assert report["schema"] == s3_e2e.REPORT_SCHEMA
    assert report["ok"] is False
    assert report["status"] == "FAIL"
    assert [s["name"] for s in report["steps"]] == [
        "rust_s3_provider",
        "rust_authorized_storage_provider",
        "rust_federation_two_fleet_provider",
        "go_promoted_control_real_providers",
    ]
    assert [s["exitCode"] for s in report["steps"]] == [0, 0, 0, 2]
