"""Inventory production entries and ownership domains still on Python or server-side TypeScript.

The committed snapshot is ``release/production_runtime_inventory_v1.json``.
``--check`` fails when that snapshot drifts from the sources this script reads.
Python remains legal for offline tests, evals, oracles, and migration tools;
those are not production entries.
"""

from __future__ import annotations

import hashlib
import json
import re
import subprocess
import sys
from collections.abc import Mapping
from pathlib import Path
from typing import TypedDict

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from scripts import check_native_process_tree  # noqa: E402
OWNERSHIP_PATH = ROOT / "release" / "native_runtime_ownership_v1.json"
SNAPSHOT_PATH = ROOT / "release" / "production_runtime_inventory_v1.json"
RETIRED_HTTP_ROUTES = ROOT / "compat" / "native-runtime" / "retired-python-http-v5.json"

RETIRED_HTTP_SHA256 = "102e82ac9d373fc1def52f5e1a41075e38eb75b8ac6133e25d3ca306a41975f9"
RUST_ROUTE_RE = re.compile(r'\.route\(\s*"([^"]+)"')
GO_ROUTE_RE = re.compile(r'HandleFunc\("([^"]+)"')
PARAM_RE = re.compile(r"\{([A-Za-z0-9_]+)\}")


RETIRED_PYTHON_ENTRIES = (
    {"id": "python_http_oracle", "path": "deepseek_infra/app.py", "kind": "offline_oracle"},
    {"id": "python_http_routes", "path": "deepseek_infra/web", "kind": "offline_oracle"},
    {"id": "python_rust_sidecar_clients", "path": "deepseek_infra/infra/rust_core", "kind": "offline_oracle"},

    {
        "id": "root_app_shim",
        "path": "app.py",
        "kind": "server",
    },
    {
        "id": "launch_desktop_server_mobile",
        "path": "launch.py",
        "kind": "desktop",
    },
    {
        "id": "launch_mobile_shim",
        "path": "launch_mobile.py",
        "kind": "desktop",
    },
    {
        "id": "desktop_webview",
        "path": "deepseek_infra/desktop_app.py",
        "kind": "desktop",
    },
    {
        "id": "launcher_package",
        "path": "deepseek_infra/launcher",
        "kind": "desktop",
    },
    {
        "id": "launcher_server_command",
        "path": "deepseek_infra/launcher/runtime.py",
        "kind": "desktop",
    },
    {
        "id": "launcher_gui",
        "path": "deepseek_infra/launcher/gui.py",
        "kind": "desktop",
    },
    {
        "id": "launcher_mobile",
        "path": "deepseek_infra/launcher/mobile.py",
        "kind": "desktop",
    },
    {
        "id": "android_python_bridge",
        "path": "deepseek_infra/android_entry.py",
        "kind": "android",
    },
    {
        "id": "pyinstaller_build",
        "path": "scripts/build_exe.py",
        "kind": "desktop",
    },
    {
        "id": "desktop_pyinstaller_spec",
        "path": "DeepSeekInfra.spec",
        "kind": "desktop",
    },
    {
        "id": "mobile_pyinstaller_spec",
        "path": "DeepSeekMobile.spec",
        "kind": "desktop",
    },
    {
        "id": "backup_worker",
        "path": "deepseek_infra/backup_worker.py",
        "kind": "background_worker",
    },
    {
        "id": "federation_node",
        "path": "deepseek_infra/federation_app.py",
        "kind": "server",
    },
    {
        "id": "federation_http_app_oracle",
        "path": "deepseek_infra/web/federation_app.py",
        "kind": "offline_oracle",
    },
)

# The historical oracle runs only from its archived revision.
OFFLINE_ORACLE_SHIMS: tuple[dict[str, object], ...] = ()

# Active legacy Python production entries (must stay empty after Wave 1).
LEGACY_ENTRIES: tuple[dict[str, object], ...] = ()

