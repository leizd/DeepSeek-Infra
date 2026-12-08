#!/usr/bin/env python3
"""Build, unpack, and boot-verify the zero-Python native release bundle."""

from __future__ import annotations

import argparse
import http.client
import json
import os
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import zipfile
from pathlib import Path
from typing import Any

PROJECT_ROOT = Path(__file__).resolve().parents[1]
if str(PROJECT_ROOT) not in sys.path:
    sys.path.insert(0, str(PROJECT_ROOT))

from deepseek_infra.infra.diagnostics.evidence_revision import capture_source_context  # noqa: E402
from scripts import native_bundle, release  # noqa: E402

OVERRIDDEN_ENV_KEYS = (
    "DEEPSEEK_NATIVE_BIN",
    "DEEPSEEK_INFRA_ROOT",
    "DEEPSEEK_INFRA_STATIC_DIR",
    "DEEPSEEK_INFRA_BUNDLE_ROOT",
    "DEEPSEEK_RUNTIME_DATA_ROOT",
    "DEEPSEEK_GATEWAY_STATIC_DIR",
    "DEEPSEEK_AUTH_TOKEN",
    "PYTHONPATH",
    "PYTHONHOME",
    "PYTHONEXECUTABLE",
    "VIRTUAL_ENV",
    "CONDA_PREFIX",
    "PYTHONSTARTUP",
)


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def _load_source_context(version: str) -> dict[str, Any]:
    context_path = os.environ.get("DEEPSEEK_EVIDENCE_SOURCE_CONTEXT", "").strip()
    if context_path and Path(context_path).is_file():
        loaded = json.loads(Path(context_path).read_text(encoding="utf-8"))
        if isinstance(loaded, dict):
            return loaded
    if (PROJECT_ROOT / ".git").exists():
        return capture_source_context(PROJECT_ROOT, version, generator="scripts/verify_native_package_bundle.py", schema_version=2)
    return {
        "testedRevision": os.environ.get("GITHUB_SHA", ""),
        "sourceTreeDirty": False,
        "version": version,
    }


def _safe_extract_native_archive(archive_path: Path, target_dir: Path, *, windows: bool) -> list[str]:
    target_root = target_dir.resolve()
    target_root.mkdir(parents=True, exist_ok=True)
    bin_entries: list[str] = []
    with zipfile.ZipFile(archive_path, "r") as archive:
        for info in archive.infolist():
            member = info.filename.replace("\\", "/")
            if not member or member.startswith("/") or ".." in Path(member).parts:
                raise RuntimeError(f"Unsafe archive member path: {info.filename!r}")
            dest = (target_root / member).resolve()
            if dest != target_root and not dest.is_relative_to(target_root):
                raise RuntimeError(f"Escaping archive member path: {info.filename!r}")
            if info.is_dir():
                dest.mkdir(parents=True, exist_ok=True)
                continue
            posix_mode = (info.external_attr >> 16) & 0o777
            if member.startswith("bin/"):
                bin_entries.append(member)
                if not windows and (posix_mode & 0o111) == 0:
                    raise RuntimeError(
                        f"Native binary {member!r} in {archive_path.name} is missing POSIX execute permissions ({oct(posix_mode)})"
                    )
            dest.parent.mkdir(parents=True, exist_ok=True)
            with archive.open(info, "r") as src, dest.open("wb") as dst:
                dst.write(src.read())
            if not windows and posix_mode:
                os.chmod(dest, posix_mode)
    return sorted(bin_entries)


def _clean_runtime_env(base_env: dict[str, str] | None = None) -> dict[str, str]:
    env = dict(os.environ if base_env is None else base_env)
    for key in OVERRIDDEN_ENV_KEYS:
        env.pop(key, None)
    env["DEEPSEEK_RUNTIME_MODE"] = "python_disabled"
    env["DEEPSEEK_NATIVE_GATEWAY_HOST"] = "127.0.0.1"
    env["DEEPSEEK_GATEWAY_UPSTREAM_HOST"] = "127.0.0.1"
    return env


def _http_request(url: str, *, method: str = "GET", headers: dict[str, str] | None = None, payload: Any | None = None) -> tuple[int, str]:
    data = None if payload is None else json.dumps(payload).encode("utf-8")
    req_headers = dict(headers or {})
    if payload is not None:
        req_headers.setdefault("Content-Type", "application/json")
    request = urllib.request.Request(url, data=data, headers=req_headers, method=method)
    try:
        with urllib.request.urlopen(request, timeout=5) as response:
            return response.status, response.read().decode("utf-8", errors="replace")
    except urllib.error.HTTPError as exc:
        body = exc.read().decode("utf-8", errors="replace") if exc.fp else ""
        return exc.code, body


