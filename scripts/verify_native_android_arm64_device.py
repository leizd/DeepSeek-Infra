#!/usr/bin/env python3
"""Verify packaged two-ABI native Android APKs on a real physical arm64-v8a device.

Runs the full instrumentation and app-UID MCP custody corpus against an
adb-attached physical arm64-v8a Android device (refusing x86_64 or emulator
targets) and writes an exact-commit report consumed by
`scripts/assemble_native_5_0_evidence.py`.
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import json
from pathlib import Path
import re
import subprocess
import sys
import zipfile
import struct
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
for _directory in (ROOT, ROOT / "scripts"):
    if str(_directory) not in sys.path:
        sys.path.insert(0, str(_directory))

from scripts import verify_native_android_cloud as android_cloud  # noqa: E402
from scripts.build_android_native import expected_android_go_compatibility  # noqa: E402
from scripts.check_native_android_package import inspect_package  # noqa: E402

REPORT_KIND = "native-android-arm64-device-v1"
EMULATOR_HARDWARE_NAMES = frozenset({"goldfish", "ranchu", "cutf_cvm", "vbox86", "vsoc_x86", "vsoc_arm64"})
MIN_SUPPORTED_API_LEVEL = 24


def adb_device(
    arguments: list[str],
    output: Path,
    *,
    serial: str | None = None,
    timeout: int = 120,
) -> str:
    cmd = ["adb", *(["-s", serial] if serial else []), *arguments]
    result = subprocess.run(cmd, capture_output=True, timeout=timeout)
    output.write_bytes(result.stdout + result.stderr)
    if result.returncode != 0:
        raise ValueError("ADB command failed; inspect " + output.name)
    return result.stdout.decode("utf-8", errors="replace").strip()


def resolve_connected_serial(serial: str | None, output: Path) -> str:
    """Resolve the single attached online adb serial (or validate an explicit serial)."""
    listing = adb_device(["devices"], output / "adb-devices.log", serial=None, timeout=30)
    online: list[str] = []
    for line in listing.splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("List of devices"):
            continue
        parts = stripped.split()
        if len(parts) >= 2 and parts[1] == "device":
            online.append(parts[0])
    if serial:
        if serial not in online:
            raise ValueError(f"Requested adb device {serial!r} is not online (found: {online})")
        return serial
    if len(online) != 1:
        raise ValueError(f"Expected exactly 1 online adb device when --serial is omitted, found {len(online)}: {online}")
    return online[0]


def verify_physical_arm64_target(output: Path, *, serial: str) -> dict[str, Any]:
    """Fail closed unless the adb target is a physical arm64-v8a Android device."""
    abi = adb_device(["shell", "getprop", "ro.product.cpu.abi"], output / "device-abi.log", serial=serial, timeout=30)
    sdk_raw = adb_device(["shell", "getprop", "ro.build.version.sdk"], output / "api-level.log", serial=serial, timeout=30)
    qemu = adb_device(["shell", "getprop", "ro.kernel.qemu"], output / "device-qemu.log", serial=serial, timeout=30)
    hardware = adb_device(["shell", "getprop", "ro.hardware"], output / "device-hardware.log", serial=serial, timeout=30)
    characteristics = adb_device(
        ["shell", "getprop", "ro.build.characteristics"],
        output / "device-characteristics.log",
        serial=serial,
        timeout=30,
    )
    kernel_machine = adb_device(["shell", "-T", "uname", "-m"], output / "device-kernelMachine.log", serial=serial, timeout=30)
    kernel_release = adb_device(["shell", "-T", "uname", "-r"], output / "device-kernelRelease.log", serial=serial, timeout=30)

    if abi != "arm64-v8a":
        raise ValueError(f"Physical ARM64 device required (ro.product.cpu.abi={abi!r}, expected 'arm64-v8a')")
    if kernel_machine != "aarch64":
        raise ValueError(f"Physical ARM64 kernel required (uname -m={kernel_machine!r}, expected 'aarch64')")
    if not sdk_raw.isdigit() or int(sdk_raw) < MIN_SUPPORTED_API_LEVEL:
        raise ValueError(f"Unsupported Android API level {sdk_raw!r}; minimum is {MIN_SUPPORTED_API_LEVEL}")
    if qemu == "1" or hardware.lower() in EMULATOR_HARDWARE_NAMES or "emulator" in characteristics.lower():
        raise ValueError(
            f"Emulator target refused for physical ARM64 device gate "
            f"(qemu={qemu!r}, hardware={hardware!r}, characteristics={characteristics!r})"
        )

    return {
        "deviceABI": abi,
        "apiLevel": int(sdk_raw),
        "hardware": hardware[:128],
        "kernelMachine": kernel_machine[:128],
        "kernelRelease": kernel_release[:256],
        "physicalDeviceVerified": True,
    }


def collect_arm64_custody_reports(
    output: Path,
    *,
    expected_hash: str,
    api_level: int,
    serial: str,
) -> list[dict[str, Any]]:
    """Collect and strictly validate all 5 MCP custody cases for arm64-v8a."""
    cases: list[dict[str, Any]] = []
    for kind in android_cloud.MCP_CUSTODY_KINDS:
        name = f"mcp-custody-{kind}.json"
        text = adb_device(
            ["shell", "-T", "run-as", android_cloud.APPLICATION, "tail", "-c", "65537", "files/" + name],
            output / name,
            serial=serial,
            timeout=15,
        )
        if len(text.encode("utf-8")) > 65536:
            raise ValueError("Custody observation exceeded the bound")
        case = json.loads(text)
        if (
            case.get("kind") != kind
            or case.get("api") != api_level
            or case.get("status") != "PASS"
            or case.get("binarySha256") != expected_hash
            or case.get("fixtureOnly") is not True
            or case.get("fullSandboxQualified") is not False
            or case.get("shortControlPassed") is not True
            or case.get("rootReaped") is not True
            or case.get("descendantReaped") is not True
            or case.get("driverExited") is not True
            or case.get("lateEffectPresent") is not False
            or not isinstance(case.get("appUid"), int)
            or case["appUid"] < 10000
            or case.get("sampleElapsedMs", 0) < 3000
            or case.get("lateEffectElapsedMs", 0) < 6500
        ):
            raise ValueError("Actual Android ARM64 custody observation did not qualify: " + kind)

        probe_path = str(case.get("probePath") or "")
        if (
            not re.fullmatch(
                r"/data/app/[A-Za-z0-9_./=+~\-]+/lib/arm64/libdeepseek_mcp_custody_probe\.so",
                probe_path,
            )
            or "/" + android_cloud.APPLICATION + ".test" not in probe_path
            or case.get("rootOutputReadyBeforeTrigger") is not True
        ):
            raise ValueError("ARM64 native output barrier or actual test-APK probe path is missing")

        loader_warning = (
            f"WARNING: linker: {probe_path}: unsupported flags DT_FLAGS_1=0x8000001\n" if api_level == 24 else ""
        )
        short = case.get("shortOutcome")
        if (
            not isinstance(short, dict)
            or short.get("stdout") != "native Android short control completed\n"
            or short.get("stderr") != loader_warning
            or short.get("exitCode") != 0
            or short.get("error") is not None
        ):
            raise ValueError("Actual ARM64 short control or exact platform loader diagnostic did not qualify")

        identities = [case[role] for role in ("driver", "root", "descendant")]
        if len({identity["pid"] for identity in identities}) != 3:
            raise ValueError("Reused Android fixture identities")
        for identity in identities:
            if (
                not isinstance(identity["pid"], int)
                or identity["pid"] <= 0
                or identity.get("uid") != case["appUid"]
                or not re.fullmatch(r"[1-9][0-9]*", identity.get("startTicks", ""))
            ):
                raise ValueError("Native child identity is not bound to the app UID")

        if kind != "timeout-regular":
            if (
                case["root"]["session"] == case["descendant"]["session"]
                or str(case["descendant"]["pid"]) != case["descendant"]["session"]
            ):
                raise ValueError("Detached Android session was not actually observed")

        outcome = case.get("outcome")
        if kind == "driver-death":
            if outcome is not None or not isinstance(case.get("driverExitCode"), int) or case["driverExitCode"] == 0:
                raise ValueError("Actual Android parent death was not observed")
        else:
            if case.get("driverExitCode") != 0 or not isinstance(outcome, dict) or outcome.get("stderr") != loader_warning * 2:
                raise ValueError("Android native runner did not complete normally")
            if "native Android root started" not in outcome.get("stdout", ""):
                raise ValueError("Android root output was lost")
            if kind.startswith("timeout"):
                if outcome.get("error") != "test run exceeded 2 seconds" or outcome.get("exitCode") is not None:
                    raise ValueError("Original Android timeout result was lost")
            elif kind == "cancel":
                if outcome.get("error") is not None or outcome.get("exitCode") is not None or outcome.get("cancelRequested") is not True:
                    raise ValueError("Actual Android cancellation result was lost")
            elif (
                outcome.get("error") is not None
                or outcome.get("exitCode") != 0
                or "native Android root completed" not in outcome.get("stdout", "")
            ):
                raise ValueError("Original Android root success result was lost")
        cases.append(case)
    return cases


def collect_device_runtime_logs(output: Path, *, serial: str) -> list[dict[str, str]]:
    results: list[dict[str, str]] = []
    for service in ("native-launcher", "gateway", "control", "worker"):
        path = output / f"runtime-{service}.log"
        try:
            adb_device(
                ["shell", "-T", "run-as", android_cloud.APPLICATION, "tail", "-c", "131072", f"app_native-logs/{service}.log"],
                path,
                serial=serial,
                timeout=15,
            )
            state = "COLLECTED"
        except (ValueError, OSError, subprocess.SubprocessError):
            state = "UNAVAILABLE"
        results.append({"service": service, "status": state, "path": path.name})
    return results


def verify_apk_package_binding(
    *,
    root: Path,
    apk: Path,
    test_apk: Path,
    expected_commit: str,
    build_report_path: Path | None,
) -> dict[str, Any]:
    if not re.fullmatch(r"[0-9a-f]{40}", expected_commit):
        raise ValueError("expected_commit must be a 40-character lowercase git SHA")
    package = inspect_package(apk)
    source_id = package.get("sourceIdentity") or {}
    if source_id.get("commit") != expected_commit or source_id.get("dirty") is not False:
        raise ValueError("Packaged APK sourceIdentity does not match clean expected_commit")
    if package.get("pythonEntries") != []:
        raise ValueError(f"Production APK contains Python entries: {package.get('pythonEntries')!r}")
    if json.dumps(package.get("goCompatibility"), sort_keys=True) != json.dumps(
        expected_android_go_compatibility(), sort_keys=True
    ):
        raise ValueError("Packaged Android Go standard-library variant is missing or unreviewed")

    runtime_sha = android_cloud.digest(apk)
    test_sha = android_cloud.digest(test_apk)
    probe_hashes = android_cloud.custody_probe_hashes(apk, test_apk)
    local_ai_models = package.get("localAiModels") is True
    expected_cases = sorted(android_cloud.instrumentation_cases(root, local_ai_models))

    if build_report_path is not None:
        supplied = json.loads(build_report_path.read_text(encoding="utf-8"))
        checks = {
            "status": "PASS",
            "sourceCommit": expected_commit,
            "runtimeApkSha256": runtime_sha,
            "testApkSha256": test_sha,
            "instrumentationCases": expected_cases,
            "instrumentationCustodyProbeSha256": probe_hashes,
            "custodyFixtureInProduct": False,
        }
        for key, expected_val in checks.items():
            if supplied.get(key) != expected_val:
                raise ValueError(f"APK build report binding mismatch on {key}")

    return {
        "runtimeApkSha256": runtime_sha,
        "testApkSha256": test_sha,
        "sourceIdentity": source_id,
        "packagedABIs": sorted(package["binaries"]),
        "apkPythonEntries": package["pythonEntries"],
        "localAiModels": local_ai_models,
        "instrumentationCases": expected_cases,
        "instrumentationCustodyProbeSha256": probe_hashes,
        "custodyFixtureInProduct": False,
    }


def run_arm64_device(
    *,
    root: Path,
    apk: Path,
    test_apk: Path,
    expected_commit: str,
    output: Path,
    serial: str | None = None,
    build_report_path: Path | None = None,
) -> dict[str, Any]:
    output.mkdir(parents=True, exist_ok=True)
    report: dict[str, Any] = {
        "schemaVersion": 1,
        "kind": REPORT_KIND,
        "status": "FAIL",
        "sourceCommit": expected_commit,
        "testedRevision": expected_commit,
        "sourceTreeDirty": False,
        "checkedAt": datetime.now(timezone.utc).isoformat(),
        "deviceABI": "",
        "apiLevel": 0,
        "physicalDeviceVerified": False,
        "deviceExecutionVerified": False,
        "arm64DeviceExecutionVerified": False,
        "localAiModelsVerified": False,
        "zeroPythonVerified": False,
        "apkPythonEntries": [],
        "custodyFixtureInProduct": True,
    }
    sandbox_prepared = False
    resolved_serial = ""
    try:
        binding = verify_apk_package_binding(
            root=root,
            apk=apk,
            test_apk=test_apk,
            expected_commit=expected_commit,
            build_report_path=build_report_path,
        )
        if "arm64-v8a" not in binding["packagedABIs"]:
            raise ValueError("Packaged APK does not include arm64-v8a native binaries")

        resolved_serial = resolve_connected_serial(serial, output)
        device_info = verify_physical_arm64_target(output, serial=resolved_serial)

        report.update(
            runtimeApkSha256=binding["runtimeApkSha256"],
            testApkSha256=binding["testApkSha256"],
            sourceIdentity=binding["sourceIdentity"],
            packagedABIs=binding["packagedABIs"],
            apkPythonEntries=binding["apkPythonEntries"],
            custodyFixtureInProduct=binding["custodyFixtureInProduct"],
            instrumentationCustodyProbeSha256=binding["instrumentationCustodyProbeSha256"],
            **device_info,
        )

        local_ai_models = binding["localAiModels"]
        install_mode = ["--no-streaming"] if local_ai_models else []
        adb_device(["install", *install_mode, "-r", "-t", str(apk)], output / "install-runtime.log",
                   serial=resolved_serial, timeout=720 if local_ai_models else 120)
        adb_device(["install", "-r", "-t", str(test_apk)], output / "install-tests.log", serial=resolved_serial)
        if adb_device(["shell", "pm", "clear", android_cloud.APPLICATION], output / "clear-app.log", serial=resolved_serial) != "Success":
            raise ValueError("Disposable Android app sandbox was not reset")
        sandbox_prepared = True

        inst_out = adb_device(
            ["shell", "am", "instrument", "-w", "-r", "-e", "disableAnalytics", "true", android_cloud.RUNNER],
            output / "instrumentation.log",
            serial=resolved_serial,
            timeout=900,
        )
        passed = android_cloud.validate_instrumentation(inst_out, set(binding["instrumentationCases"]))
        custody = collect_arm64_custody_reports(
            output,
            expected_hash=binding["instrumentationCustodyProbeSha256"]["arm64-v8a"],
            api_level=device_info["apiLevel"],
            serial=resolved_serial,
        )
        report.update(
            status="PASS",
            deviceExecutionVerified=True,
            arm64DeviceExecutionVerified=True,
            localAiModelsVerified=local_ai_models,
            zeroPythonVerified=True,
            executedTests=passed,
            executedTestCount=len(passed),
            actualAppUidCustodyCases=custody,
        )
    except (ValueError, OSError, subprocess.SubprocessError, KeyError, TypeError, zipfile.BadZipFile, struct.error) as exc:
        report["error"] = str(exc)
    finally:
        if sandbox_prepared and resolved_serial:
            report["nativeRuntimeLogs"] = collect_device_runtime_logs(output, serial=resolved_serial)
            try:
                adb_device(["logcat", "-d", "-t", "2000"], output / "logcat.log", serial=resolved_serial, timeout=30)
            except (ValueError, OSError, subprocess.SubprocessError):
                pass
        else:
            report["nativeRuntimeLogs"] = []
        report["logs"] = [
            {"path": path.name, "bytes": path.stat().st_size, "sha256": android_cloud.digest(path)}
            for path in sorted(output.glob("*.log"))
        ]
        (output / "result.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8", newline="\n")
    return report


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=ROOT)
    parser.add_argument("--apk", type=Path, required=True)
    parser.add_argument("--test-apk", type=Path, required=True)
    parser.add_argument("--expected-commit", required=True)
    parser.add_argument("--build-report", type=Path, default=None)
    parser.add_argument("--serial", default=None, help="Optional adb device serial (auto-detects if exactly 1 is online)")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args(argv)

    report = run_arm64_device(
        root=args.root,
        apk=args.apk,
        test_apk=args.test_apk,
        expected_commit=args.expected_commit,
        output=args.output,
        serial=args.serial,
        build_report_path=args.build_report,
    )
    print(
        json.dumps(
            {
                "status": report["status"],
                "sourceCommit": report["sourceCommit"],
                "deviceABI": report["deviceABI"],
                "apiLevel": report["apiLevel"],
                "physicalDeviceVerified": report["physicalDeviceVerified"],
                "arm64DeviceExecutionVerified": report["arm64DeviceExecutionVerified"],
            }
        )
    )
    return 0 if report["status"] == "PASS" else 1


if __name__ == "__main__":
    raise SystemExit(main())