# These inputs are native, but they are not yet the only production entry.
# Android looks for a gateway binary that the APK build does not package.
NATIVE_OR_GAP_ENTRIES = (
    {
        "id": "root_container_image",
        "path": "Dockerfile",
        "kind": "server",
        "executor": "rust_go",
        "marker": "deepseek-gateway",
    },
    {
        "id": "root_compose",
        "path": "docker-compose.yml",
        "kind": "server",
        "executor": "rust_go",
        "marker": "deepseek-infra:5.0.0",
    },
    {
        "id": "native_compose",
        "path": "docker-compose.native.yml",
        "kind": "server",
        "executor": "rust_go",
        "marker": "DEEPSEEKD_MODE: authoritative",
    },
    {
        "id": "native_entrypoint",
        "path": "packaging/native/entrypoint.sh",
        "kind": "server",
        "executor": "rust_go",
        "marker": "exec deepseek-launch --server",
    },
    {
        "id": "android_activity",
        "path": "android/app/src/main/java/com/deepseek/mobile/MainActivity.java",
        "kind": "android",
        "executor": "rust_go",
        "marker": "startNativeServer",
        "packaged_native_binary": True,
    },
    {
        "id": "native_desktop_bundle",
        "path": "scripts/native_bundle.py",
        "kind": "desktop",
        "executor": "rust_go",
        "marker": "verify_zero_python_bundle",
    },
    {
        "id": "native_release_archive",
        "path": "scripts/release.py",
        "kind": "release",
        "executor": "rust_go",
        "marker": "verify_zero_python_archive",
    },
    {
        "id": "native_supervisor",
        "path": "go/cmd/deepseek-launch/main.go",
        "kind": "server",
        "executor": "rust_go",
        "marker": "launch.ProductionPlan",
    },
    {
        "id": "stateless_mcp_server",
        "path": "rust/crates/deepseek-stateless-mcp/src/main.rs",
        "kind": "stateless_mcp",
        "executor": "rust",
        "marker": "stateless_mcp_listening",
    },
    {
        "id": "stateless_mcp_image",
        "path": "stateless-mcp/Dockerfile",
        "kind": "stateless_mcp",
        "executor": "rust",
        "marker": "deepseek-stateless-mcp",
    },
    {
        "id": "stateless_mcp_compose",
        "path": "docker-compose.stateless-mcp.yml",
        "kind": "stateless_mcp",
        "executor": "rust",
        "marker": "deepseek-stateless-mcp",
    },
    {
        "id": "stateless_mcp_task_worker",
        "path": "rust/crates/deepseek-stateless-mcp/src/runner.rs",
        "kind": "background_worker",
        "executor": "rust",
        "marker": "MCP_TASK_PROGRAM",
    },
)

BACKGROUND_WORKERS_STILL_PYTHON: tuple[dict[str, str], ...] = ()


def _posix(path: Path) -> str:
    return path.relative_to(ROOT).as_posix()


def _normalize(path: str) -> str:
    return PARAM_RE.sub(r":\1", path)


def _python_routes() -> list[dict[str, str]]:
    content = RETIRED_HTTP_ROUTES.read_bytes()
    if hashlib.sha256(content).hexdigest() != RETIRED_HTTP_SHA256:
        raise ValueError("archived Python route inventory checksum mismatch")
    return list(json.loads(content)["routes"])


def _native_route_paths() -> set[str]:
    found: set[str] = set()
    gateway = ROOT / "rust" / "crates" / "deepseek-gateway" / "src"
    for path in gateway.rglob("*.rs"):
        found.update(RUST_ROUTE_RE.findall(path.read_text(encoding="utf-8")))
    for path in (ROOT / "go").rglob("*.go"):
        if path.name.endswith("_test.go"):
            continue
        found.update(GO_ROUTE_RE.findall(path.read_text(encoding="utf-8")))
    return found


def _routes_only_on_python(native_paths: set[str]) -> list[dict[str, str]]:
    missing: list[dict[str, str]] = []
    for route in _python_routes():
        path = _normalize(route["path"])
        if path not in native_paths:
            missing.append(route)
    return missing


def _domains() -> tuple[list[str], list[str], list[str], str]:
    document = json.loads(OWNERSHIP_PATH.read_text(encoding="utf-8"))
    python_ids: list[str] = []
    rust_ids: list[str] = []
    go_ids: list[str] = []
    for item in document["domains"]:
        if item.get("production", True) is not True:
            continue
        owner = str(item.get("current_owner") or "")
        domain_id = str(item["id"])
        if owner == "python":
            python_ids.append(domain_id)
        elif owner == "rust":
            rust_ids.append(domain_id)
        elif owner == "go":
            go_ids.append(domain_id)
    return python_ids, rust_ids, go_ids, str(document["current_production_authority"])


def _retired_entry_record(spec: Mapping[str, object]) -> dict[str, object]:
    path = ROOT / str(spec["path"])
    return {
        "id": spec["id"],
        "path": spec["path"],
        "kind": spec["kind"],
        "absent": not path.exists(),
    }


def _entry_record(spec: Mapping[str, object]) -> dict[str, object]:
    path = ROOT / str(spec["path"])
    text = path.read_text(encoding="utf-8")
    marker = str(spec["marker"])
    record = {
        "id": spec["id"],
        "path": spec["path"],
        "kind": spec["kind"],
        "executor": spec["executor"],
        "marker": marker,
        "marker_present": marker in text,
    }
    if "packaged_native_binary" in spec:
        record["packaged_native_binary"] = spec["packaged_native_binary"]
    if "generated_artifact" in spec:
        record["generated_artifact"] = spec["generated_artifact"]
    return record


