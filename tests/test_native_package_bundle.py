from __future__ import annotations

import json
import os
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest import mock

from scripts import native_bundle, verify_native_package_bundle


def _seed_fake_native_repo(root: Path, *, windows: bool) -> Path:
    (root / "static" / "ui").mkdir(parents=True)
    (root / "static" / "ui" / "index.html").write_text("<html><body><div id='root'></div></body></html>", encoding="utf-8")
    (root / "skills" / "builtin").mkdir(parents=True)
    for idx in range(2):
        (root / "skills" / "builtin" / f"skill_{idx}.json").write_text(
            json.dumps({"id": f"skill_{idx}", "name": f"Skill {idx}"}),
            encoding="utf-8",
        )
    (root / "evals" / "golden" / "skills").mkdir(parents=True)
    (root / "evals" / "golden" / "skills" / "skill_eval_cases.jsonl").write_text(
        '{"caseId":"c1"}\n{"caseId":"c2"}\n',
        encoding="utf-8",
    )
    (root / "packaging" / "native").mkdir(parents=True)
    (root / "packaging" / "native" / "entrypoint.sh").write_text("#!/bin/sh\n", encoding="utf-8")
    (root / "VERSION").write_text("5.0.0\n", encoding="utf-8")

    bins = root / "native-bins"
    bins.mkdir()
    for stem in native_bundle.NATIVE_REQUIRED_BINARIES:
        exe = bins / native_bundle.executable_name(stem, windows=windows)
        exe.write_bytes(b"fake-native-binary")
        if os.name != "nt" and not windows:
            os.chmod(exe, 0o755)
    return bins