def _stop_process_tree(process: subprocess.Popen[str], *, windows: bool) -> None:
    if process.poll() is not None:
        return
    if windows and os.name == "nt":
        ctrl_break = getattr(signal, "CTRL_BREAK_EVENT", None)
        if ctrl_break is not None:
            try:
                process.send_signal(ctrl_break)
                process.wait(timeout=8)
                return
            except (OSError, subprocess.TimeoutExpired):
                pass
        subprocess.run(
            ["taskkill", "/T", "/F", "/PID", str(process.pid)],
            check=False,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
        return
    try:
        process.send_signal(signal.SIGINT)
        process.wait(timeout=10)
        return
    except (OSError, subprocess.TimeoutExpired):
        pass
    process.terminate()
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=5)


def _boot_and_probe_unpacked_bundle(
    unpacked_dir: Path,
    *,
    expected_builtin_count: int,
    expected_eval_case_count: int,
    windows: bool,
    clean_cwd: Path,
    timeout_seconds: float = 60.0,
) -> dict[str, Any]:
    launch_bin = unpacked_dir / "bin" / native_bundle.executable_name("deepseek-launch", windows=windows)
    if not launch_bin.is_file():
        raise RuntimeError(f"Unpacked bundle missing launcher binary: {launch_bin}")

    port = _free_port()
    base_url = f"http://127.0.0.1:{port}"
    data_dir = unpacked_dir / "data"
    token_path = data_dir / ".auth-token"
    control_db_path = data_dir / "go-control" / "control.sqlite3"
    stray_bin_data = unpacked_dir / "bin" / "data"
    clean_cwd.mkdir(parents=True, exist_ok=True)
    log_path = clean_cwd / "launcher.log"
    creationflags = getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0) if windows and os.name == "nt" else 0

    with log_path.open("w+", encoding="utf-8", errors="replace") as log_file:
        process = subprocess.Popen(
            [str(launch_bin), "--server", "--no-prompt", "--port", str(port)],
            cwd=str(clean_cwd),
            env=_clean_runtime_env(),
            stdout=log_file,
            stderr=subprocess.STDOUT,
            text=True,
            creationflags=creationflags,
        )
        try:
            deadline = time.monotonic() + timeout_seconds
            root_html = ""
            while time.monotonic() < deadline:
                if process.poll() is not None:
                    log_file.flush()
                    log_file.seek(0)
                    raise RuntimeError(
                        f"Native packaged launcher exited prematurely with {process.returncode}:\n{log_file.read()[-4000:]}"
                    )
                if token_path.is_file():
                    token_text = token_path.read_text(encoding="utf-8").strip()
                    if token_text:
                        try:
                            status, body = _http_request(f"{base_url}/")
                            if status == 200 and "<html" in body.lower():
                                root_html = body
                                break
                        except (OSError, http.client.HTTPException):
                            pass
                time.sleep(0.2)
            else:
                log_file.flush()
                log_file.seek(0)
                raise RuntimeError(
                    f"Timed out waiting for packaged native launcher on {base_url}:\n{log_file.read()[-4000:]}"
                )

            token = token_path.read_text(encoding="utf-8").strip()
            unauth_status, _ = _http_request(
                f"{base_url}/api/skills",
                method="POST",
                payload={"action": "builtin"},
            )
            if unauth_status != 401:
                raise RuntimeError(f"Expected 401 for unauthenticated POST /api/skills, got {unauth_status}")

            auth_headers = {"Authorization": f"Bearer {token}"}
            cfg_status, cfg_body = _http_request(f"{base_url}/api/config", headers=auth_headers)
            if cfg_status != 200:
                raise RuntimeError(f"GET /api/config failed with HTTP {cfg_status}: {cfg_body}")
            cfg_json = json.loads(cfg_body)
            if not isinstance(cfg_json, dict):
                raise RuntimeError(f"GET /api/config returned non-object JSON: {cfg_body[:200]}")

            skills_status, skills_body = _http_request(
                f"{base_url}/api/skills",
                method="POST",
                headers=auth_headers,
                payload={"action": "builtin"},
            )
            if skills_status != 200:
                raise RuntimeError(f"POST /api/skills builtin failed with HTTP {skills_status}: {skills_body}")
            skills_payload = json.loads(skills_body)
            builtin_skills = skills_payload.get("skills")
            if not skills_payload.get("ok") or not isinstance(builtin_skills, list):
                raise RuntimeError(f"Unexpected builtin skills payload: {skills_body[:400]}")
            if len(builtin_skills) != expected_builtin_count:
                raise RuntimeError(
                    f"Expected {expected_builtin_count} builtin skills from unpacked bundle, got {len(builtin_skills)}"
                )

            cases_status, cases_body = _http_request(
                f"{base_url}/api/skills",
                method="POST",
                headers=auth_headers,
                payload={"action": "list_eval_cases"},
            )
            if cases_status != 200:
                raise RuntimeError(f"POST /api/skills list_eval_cases failed with HTTP {cases_status}: {cases_body}")
            cases_payload = json.loads(cases_body)
            eval_cases = cases_payload.get("cases")
            if not cases_payload.get("ok") or not isinstance(eval_cases, list):
                raise RuntimeError(f"Unexpected eval cases payload: {cases_body[:400]}")
            if len(eval_cases) < expected_eval_case_count:
                raise RuntimeError(
                    f"Expected at least {expected_eval_case_count} golden skill eval cases, got {len(eval_cases)}"
                )
        finally:
            _stop_process_tree(process, windows=windows)

    if stray_bin_data.exists():
        raise RuntimeError(f"Packaged launcher created stray data under bin/: {stray_bin_data}")
    if not token_path.is_file():
        raise RuntimeError(f"Expected auth token under unpacked data root: {token_path}")
    if not control_db_path.is_file():
        raise RuntimeError(f"Expected Go control SQLite DB under unpacked data root: {control_db_path}")

    return {
        "booted": True,
        "port": port,
        "htmlBytes": len(root_html),
        "authEnforced": True,
        "builtinSkillCount": len(builtin_skills),
        "evalCaseCount": len(eval_cases),
        "tokenFile": token_path.relative_to(unpacked_dir).as_posix(),
        "controlDbFile": control_db_path.relative_to(unpacked_dir).as_posix(),
        "strayBinDataAbsent": True,
    }


