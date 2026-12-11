"""The production-entry inventory matches the ownership matrix and live sources."""

from __future__ import annotations

import json
import runpy
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SNAPSHOT = ROOT / "release" / "production_runtime_inventory_v1.json"


def test_production_runtime_inventory_matches_sources() -> None:
    completed = subprocess.run(
        [sys.executable, str(ROOT / "scripts" / "production_runtime_inventory.py"), "--check"],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    assert completed.returncode == 0, completed.stderr

    inventory = json.loads(SNAPSHOT.read_text(encoding="utf-8"))
    ownership = json.loads((ROOT / "release" / "native_runtime_ownership_v1.json").read_text(encoding="utf-8"))
    python_ids = [
        item["id"]
        for item in ownership["domains"]
        if item.get("production", True) is True and item["current_owner"] == "python"
    ]
    rust_ids = [
        item["id"]
        for item in ownership["domains"]
        if item.get("production", True) is True and item["current_owner"] == "rust"
    ]
    go_ids = [
        item["id"]
        for item in ownership["domains"]
        if item.get("production", True) is True and item["current_owner"] == "go"
    ]
    assert inventory["current_production_authority"] == ownership["current_production_authority"]
    assert inventory["ownership_domains_current_owner_python"] == python_ids
    assert inventory["ownership_domains_current_owner_rust"] == rust_ids
    assert inventory["ownership_domains_current_owner_go"] == go_ids
    assert {"policy_crud", "target_registry"} <= set(go_ids)
    assert {"authority_retention_store", "backup_catalog_store", "automation_store"} <= set(rust_ids)
    assert isinstance(inventory["http_routes_only_on_python"], list)
    assert inventory["legacy_production_entries"] == []
    retired_by_id = {item["id"]: item for item in inventory["retired_python_entries"]}
    assert {
        "root_app_shim",
        "launch_desktop_server_mobile",
        "desktop_webview",
        "launcher_package",
        "android_python_bridge",
        "pyinstaller_build",
        "desktop_pyinstaller_spec",
        "mobile_pyinstaller_spec",
        "backup_worker",
        "federation_node",
        "federation_http_app_oracle",
    } <= set(retired_by_id)
    assert all(item["absent"] is True for item in inventory["retired_python_entries"])
    shim_ids = {item["id"] for item in inventory["offline_oracle_shims"]}
    assert {"python_http_server_oracle"} == shim_ids
    assert all(item["marker_present"] for item in inventory["offline_oracle_shims"])
    native_ids = {item["id"] for item in inventory["native_or_gap_entries"]}
    assert "stateless_mcp_server" in native_ids
    stateless = next(item for item in inventory["native_or_gap_entries"] if item["id"] == "stateless_mcp_server")
    assert stateless["executor"] == "rust"
    assert stateless["marker_present"] is True
    assert all(item["marker_present"] for item in inventory["native_or_gap_entries"])
    android = next(item for item in inventory["native_or_gap_entries"] if item["id"] == "android_activity")
    assert android["executor"] == "rust_go"
    assert android["packaged_native_binary"] is True
    assert inventory["background_workers_still_python_or_typescript"] == []


def test_native_media_routes_and_proxy_writes_are_complete() -> None:
    generator = runpy.run_path(str(ROOT / "scripts" / "production_runtime_inventory.py"))
    inventory = generator["build_inventory"]()
    remaining = {(row["method"], row["path"]) for row in inventory["http_routes_only_on_python"]}
    assert not ({
        ("get", "/api/media"),
        ("post", "/api/media"),
        ("get", "/api/media/{media_id}"),
        ("patch", "/api/media/{media_id}"),
        ("delete", "/api/media/{media_id}"),
        ("get", "/api/media/{media_id}/segments"),
        ("post", "/api/media/{media_id}/process"),
    } & remaining)
    rust_media = (ROOT / "rust/crates/deepseek-gateway/src/media_segment_routes.rs").read_text(encoding="utf-8")
    go_public = (ROOT / "go/internal/api/public.go").read_text(encoding="utf-8")
    assert '"/api/media/:media_id/process"' in rust_media
    assert "control_proxy::proxy_api_to_go" in rust_media
    assert "mediaCreate(" in go_public and "mediaPatch(" in go_public and "mediaProcess(" in go_public

    assert not ({
        ("post", "/api/semantic-cache"),
        ("post", "/api/compress-context"),
        ("get", "/api/share-target"),
        ("post", "/share-target"),
    } & remaining)



def test_retired_workspace_routes_remain_in_the_ownership_inventory() -> None:
    from scripts.archived_workspace_oracle import ARCHIVE_COMMIT

    generator = runpy.run_path(str(ROOT / "scripts" / "production_runtime_inventory.py"))
    fixture = json.loads(generator["RETIRED_WORKSPACE_ROUTES"].read_text(encoding="utf-8"))
    assert fixture["sourceCommit"] == ARCHIVE_COMMIT
    paths = (
        "deepseek_infra/web/routes/backup_governance.py",
        "deepseek_infra/web/routes/workspace.py",
    )
    legacy: set[tuple[str, str, str]] = set()
    for path in paths:
        source = subprocess.check_output(["git", "show", f"{ARCHIVE_COMMIT}:{path}"], cwd=ROOT, encoding="utf-8")
        legacy.update((match[1], match[2], path) for match in generator["ROUTE_RE"].finditer(source))
    live: set[tuple[str, str, str]] = set()
    for path in paths:
        if (ROOT / path).exists():
            live.update(
                (match[1], match[2], path)
                for match in generator["ROUTE_RE"].finditer((ROOT / path).read_text(encoding="utf-8"))
            )
    archived_routes = {(row["method"], row["path"], row["file"]) for row in fixture["routes"]}
    assert len(archived_routes) == len(fixture["routes"])
    assert archived_routes == legacy - live
    assert not generator["build_inventory"]()["http_routes_only_on_python"]
