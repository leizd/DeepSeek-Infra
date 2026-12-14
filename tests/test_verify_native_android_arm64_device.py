"""Tests for `scripts/verify_native_android_arm64_device.py`."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import struct
import zipfile
from typing import Any

import pytest

from scripts import assemble_native_5_0_evidence as assembler
from scripts import verify_native_android_arm64_device as arm64_verifier
from scripts import verify_native_android_cloud as android_cloud


def _elf_pie(machine: int, payload: bytes) -> bytes:
    header = bytearray(64)
    header[:7] = b"\x7fELF\x02\x01\x01"
    struct.pack_into("<H", header, 16, 3)  # ET_DYN (PIE)
    struct.pack_into("<H", header, 18, machine)
    return bytes(header) + payload


def _make_apks(tmp_path: Path) -> tuple[Path, Path, dict[str, str]]:
    apk = tmp_path / "native-runtime.apk"
    test_apk = tmp_path / "native-tests.apk"
    x86_probe = _elf_pie(62, b"x86-probe")
    arm64_probe = _elf_pie(183, b"arm64-probe")
    with zipfile.ZipFile(apk, "w") as zf:
        zf.writestr("lib/arm64-v8a/libdeepseekd.so", _elf_pie(183, b"go-arm64"))
        zf.writestr("lib/x86_64/libdeepseekd.so", _elf_pie(62, b"go-x86"))
    with zipfile.ZipFile(test_apk, "w") as zf:
        zf.writestr("lib/x86_64/libdeepseek_mcp_custody_probe.so", x86_probe)
        zf.writestr("lib/arm64-v8a/libdeepseek_mcp_custody_probe.so", arm64_probe)
    hashes = {
        "x86_64": hashlib.sha256(x86_probe).hexdigest(),
        "arm64-v8a": hashlib.sha256(arm64_probe).hexdigest(),
    }
    return apk, test_apk, hashes


def _custody_json(kind: str, *, probe_hash: str, api_level: int = 34, lib_dir: str = "arm64") -> str:
    probe_path = f"/data/app/~~abc/{android_cloud.APPLICATION}.test-123/lib/{lib_dir}/libdeepseek_mcp_custody_probe.so"
    case: dict[str, Any] = {
        "kind": kind,
        "api": api_level,
        "status": "PASS",
        "binarySha256": probe_hash,
        "fixtureOnly": True,
        "fullSandboxQualified": False,
        "shortControlPassed": True,
        "rootReaped": True,
        "descendantReaped": True,
        "driverExited": True,
        "lateEffectPresent": False,
        "appUid": 10234,
        "sampleElapsedMs": 3200,
        "lateEffectElapsedMs": 6800,
        "probePath": probe_path,
        "rootOutputReadyBeforeTrigger": True,
        "shortOutcome": {
            "stdout": "native Android short control completed\n",
            "stderr": "",
            "exitCode": 0,
            "error": None,
        },
        "driver": {"pid": 101, "uid": 10234, "startTicks": "1001", "session": "101"},
        "root": {"pid": 102, "uid": 10234, "startTicks": "1002", "session": "102"},
        "descendant": {"pid": 103, "uid": 10234, "startTicks": "1003", "session": "103"},
    }
    if kind == "driver-death":
        case["outcome"] = None
        case["driverExitCode"] = 137
    else:
        case["driverExitCode"] = 0
        if kind.startswith("timeout"):
            case["outcome"] = {
                "stdout": "native Android root started\n",
                "stderr": "",
                "exitCode": None,
                "error": "test run exceeded 2 seconds",
            }
        elif kind == "cancel":
            case["outcome"] = {
                "stdout": "native Android root started\n",
                "stderr": "",
                "exitCode": None,
                "error": None,
                "cancelRequested": True,
            }
        else:
            case["outcome"] = {
                "stdout": "native Android root started\nnative Android root completed\n",
                "stderr": "",
                "exitCode": 0,
                "error": None,
            }
    return json.dumps(case)


def _instrumentation_output(cases: list[str]) -> str:
    lines: list[str] = []
    for case in cases:
        cls, method = case.split("#", 1)
        lines.extend(
            [
                f"INSTRUMENTATION_STATUS: class={cls}",
                f"INSTRUMENTATION_STATUS: test={method}",
                f"INSTRUMENTATION_STATUS: numtests={len(cases)}",
                "INSTRUMENTATION_STATUS_CODE: 1",
                f"INSTRUMENTATION_STATUS: class={cls}",
                f"INSTRUMENTATION_STATUS: test={method}",
                f"INSTRUMENTATION_STATUS: numtests={len(cases)}",
                "INSTRUMENTATION_STATUS_CODE: 0",
            ]
        )
    lines.append("INSTRUMENTATION_CODE: -1")
    lines.append(f"OK ({len(cases)} tests)")
    return "\n".join(lines) + "\n"


def _patch_common(
    monkeypatch: pytest.MonkeyPatch,
    *,
    commit: str,
    cases: list[str],
    local_ai_models: bool = False,
) -> None:
    monkeypatch.setattr(
        arm64_verifier,
        "inspect_package",
        lambda _apk: {
            "sourceIdentity": {"commit": commit, "dirty": False},
            "pythonEntries": [],
            "localAiModels": local_ai_models,
            "goCompatibility": arm64_verifier.expected_android_go_compatibility(),
            "binaries": {"arm64-v8a": ["libdeepseekd.so"], "x86_64": ["libdeepseekd.so"]},
        },
    )
    def expected_cases(_root: Path, local: bool = False) -> set[str]:
        assert local == local_ai_models
        return set(cases)

    monkeypatch.setattr(android_cloud, "instrumentation_cases", expected_cases)


@pytest.mark.parametrize("local_ai_models", [False, True])
def test_physical_arm64_device_passes_and_satisfies_5_0_evidence_assembler(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    local_ai_models: bool,
) -> None:
    commit = "a" * 40
    apk, test_apk, probe_hashes = _make_apks(tmp_path)
    cases = ["com.deepseek.mobile.NativeBootTest#testBoot", "com.deepseek.mobile.NativeBootTest#testCustody"]
    if local_ai_models:
        cases.append("com.deepseek.mobile.NativeLocalAiIntegrationTest#bundledModelsChatAndRetrieveWithConnectivityDisabled")
    _patch_common(monkeypatch, commit=commit, cases=cases, local_ai_models=local_ai_models)

    build_report = tmp_path / "build-context.json"
    build_report.write_text(
        json.dumps(
            {
                "status": "PASS",
                "sourceCommit": commit,
                "runtimeApkSha256": android_cloud.digest(apk),
                "testApkSha256": android_cloud.digest(test_apk),
                "instrumentationCases": sorted(cases),
                "instrumentationCustodyProbeSha256": probe_hashes,
                "custodyFixtureInProduct": False,
            }
        ),
        encoding="utf-8",
    )

    def fake_adb(arguments: list[str], output: Path, *, serial: str | None = None, timeout: int = 120) -> str:
        output.write_text("ok\n", encoding="utf-8")
        if arguments == ["devices"]:
            return "List of devices attached\nR5CT1234567\tdevice\n"
        assert serial == "R5CT1234567"
        if arguments == ["shell", "getprop", "ro.product.cpu.abi"]:
            return "arm64-v8a"
        if arguments == ["shell", "getprop", "ro.build.version.sdk"]:
            return "34"
        if arguments == ["shell", "getprop", "ro.kernel.qemu"]:
            return ""
        if arguments == ["shell", "getprop", "ro.hardware"]:
            return "qcom"
        if arguments == ["shell", "getprop", "ro.build.characteristics"]:
            return "default"
        if arguments == ["shell", "-T", "uname", "-m"]:
            return "aarch64"
        if arguments == ["shell", "-T", "uname", "-r"]:
            return "6.1.75-android14-11"
        if arguments[0] == "install":
            if local_ai_models and arguments[-1] == str(apk):
                assert arguments[1:4] == ["--no-streaming", "-r", "-t"] and timeout == 720
            else:
                assert arguments[1:3] == ["-r", "-t"]
            return "Success"
        if arguments[:3] == ["shell", "pm", "clear"]:
            return "Success"
        if arguments[:3] == ["shell", "am", "instrument"]:
            return _instrumentation_output(cases)
        if arguments[:4] == ["shell", "-T", "run-as", android_cloud.APPLICATION]:
            target_file = arguments[-1]
            if target_file.startswith("files/mcp-custody-"):
                kind = target_file.removeprefix("files/mcp-custody-").removesuffix(".json")
                return _custody_json(kind, probe_hash=probe_hashes["arm64-v8a"], api_level=34)
            return "native runtime log line\n"
        if arguments[:2] == ["logcat", "-d"]:
            return "logcat tail\n"
        raise AssertionError(f"Unexpected adb args: {arguments}")

    monkeypatch.setattr(arm64_verifier, "adb_device", fake_adb)

    out_dir = tmp_path / "arm64-out"
    code = arm64_verifier.main(
        [
            "--root",
            str(tmp_path),
            "--apk",
            str(apk),
            "--test-apk",
            str(test_apk),
            "--expected-commit",
            commit,
            "--build-report",
            str(build_report),
            "--output",
            str(out_dir),
        ]
    )
    assert code == 0
    result = json.loads((out_dir / "result.json").read_text(encoding="utf-8"))
    assert result["status"] == "PASS"
    assert result["sourceCommit"] == commit
    assert result["testedRevision"] == commit
    assert result["deviceABI"] == "arm64-v8a"
    assert result["apiLevel"] == 34
    assert result["physicalDeviceVerified"] is True
    assert result["deviceExecutionVerified"] is True
    assert result["arm64DeviceExecutionVerified"] is True
    assert result["zeroPythonVerified"] is True
    assert result["apkPythonEntries"] == []
    assert result["custodyFixtureInProduct"] is False
    assert result["executedTestCount"] == len(cases)
    assert result["localAiModelsVerified"] is local_ai_models
    assert len(result["actualAppUidCustodyCases"]) == len(android_cloud.MCP_CUSTODY_KINDS)
    # Direct compatibility contract with the 5.0 evidence assembler.
    assert assembler._validate_platform_report("android_arm64_device", result) is None


@pytest.mark.parametrize(
    ("abi", "kernel_m", "qemu", "hardware", "expected_msg"),
    [
        ("x86_64", "x86_64", "1", "ranchu", "Physical ARM64 device required"),
        ("arm64-v8a", "aarch64", "1", "ranchu", "Emulator target refused"),
        ("arm64-v8a", "aarch64", "", "goldfish", "Emulator target refused"),
    ],
)
def test_refuses_emulators_and_non_arm64_targets(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    abi: str,
    kernel_m: str,
    qemu: str,
    hardware: str,
    expected_msg: str,
) -> None:
    commit = "b" * 40
    apk, test_apk, _ = _make_apks(tmp_path)
    _patch_common(monkeypatch, commit=commit, cases=["com.deepseek.mobile.T#t"])

    def fake_adb(arguments: list[str], output: Path, *, serial: str | None = None, timeout: int = 120) -> str:
        output.write_text("ok\n", encoding="utf-8")
        if arguments == ["devices"]:
            return "List of devices attached\nemulator-5554\tdevice\n"
        if arguments == ["shell", "getprop", "ro.product.cpu.abi"]:
            return abi
        if arguments == ["shell", "getprop", "ro.build.version.sdk"]:
            return "34"
        if arguments == ["shell", "getprop", "ro.kernel.qemu"]:
            return qemu
        if arguments == ["shell", "getprop", "ro.hardware"]:
            return hardware
        if arguments == ["shell", "getprop", "ro.build.characteristics"]:
            return "default"
        if arguments == ["shell", "-T", "uname", "-m"]:
            return kernel_m
        if arguments == ["shell", "-T", "uname", "-r"]:
            return "6.1.0"
        raise AssertionError(f"Unexpected adb args: {arguments}")

    monkeypatch.setattr(arm64_verifier, "adb_device", fake_adb)

    report = arm64_verifier.run_arm64_device(
        root=tmp_path,
        apk=apk,
        test_apk=test_apk,
        expected_commit=commit,
        output=tmp_path / "out",
    )
    assert report["status"] == "FAIL"
    assert report["arm64DeviceExecutionVerified"] is False
    assert expected_msg in report["error"]


def test_refuses_x86_64_custody_probe_path_on_arm64_device(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    commit = "c" * 40
    apk, test_apk, probe_hashes = _make_apks(tmp_path)
    cases = ["com.deepseek.mobile.T#t"]
    _patch_common(monkeypatch, commit=commit, cases=cases)

    def fake_adb(arguments: list[str], output: Path, *, serial: str | None = None, timeout: int = 120) -> str:
        output.write_text("ok\n", encoding="utf-8")
        if arguments == ["devices"]:
            return "List of devices attached\nDEV1\tdevice\n"
        if arguments == ["shell", "getprop", "ro.product.cpu.abi"]:
            return "arm64-v8a"
        if arguments == ["shell", "getprop", "ro.build.version.sdk"]:
            return "34"
        if arguments == ["shell", "getprop", "ro.kernel.qemu"]:
            return ""
        if arguments == ["shell", "getprop", "ro.hardware"]:
            return "qcom"
        if arguments == ["shell", "getprop", "ro.build.characteristics"]:
            return "default"
        if arguments == ["shell", "-T", "uname", "-m"]:
            return "aarch64"
        if arguments == ["shell", "-T", "uname", "-r"]:
            return "6.1.75"
        if arguments[:2] == ["install", "-r"] or arguments[:3] == ["shell", "pm", "clear"]:
            return "Success"
        if arguments[:3] == ["shell", "am", "instrument"]:
            return _instrumentation_output(cases)
        if arguments[:4] == ["shell", "-T", "run-as", android_cloud.APPLICATION]:
            target_file = arguments[-1]
            if target_file.startswith("files/mcp-custody-"):
                kind = target_file.removeprefix("files/mcp-custody-").removesuffix(".json")
                return _custody_json(kind, probe_hash=probe_hashes["arm64-v8a"], api_level=34, lib_dir="x86_64")
            return ""
        if arguments[:2] == ["logcat", "-d"]:
            return ""
        raise AssertionError(f"Unexpected adb args: {arguments}")

    monkeypatch.setattr(arm64_verifier, "adb_device", fake_adb)

    report = arm64_verifier.run_arm64_device(
        root=tmp_path,
        apk=apk,
        test_apk=test_apk,
        expected_commit=commit,
        output=tmp_path / "out",
    )
    assert report["status"] == "FAIL"
    assert report["arm64DeviceExecutionVerified"] is False
    assert "ARM64 native output barrier" in report["error"]