def verify_native_package_bundle(
    *,
    root: Path = PROJECT_ROOT,
    binaries_dir: Path | None = None,
    version: str | None = None,
    windows: bool | None = None,
    skip_boot: bool = False,
    boot_timeout_seconds: float = 60.0,
) -> dict[str, Any]:
    resolved_root = root.resolve()
    is_windows = (os.name == "nt") if windows is None else windows
    resolved_version = (version or (resolved_root / "VERSION").read_text(encoding="utf-8")).strip()
    expected_builtin_count = len(list((resolved_root / "skills" / "builtin").glob("*.json")))
    eval_cases_path = resolved_root / "evals" / "golden" / "skills" / "skill_eval_cases.jsonl"
    expected_eval_case_count = sum(1 for line in eval_cases_path.read_text(encoding="utf-8").splitlines() if line.strip())

    with tempfile.TemporaryDirectory(prefix="deepseek-native-pkg-", ignore_cleanup_errors=True) as tmp_str:
        tmp_dir = Path(tmp_str).resolve()
        bundle_dir = native_bundle.build_native_bundle(
            root=resolved_root,
            output_dir=tmp_dir / "bundle-out",
            name=native_bundle.APP_NAME,
            binaries_dir=binaries_dir,
            skip_frontend_build=True,
            windows=is_windows,
        )
        native_bundle.verify_zero_python_bundle(bundle_dir)

        archive_path = release.build_native_release_zip(
            resolved_root,
            tmp_dir / "release-out",
            resolved_version,
            binaries_dir=binaries_dir,
            windows=is_windows,
        )
        release.verify_zero_python_archive(archive_path)

        unpacked_dir = tmp_dir / "unpacked"
        bin_entries = _safe_extract_native_archive(archive_path, unpacked_dir, windows=is_windows)
        native_bundle.verify_zero_python_bundle(unpacked_dir)

        if skip_boot:
            boot_report: dict[str, Any] = {"booted": False, "skipped": True}
        else:
            boot_report = _boot_and_probe_unpacked_bundle(
                unpacked_dir,
                expected_builtin_count=expected_builtin_count,
                expected_eval_case_count=expected_eval_case_count,
                windows=is_windows,
                clean_cwd=tmp_dir / "clean-cwd",
                timeout_seconds=boot_timeout_seconds,
            )

        context = _load_source_context(resolved_version)
        return {
            "status": "PASS",
            "platform": "windows" if is_windows else "posix",
            "version": resolved_version,
            "testedRevision": context.get("testedRevision", ""),
            "sourceCommit": context.get("testedRevision", ""),
            "sourceTreeDirty": context.get("sourceTreeDirty", False),
            "requiredBinaryCount": len(native_bundle.NATIVE_REQUIRED_BINARIES),
            "archiveName": archive_path.name,
            "archiveBinEntries": bin_entries,
            "expectedBuiltinSkillCount": expected_builtin_count,
            "expectedEvalCaseCount": expected_eval_case_count,
            "zeroPythonBundleVerified": True,
            "zeroPythonArchiveVerified": True,
            "boot": boot_report,
        }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=PROJECT_ROOT)
    parser.add_argument("--binaries-dir", type=Path, default=None)
    parser.add_argument("--version", default="")
    parser.add_argument("--windows", action="store_true", default=os.name == "nt")
    parser.add_argument("--posix", action="store_true", help="Verify POSIX permissions and binary names.")
    parser.add_argument("--skip-boot", action="store_true")
    parser.add_argument("--boot-timeout", type=float, default=60.0)
    parser.add_argument("--out", type=Path, default=None)
    args = parser.parse_args(argv)

    windows_mode = False if args.posix else bool(args.windows)
    report = verify_native_package_bundle(
        root=args.root,
        binaries_dir=args.binaries_dir,
        version=args.version or None,
        windows=windows_mode,
        skip_boot=args.skip_boot,
        boot_timeout_seconds=args.boot_timeout,
    )
    rendered = json.dumps(report, ensure_ascii=False, indent=2) + "\n"
    if args.out is not None:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(rendered, encoding="utf-8")
    print(rendered, end="")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
