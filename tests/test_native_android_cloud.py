"""Offline negative report fixtures; these are never Android execution evidence."""
import argparse
import json
import struct
import zipfile
from pathlib import Path
from typing import Any

import pytest

from scripts.verify_native_android_cloud import cloud_context, instrumentation_cases, validate_instrumentation
from scripts import verify_native_android_cloud as android_cloud


CASES = {"com.deepseek.mobile.OfflineTest#one", "com.deepseek.mobile.OfflineTest#two"}


def build_report_fixture(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> tuple[Path, Path, dict[str, Any]]:
    apk, test_apk = tmp_path / "runtime.apk", tmp_path / "tests.apk"
    # Deliberately non-executable header fixtures; never device execution evidence.
    with zipfile.ZipFile(apk, "w") as archive:
        archive.writestr("offline-fixture.txt", "package-inspector fixture")
    with zipfile.ZipFile(test_apk, "w") as archive:
        for abi, machine in (("x86_64", 62), ("arm64-v8a", 183)):
            header = bytearray(64)
            header[:7] = b"\x7fELF\x02\x01\x01"
            struct.pack_into("<HH", header, 16, 3, machine)
            archive.writestr(f"lib/{abi}/libdeepseek_mcp_custody_probe.so", header)
    identity = dict(commit="a" * 40, dirty=False, sourceSha256="b" * 64, sourceFiles=1)
    package = dict(sourceIdentity=identity, goCompatibility=android_cloud.expected_android_go_compatibility())
    monkeypatch.setattr(android_cloud, "source_identity", lambda root: identity)
    monkeypatch.setattr(android_cloud, "inspect_package", lambda path: package)
    monkeypatch.setattr(android_cloud, "cloud_context", lambda commit: dict(event="workflow_dispatch", sourceCommit=commit))
    monkeypatch.setattr(android_cloud, "instrumentation_cases", lambda root, local_ai_models=False: CASES)
    return apk, test_apk, package


def test_cloud_build_report_retains_the_exact_effective_go_variant(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    apk, test_apk, package = build_report_fixture(tmp_path, monkeypatch)
    result = android_cloud.build_report(tmp_path, apk, test_apk, "a" * 40)
    assert result["packageInspection"]["goCompatibility"] == package["goCompatibility"]
    assert result["runtimeApkSha256"] == android_cloud.digest(apk)
    assert result["instrumentationCases"] == sorted(CASES)
    assert not result["deviceExecutionVerified"] and not result["releaseQualified"] and not result["fullMigrationQualified"]
    assert result["instrumentationCustodyProbeSha256"] == android_cloud.custody_probe_hashes(apk, test_apk)
    assert result["custodyFixtureInProduct"] is False


def test_requested_offline_models_cannot_be_omitted_from_the_apk(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    apk, test_apk, package = build_report_fixture(tmp_path, monkeypatch)
    monkeypatch.setenv("DEEPSEEK_ANDROID_MODEL_PACK", "1")
    with pytest.raises(ValueError, match="differ from the workflow input"):
        android_cloud.build_report(tmp_path, apk, test_apk, "a" * 40)
    package["localAiModels"] = True
    result = android_cloud.build_report(tmp_path, apk, test_apk, "a" * 40)
    assert result["packageInspection"]["localAiModels"] is True


@pytest.mark.parametrize("fault", ["production-fixture", "missing-abi", "wrong-machine", "non-pie"])
def test_test_apk_probe_binding_refuses_fixture_leaks_and_wrong_binaries(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, fault: str,
) -> None:
    apk, test_apk, _ = build_report_fixture(tmp_path, monkeypatch)
    name = "lib/x86_64/libdeepseek_mcp_custody_probe.so"
    if fault == "production-fixture":
        with zipfile.ZipFile(apk, "a") as archive:
            archive.writestr(name, b"offline leaked fixture")
    else:
        with zipfile.ZipFile(test_apk) as archive:
            entries = {entry: archive.read(entry) for entry in archive.namelist()}
        if fault == "missing-abi":
            del entries[name]
        else:
            patched_header = bytearray(entries[name])
            struct.pack_into("<H", patched_header, 18 if fault == "wrong-machine" else 16, 0)
            entries[name] = bytes(patched_header)
        with zipfile.ZipFile(test_apk, "w") as archive:
            for entry, data in entries.items():
                archive.writestr(entry, data)
    with pytest.raises(ValueError, match="custody|Custody"):
        android_cloud.build_report(tmp_path, apk, test_apk, "a" * 40)


@pytest.mark.parametrize("fault", ["missing", "sdk-source", "overlay-source", "go-version", "architecture-scope", "probe-enabled",
                                  "sandbox-modified", "source-sdk-modified", "false-as-zero", "extra-abi", "unknown-field"])
def test_cloud_build_cannot_qualify_missing_or_unreviewed_go_variants(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, fault: str) -> None:
    apk, test_apk, package = build_report_fixture(tmp_path, monkeypatch)
    compatibility = package["goCompatibility"]
    x86 = compatibility["x86_64"]
    if fault == "missing":
        del package["goCompatibility"]
    elif fault == "sdk-source":
        x86["sdkSourceSha256"] = "0" * 64
    elif fault == "overlay-source":
        x86["overlaySourceSha256"] = "0" * 64
    elif fault == "go-version":
        x86["baseGoVersion"] = "foreign-version"
    elif fault == "architecture-scope":
        compatibility["arm64-v8a"] = x86
    elif fault == "probe-enabled":
        x86["pidfdProbeEnabled"] = True
    elif fault == "sandbox-modified":
        x86["sandboxModified"] = True
    elif fault == "source-sdk-modified":
        x86["sourceSDKModified"] = True
    elif fault == "false-as-zero":
        x86["pidfdProbeEnabled"] = 0
    elif fault == "extra-abi":
        compatibility["foreign"] = x86
    else:
        x86["unknown"] = "unreviewed"
    with pytest.raises(ValueError, match="standard-library variant is missing or unreviewed"):
        android_cloud.build_report(tmp_path, apk, test_apk, "a" * 40)


def test_missing_log_exit_status_cannot_be_mistaken_for_collected_child_output(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    def execute(command: list[str], **_kwargs: object) -> object:
        missing = command[-1].endswith("worker.log")
        # exec-out can deliver the remote error as successful transport output.
        code = 1 if missing and command[1:3] == ["shell", "-T"] else 0
        body = b"tail: app_native-logs/worker.log: No such file or directory\n" if missing else b"child stderr\n"
        return android_cloud.subprocess.CompletedProcess(command, code, stdout=body, stderr=b"")

    monkeypatch.setattr(android_cloud.subprocess, "run", execute)
    rows = {row["service"]: row for row in android_cloud.collect_runtime_logs(tmp_path)}
    assert rows["control"]["status"] == rows["gateway"]["status"] == "COLLECTED"
    assert rows["worker"]["status"] == "UNAVAILABLE"


@pytest.mark.parametrize("radio_failure", [False, True])
def test_offline_model_setup_restores_the_regular_shell(monkeypatch: pytest.MonkeyPatch, tmp_path: Path, radio_failure: bool) -> None:
    commands: list[list[str]] = []

    def run(arguments: list[str], output: Path, timeout: int = 120) -> str:
        commands.append(arguments)
        if arguments == ["shell", "id", "-u"]:
            return "2000" if ["unroot"] in commands else "0"
        if radio_failure and arguments == ["shell", "svc", "wifi", "disable"]:
            raise ValueError("fixture radio error")
        return ""

    monkeypatch.setattr(android_cloud, "adb", run)
    if radio_failure:
        with pytest.raises(ValueError, match="fixture radio error"):
            android_cloud.disconnect_test_emulator(tmp_path)
        assert commands[-2:] == [["unroot"], ["wait-for-device"]]
    else:
        android_cloud.disconnect_test_emulator(tmp_path)
        assert commands[-3:] == [["unroot"], ["wait-for-device"], ["shell", "id", "-u"]]
    assert commands[0] == ["emu", "avd", "name"]


@pytest.mark.parametrize("failure", [None, "transfer", "install"])
def test_model_apk_is_staged_before_a_single_install(monkeypatch: pytest.MonkeyPatch, tmp_path: Path, failure: str | None) -> None:
    calls: list[tuple[list[str], str]] = []

    def run(arguments: list[str], output: Path, timeout: int = 120) -> str:
        calls.append((arguments, output.name))
        if output.name == "stage-runtime.log" and failure == "transfer":
            raise android_cloud.subprocess.TimeoutExpired(arguments, timeout)
        return "Failure [fixture rejection]" if output.name == "install-runtime.log" and failure == "install" else "Success"

    monkeypatch.setattr(android_cloud, "adb", run)
    apk = tmp_path / "signed-models.apk"
    if failure == "transfer":
        with pytest.raises(android_cloud.subprocess.TimeoutExpired):
            android_cloud.install_model_apk(apk, tmp_path)
    elif failure == "install":
        with pytest.raises(ValueError, match="did not install the staged APK"):
            android_cloud.install_model_apk(apk, tmp_path)
    else:
        android_cloud.install_model_apk(apk, tmp_path)
    remote = calls[0][0][-1]
    assert remote.startswith("/data/local/tmp/deepseek-runtime-") and remote.endswith(".apk")
    assert calls[0] == (["push", "-Z", str(apk), remote], "stage-runtime.log")
    install = (["shell", "-T", "pm", "install", "-r", "-t", remote], "install-runtime.log")
    assert calls[1:-1] == ([] if failure == "transfer" else [install])
    assert calls[-1] == (["shell", "-T", "rm", "-f", remote], "remove-staged-runtime.log")


def test_kernel_probe_retains_only_fixed_platform_facts_and_marks_failure(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    collect = getattr(android_cloud, "collect_device_environment", None)
    assert callable(collect), "actual Android kernel evidence is missing"
    calls: list[list[str]] = []

    def read(arguments: list[str], output: Path, timeout: int = 120) -> str:
        calls.append(arguments)
        assert arguments[:2] == ["shell", "-T"] and timeout <= 15
        if arguments[2:] == ["uname", "-r"]:
            output.write_bytes(b"3.10.0-test-fixture\n")
            return "3.10.0-test-fixture"
        output.write_bytes(b"unavailable\n")
        raise ValueError("device fact unavailable")

    monkeypatch.setattr(android_cloud, "adb", read)
    facts = collect(tmp_path)
    assert facts["kernelRelease"] == {"status": "COLLECTED", "value": "3.10.0-test-fixture"}
    assert facts["kernelMachine"]["status"] == "UNAVAILABLE"
    assert calls == [["shell", "-T", "uname", "-r"], ["shell", "-T", "uname", "-m"]]


def test_child_diagnostics_read_only_bounded_logs_from_disposable_app(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    calls: list[list[str]] = []

    def read(arguments: list[str], output: Path, timeout: int = 120) -> str:
        calls.append(arguments)
        assert arguments[:5] == ["shell", "-T", "run-as", "com.deepseek.mobile.nativeverify", "tail"]
        assert arguments[5:7] == ["-c", "131072"] and timeout <= 30
        assert arguments[7] in {"app_native-logs/native-launcher.log", "app_native-logs/gateway.log", "app_native-logs/control.log", "app_native-logs/worker.log"}
        output.write_text("disposable child startup diagnostic\n", encoding="utf-8")
        return "disposable child startup diagnostic"

    monkeypatch.setattr(android_cloud, "adb", read)
    results = android_cloud.collect_runtime_logs(tmp_path)
    assert len(calls) == 4 and {row["service"] for row in results} == {"native-launcher", "gateway", "control", "worker"}
    assert all(row["status"] == "COLLECTED" for row in results)


def test_missing_child_log_preserves_other_runtime_diagnostics(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    def read(arguments: list[str], output: Path, timeout: int = 120) -> str:
        if arguments[-1].endswith("worker.log"):
            output.write_text("tail: no such file\n", encoding="utf-8")
            raise ValueError("ADB command failed")
        output.write_text("native child error\n", encoding="utf-8")
        return "native child error"

    monkeypatch.setattr(android_cloud, "adb", read)
    results = {row["service"]: row for row in android_cloud.collect_runtime_logs(tmp_path)}
    assert results["worker"]["status"] == "UNAVAILABLE"
    assert results["native-launcher"]["status"] == results["gateway"]["status"] == results["control"]["status"] == "COLLECTED"
    assert (tmp_path / "runtime-gateway.log").read_text() == "native child error\n"
    assert (tmp_path / "runtime-native-launcher.log").read_text() == "native child error\n"


def test_invalid_source_binding_cannot_read_app_sandbox_or_qualify(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    supplied = tmp_path / "build-context.json"
    supplied.write_text("{}", encoding="utf-8")

    def rejected(*args: object) -> None:
        raise ValueError("rebound source binding")

    def read(arguments: list[str], output: Path, timeout: int = 120) -> str:
        assert arguments[:3] == ["logcat", "-d", "-t"]
        output.write_text("bounded logcat\n", encoding="utf-8")
        return "bounded logcat"

    monkeypatch.setattr(android_cloud, "build_report", rejected)
    monkeypatch.setattr(android_cloud, "adb", read)
    def forbidden(output: Path) -> list[dict[str, str]]:
        raise AssertionError("unverified source attempted to read an app sandbox")

    monkeypatch.setattr(android_cloud, "collect_runtime_logs", forbidden, raising=False)
    args = argparse.Namespace(output=tmp_path / "output", expected_commit="a" * 40, api_level=24,
                              build_report=supplied, root=tmp_path, apk=tmp_path / "app.apk", test_apk=tmp_path / "test.apk")
    assert android_cloud.run_device(args) == 1
    result = json.loads((args.output / "result.json").read_text())
    assert result["status"] == "FAIL" and result["error"] == "rebound source binding"
    assert result["nativeRuntimeLogs"] == []
    assert result["platformEnvironment"] == {}
    assert not result["deviceExecutionVerified"] and not result["fullMigrationQualified"]


def sample() -> str:
    lines = []
    for case in sorted(CASES):
        owner, method = case.split("#")
        for code in (1, 0):
            lines += [f"INSTRUMENTATION_STATUS: class={owner}", f"INSTRUMENTATION_STATUS: test={method}",
                      "INSTRUMENTATION_STATUS: numtests=2", f"INSTRUMENTATION_STATUS_CODE: {code}"]
    return "\n".join(lines + ["INSTRUMENTATION_RESULT: stream=", "OK (2 tests)", "INSTRUMENTATION_CODE: -1", ""])


def test_offline_protocol_example_requires_every_started_case_to_finish() -> None:
    assert validate_instrumentation(sample(), CASES) == sorted(CASES)


@pytest.mark.parametrize("before,after", [
    ("INSTRUMENTATION_CODE: -1", ""),
    ("INSTRUMENTATION_CODE: -1", "INSTRUMENTATION_CODE: 0"),
    ("OK (2 tests)", "FAILURES!!!"),
    ("OK (2 tests)", "OK (0 tests)"),
    ("numtests=2", "numtests=0"),
    ("INSTRUMENTATION_STATUS_CODE: 0", "INSTRUMENTATION_STATUS_CODE: -3"),
    ("INSTRUMENTATION_STATUS_CODE: 0", "INSTRUMENTATION_STATUS_CODE: -2"),
    ("INSTRUMENTATION_STATUS_CODE: 1", "INSTRUMENTATION_STATUS_CODE: 2"),
    ("test=two", "test=another"),
    ("OfflineTest", "DifferentTest"),
])
def test_skips_failures_missing_terminal_and_rebound_cases_cannot_qualify(before: str, after: str) -> None:
    with pytest.raises(ValueError):
        validate_instrumentation(sample().replace(before, after, 1), CASES)


def test_summary_alone_cannot_prove_any_device_test() -> None:
    with pytest.raises(ValueError):
        validate_instrumentation("OK (2 tests)\nINSTRUMENTATION_CODE: -1\n", CASES)


def test_duplicate_finished_or_unstarted_case_cannot_replace_missing_case() -> None:
    text = sample()
    first = text.index("INSTRUMENTATION_STATUS: class=", text.index("INSTRUMENTATION_STATUS_CODE: 1"))
    with pytest.raises(ValueError):
        validate_instrumentation(text[first:], CASES)
    with pytest.raises(ValueError):
        validate_instrumentation(text.replace("test=two", "test=one"), CASES)


def test_ignored_status_or_runner_crash_never_counts_as_pass() -> None:
    with pytest.raises(ValueError):
        validate_instrumentation(sample() + "INSTRUMENTATION_FAILED: Process crashed\n", CASES)
    with pytest.raises(ValueError):
        validate_instrumentation(sample() + "INSTRUMENTATION_CODE: -1\n", CASES)


def test_inventory_includes_every_existing_instrumentation_method() -> None:
    root = Path(__file__).resolve().parents[1]
    cases = instrumentation_cases(root)
    assert len(cases) == 14
    custody = {"ordinaryTimeoutReapsAllAppUidChildren", "detachedTimeoutReapsAllAppUidChildren",
               "normalRootExitReapsDetachedAppUidDescendant", "actualDriverDeathClosesCustodyLifetime",
               "actualCancellationReapsDetachedAppUidDescendant"}
    assert {"com.deepseek.mobile.NativeMcpCustodyIntegrationTest#" + name for name in custody} <= cases
    assert "com.deepseek.mobile.NativeControlLockIntegrationTest#packagedControlExcludesLegacyLockFamiliesAndReleasesOnlyAfterShutdown" in cases
    assert "com.deepseek.mobile.NativeRuntimeIntegrationTest#packagedRuntimeCreatesRunsDownloadsAndRecoversPersistedState" in cases
    assert "com.deepseek.mobile.NativeFileOcrIntegrationTest#actualImageAndRasterPdfUploadReadRenderAndPersist" in cases
    assert "com.deepseek.mobile.PlatformOcrProtocolIntegrationTest#cancelledUploadAndRestartCleanOwnedTemporaryFilesAndRotateCredential" in cases


@pytest.mark.parametrize("field,value", [("GITHUB_SHA", "b" * 40), ("GITHUB_RUN_ID", "0"), ("GITHUB_RUN_ATTEMPT", ""),
    ("GITHUB_REPOSITORY", "another/repository"), ("GITHUB_REF", ""), ("GITHUB_EVENT_NAME", "schedule"), ("unchanged", "")])
def test_cloud_context_cannot_rebind_commit_run_repository_or_candidate(monkeypatch: pytest.MonkeyPatch, field: str, value: str) -> None:
    values = {"GITHUB_SHA": "a" * 40, "GITHUB_RUN_ID": "123", "GITHUB_RUN_ATTEMPT": "1", "GITHUB_REPOSITORY": "leizd/DeepSeek-Infra",
              "GITHUB_REF": "refs/heads/codex/offline-fixture", "GITHUB_EVENT_NAME": "push"}
    for key, item in values.items():
        monkeypatch.setenv(key, item)
    if field == "unchanged":
        assert cloud_context("a" * 40)["runId"] == "123"
    else:
        monkeypatch.setenv(field, value)
        with pytest.raises(ValueError):
            cloud_context("a" * 40)


def test_inventory_does_not_skip_other_packages_or_different_class_names(tmp_path: Path) -> None:
    directory = tmp_path / "android/app/src/androidTest/java/another/package"
    directory.mkdir(parents=True)
    (directory / "DifferentName.java").write_text(
        "package another.package;\npublic class DifferentName {\n@Test public void actualWorkload() {}\n}\n", encoding="utf-8")
    assert instrumentation_cases(tmp_path) == {"another.package.DifferentName#actualWorkload"}


@pytest.mark.parametrize("event,ref,valid", [
    ("pull_request", "refs/pull/123/merge", True),
    ("workflow_dispatch", "refs/heads/codex/offline-fixture", True),
    ("pull_request", "refs/heads/codex/offline-fixture", False),
    ("pull_request", "refs/pull/123/head", False),
    ("push", "refs/pull/123/merge", False),
    ("workflow_dispatch", "refs/pull/123/merge", False),
])
def test_source_branch_and_pr_merge_candidate_context_cannot_be_confused(
    monkeypatch: pytest.MonkeyPatch, event: str, ref: str, valid: bool,
) -> None:
    values = {"GITHUB_SHA": "a" * 40, "GITHUB_RUN_ID": "123", "GITHUB_RUN_ATTEMPT": "1", "GITHUB_REPOSITORY": "leizd/DeepSeek-Infra",
              "GITHUB_REF": ref, "GITHUB_EVENT_NAME": event}
    for key, item in values.items():
        monkeypatch.setenv(key, item)
    if valid:
        assert cloud_context("a" * 40)["ref"] == ref
    else:
        with pytest.raises(ValueError):
            cloud_context("a" * 40)


@pytest.mark.parametrize("fault", ["none", "binary", "api", "uid", "unreaped", "late-write", "no-control", "no-death", "cancel-result", "root-result", "output-barrier", "probe-path", "unexpected-stderr", "short-stderr"])
def test_custody_observations_cannot_rebind_binaries_uid_or_actual_outcomes(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, fault: str,
) -> None:
    # Offline report-validator fixtures; no native process or device claim.
    def read(arguments: list[str], output: Path, timeout: int = 120) -> str:
        assert arguments[:7] == ["shell", "-T", "run-as", android_cloud.APPLICATION, "tail", "-c", "65537"]
        assert timeout == 15
        kind = arguments[-1].removeprefix("files/mcp-custody-").removesuffix(".json")
        outcome: dict[str, Any] = dict(stdout="native Android root started; native Android root completed", stderr="", exitCode=0, error=None)
        if kind.startswith("timeout"):
            outcome.update(exitCode=None, error="test run exceeded 2 seconds")
        elif kind == "cancel":
            outcome.update(exitCode=None, cancelRequested=True)
        probe_path = "/data/app/" + android_cloud.APPLICATION + ".test-1/lib/x86_64/libdeepseek_mcp_custody_probe.so"
        loader = f"WARNING: linker: {probe_path}: unsupported flags DT_FLAGS_1=0x8000001\n"
        outcome["stderr"] = loader * 2
        case: dict[str, Any] = dict(kind=kind, api=24, appUid=12345, status="PASS", binarySha256="a" * 64,
                    probePath=probe_path, rootOutputReadyBeforeTrigger=True,
                    shortOutcome=dict(stdout="native Android short control completed\n", stderr=loader, exitCode=0, error=None),
                    fixtureOnly=True, fullSandboxQualified=False, shortControlPassed=True, rootReaped=True,
                    descendantReaped=True, driverExited=True, lateEffectPresent=False, sampleElapsedMs=3001,
                    lateEffectElapsedMs=6501, driverExitCode=143 if kind == "driver-death" else 0,
                    outcome=None if kind == "driver-death" else outcome)
        for pid, role in enumerate(("driver", "root", "descendant"), 1):
            case[role] = dict(pid=pid, uid=12345, startTicks=str(pid + 100), session=str(pid))
        if kind == "cancel":
            if fault == "binary":
                case["binarySha256"] = "b" * 64
            elif fault == "api":
                case["api"] = 34
            elif fault == "uid":
                case["root"]["uid"] = 2000
            elif fault == "unreaped":
                case["descendantReaped"] = False
            elif fault == "late-write":
                case["lateEffectPresent"] = True
            elif fault == "no-control":
                case["shortControlPassed"] = False
            elif fault == "cancel-result":
                outcome["cancelRequested"] = False
            elif fault == "output-barrier":
                case["rootOutputReadyBeforeTrigger"] = False
            elif fault == "probe-path":
                case["probePath"] = "/foreign/location/probe.so"
            elif fault == "unexpected-stderr":
                outcome["stderr"] = loader * 2 + "unexpected task error\n"
            elif fault == "short-stderr":
                case["shortOutcome"]["stderr"] = "unexpected control error\n"
        if kind == "driver-death" and fault == "no-death":
            case["driverExitCode"] = 0
        if kind == "parent-exit" and fault == "root-result":
            outcome["exitCode"] = 1
        text = json.dumps(case)
        output.write_text(text, encoding="utf-8")
        return text
    monkeypatch.setattr(android_cloud, "adb", read)
    if fault == "none":
        cases = android_cloud.collect_custody_reports(tmp_path, "a" * 64, 24)
        assert len(cases) == 5 and {case["kind"] for case in cases} == set(android_cloud.MCP_CUSTODY_KINDS)
    else:
        with pytest.raises(ValueError):
            android_cloud.collect_custody_reports(tmp_path, "a" * 64, 24)