class VerifyNativePackageBundleTests(unittest.TestCase):
    def test_verify_native_package_bundle_executes_unpacked_launcher_with_scrubbed_env(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            repo_root = Path(temp_dir) / "repo"
            bins = _seed_fake_native_repo(repo_root, windows=True)
            out_path = Path(temp_dir) / "out" / "bundle-report.json"
            seen: dict[str, object] = {}

            class _FakeProc:
                pid = 4321

                def poll(self) -> int | None:
                    return None

                def send_signal(self, sig: int) -> None:
                    seen["signal"] = sig

                def wait(self, timeout: float | None = None) -> int:
                    return 0

                def terminate(self) -> None:
                    pass

                def kill(self) -> None:
                    pass

            def fake_popen(cmd: list[str], *, cwd: str, env: dict[str, str], **_: object) -> _FakeProc:
                seen["cmd"] = cmd
                seen["cwd"] = cwd
                seen["env"] = dict(env)
                unpacked = Path(cmd[0]).resolve().parents[1]
                (unpacked / "data" / "go-control").mkdir(parents=True, exist_ok=True)
                (unpacked / "data" / ".auth-token").write_text("packaged-token\n", encoding="utf-8")
                (unpacked / "data" / "go-control" / "control.sqlite3").write_bytes(b"sqlite")
                return _FakeProc()

            def fake_http(url: str, *, method: str = "GET", headers: dict[str, str] | None = None, payload: object | None = None) -> tuple[int, str]:
                if method == "GET" and url.endswith("/"):
                    return 200, "<html><body>ok</body></html>"
                if method == "POST" and url.endswith("/api/skills") and not headers:
                    return 401, json.dumps({"error": "Auth required"})
                if method == "GET" and url.endswith("/api/config"):
                    self.assertEqual((headers or {}).get("Authorization"), "Bearer packaged-token")
                    return 200, json.dumps({"ok": True})
                if method == "POST" and url.endswith("/api/skills"):
                    self.assertEqual((headers or {}).get("Authorization"), "Bearer packaged-token")
                    action = payload.get("action") if isinstance(payload, dict) else ""
                    if action == "builtin":
                        return 200, json.dumps({"ok": True, "skills": [{"id": "s1"}, {"id": "s2"}]})
                    if action == "list_eval_cases":
                        return 200, json.dumps({"ok": True, "cases": [{"caseId": "c1"}, {"caseId": "c2"}]})
                raise AssertionError(f"Unexpected request: {method} {url}")

            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "DEEPSEEK_INFRA_ROOT": "C:/stale-root",
                        "DEEPSEEK_NATIVE_BIN": "C:/stale-bin",
                        "DEEPSEEK_INFRA_STATIC_DIR": "C:/stale-static",
                        "DEEPSEEK_INFRA_BUNDLE_ROOT": "C:/stale-bundle",
                        "PYTHONPATH": "C:/stale-python",
                    },
                    clear=False,
                ),
                mock.patch.object(
                    verify_native_package_bundle,
                    "_load_source_context",
                    return_value={"testedRevision": "abc123", "sourceTreeDirty": False},
                ),
                mock.patch.object(verify_native_package_bundle.subprocess, "Popen", side_effect=fake_popen),
                mock.patch.object(verify_native_package_bundle, "_http_request", side_effect=fake_http),
            ):
                exit_code = verify_native_package_bundle.main(
                    [
                        "--root",
                        str(repo_root),
                        "--binaries-dir",
                        str(bins),
                        "--windows",
                        "--out",
                        str(out_path),
                    ]
                )

            self.assertEqual(exit_code, 0)
            report = json.loads(out_path.read_text(encoding="utf-8"))
            self.assertEqual(report["status"], "PASS")
            self.assertEqual(report["testedRevision"], "abc123")
            self.assertTrue(report["boot"]["booted"])
            self.assertEqual(report["boot"]["builtinSkillCount"], 2)
            self.assertEqual(report["boot"]["evalCaseCount"], 2)
            env = seen["env"]
            assert isinstance(env, dict)
            for scrubbed in verify_native_package_bundle.OVERRIDDEN_ENV_KEYS:
                self.assertNotIn(scrubbed, env)
            self.assertEqual(env["DEEPSEEK_RUNTIME_MODE"], "python_disabled")
            self.assertNotEqual(Path(str(seen["cwd"])), repo_root)

            import signal
            import subprocess
            from typing import cast

            seen.clear()
            with (
                mock.patch.object(verify_native_package_bundle.os, "name", "posix"),
                mock.patch.object(
                    verify_native_package_bundle.subprocess,
                    "run",
                    side_effect=AssertionError("taskkill must not be called on non-Windows hosts"),
                ),
            ):
                verify_native_package_bundle._stop_process_tree(cast("subprocess.Popen[str]", _FakeProc()), windows=True)
            self.assertEqual(seen.get("signal"), signal.SIGINT)

    def test_posix_archive_requires_execute_permissions_on_bin_entries(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            archive_path = Path(temp_dir) / "posix.zip"
            with zipfile.ZipFile(archive_path, "w") as archive:
                info = zipfile.ZipInfo("bin/deepseek-launch")
                info.external_attr = 0o644 << 16
                archive.writestr(info, b"binary")
            with self.assertRaisesRegex(RuntimeError, "missing POSIX execute permissions"):
                verify_native_package_bundle._safe_extract_native_archive(
                    archive_path,
                    Path(temp_dir) / "out",
                    windows=False,
                )

    def test_safe_extract_rejects_path_traversal(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            archive_path = Path(temp_dir) / "traversal.zip"
            with zipfile.ZipFile(archive_path, "w") as archive:
                archive.writestr("../escape.txt", b"bad")
            with self.assertRaisesRegex(RuntimeError, "Unsafe archive member path"):
                verify_native_package_bundle._safe_extract_native_archive(
                    archive_path,
                    Path(temp_dir) / "out",
                    windows=True,
                )

    def test_build_native_bundle_stages_zero_python_artifacts_and_rejects_leaks(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            repo_root = Path(temp_dir) / "repo"
            bins = _seed_fake_native_repo(repo_root, windows=False)
            out_dir = Path(temp_dir) / "dist"
            bundle_dir = native_bundle.build_native_bundle(
                root=repo_root,
                output_dir=out_dir,
                binaries_dir=bins,
                skip_frontend_build=True,
                clean=True,
                windows=False,
            )
            self.assertEqual(bundle_dir, (out_dir / native_bundle.APP_NAME).resolve())
            self.assertTrue((out_dir / native_bundle.LEGACY_NAME).is_dir())
            native_bundle.verify_zero_python_bundle(bundle_dir)
            native_bundle.verify_zero_python_bundle(out_dir / native_bundle.LEGACY_NAME)

            (bundle_dir / "leak.py").write_text("print('leak')\n", encoding="utf-8")
            with self.assertRaisesRegex(RuntimeError, "zero-Python native bundle check failed"):
                native_bundle.verify_zero_python_bundle(bundle_dir)
            (bundle_dir / "leak.py").unlink()

            (bundle_dir / "bin" / "python311.dll").write_bytes(b"dll")
            with self.assertRaisesRegex(RuntimeError, "forbidden runtime binary"):
                native_bundle.verify_zero_python_bundle(bundle_dir)

    def test_native_bundle_main_returns_nonzero_when_missing_frontend(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            missing_root = Path(temp_dir) / "empty"
            missing_root.mkdir()
            with mock.patch.object(native_bundle, "PROJECT_ROOT", missing_root):
                self.assertEqual(native_bundle.main(["--skip-frontend-build"]), 1)


if __name__ == "__main__":
    unittest.main()