class ProductionInventory(TypedDict):
    schema: str
    current_production_authority: str
    summary: str
    legacy_production_entries: list[dict[str, object]]
    retired_python_entries: list[dict[str, object]]
    offline_oracle_shims: list[dict[str, object]]
    native_or_gap_entries: list[dict[str, object]]
    background_workers_still_python_or_typescript: list[dict[str, str]]
    ownership_domains_current_owner_python: list[str]
    ownership_domains_current_owner_rust: list[str]
    ownership_domains_current_owner_go: list[str]
    non_production_left_on_python_or_typescript: list[str]
    http_routes_only_on_python: list[dict[str, str]]


def build_inventory() -> ProductionInventory:
    python_ids, rust_ids, go_ids, authority = _domains()
    native_paths = _native_route_paths()
    return {
        "schema": "deepseek.production_runtime_inventory.v1",
        "current_production_authority": authority,
        "summary": (
            "Container, Android APK packaging, desktop native staging (native_bundle.py), "
            "native release archiving (release.py --native-only), stateless MCP, and "
            "all production background workers execute natively in Rust and Go. "
            "All legacy Python production entrypoints and PyInstaller bundlers are retired "
            "and mechanically forbidden from reintroduction; current_production_authority is "
            f"{authority}."
        ),
        "legacy_production_entries": [_entry_record(item) for item in LEGACY_ENTRIES],
        "retired_python_entries": [_retired_entry_record(item) for item in RETIRED_PYTHON_ENTRIES],
        "offline_oracle_shims": [_entry_record(item) for item in OFFLINE_ORACLE_SHIMS],
        "native_or_gap_entries": [_entry_record(item) for item in NATIVE_OR_GAP_ENTRIES],
        "background_workers_still_python_or_typescript": list(BACKGROUND_WORKERS_STILL_PYTHON),
        "ownership_domains_current_owner_python": python_ids,
        "ownership_domains_current_owner_rust": rust_ids,
        "ownership_domains_current_owner_go": go_ids,
        "non_production_left_on_python_or_typescript": [
            "offline_eval_oracle",
            "migration_release_tooling",
            "browser_ui",
        ],
        "http_routes_only_on_python": _routes_only_on_python(native_paths),
    }


def check_toolkit_budget() -> int:
    files = subprocess.check_output(["git", "ls-files", "-z", "*.py"], cwd=ROOT).decode("utf-8")
    allowed = ("scripts/", "evals/", "deepseek_infra/infra/evaluation/", "deepseek_infra/infra/diagnostics/")
    package_markers = {"deepseek_infra/__init__.py", "deepseek_infra/infra/__init__.py"}
    count = 0
    for name in files.split("\0"):
        path = ROOT / name
        if not name or name.startswith("tests/") or not path.is_file():
            continue
        if name not in package_markers and not name.startswith(allowed):
            raise ValueError(f"Python file outside the offline toolkit: {name}")
        count += len(path.read_bytes().splitlines())
    if count >= 20_000:
        raise ValueError(f"offline Python toolkit has {count:,} lines, which exceeds its 19,999-line budget")
    return count


def main(argv: list[str] | None = None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    inventory = build_inventory()
    encoded = json.dumps(inventory, indent=2, ensure_ascii=False) + "\n"
    if args == ["--check"]:
        reintroduced = [item["path"] for item in inventory["retired_python_entries"] if not item["absent"]]
        if reintroduced:
            print(
                "retired Python production entrypoints must not be reintroduced: "
                + ", ".join(str(item) for item in reintroduced),
                file=sys.stderr,
            )
            return 1
        if inventory["legacy_production_entries"]:
            print("legacy_production_entries must remain empty in 5.0+", file=sys.stderr)
            return 1
        missing_shims = [item["id"] for item in inventory["offline_oracle_shims"] if not item["marker_present"]]
        if missing_shims:
            print("offline oracle startup guards missing: " + ", ".join(str(item) for item in missing_shims), file=sys.stderr)
            return 1
        missing_native = [item["id"] for item in inventory["native_or_gap_entries"] if not item["marker_present"]]
        if missing_native:
            print("native entry markers missing: " + ", ".join(str(item) for item in missing_native), file=sys.stderr)
            return 1
        if not check_native_process_tree.check_process_tree_isolation(ROOT).passed:
            print("native process tree isolation check failed", file=sys.stderr)
            return 1
        print(f"Offline Python toolkit: {check_toolkit_budget():,} source lines")
        current = SNAPSHOT_PATH.read_text(encoding="utf-8")
        if current != encoded:
            print("production runtime inventory snapshot is stale", file=sys.stderr)
            return 1
        if inventory["current_production_authority"] == "python" and not inventory["ownership_domains_current_owner_python"]:
            print("inventory lost the remaining python domains", file=sys.stderr)
            return 1
        return 0
    if args not in ([], ["--write"]):
        print("usage: production_runtime_inventory.py [--write|--check]", file=sys.stderr)
        return 2
    SNAPSHOT_PATH.write_text(encoded, encoding="utf-8", newline="\n")
    print(f"wrote {SNAPSHOT_PATH.as_posix()}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
