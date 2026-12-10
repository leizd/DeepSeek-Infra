from __future__ import annotations

import json
from pathlib import Path


from deepseek_infra.core.config import settings

REPO_ROOT = Path(__file__).resolve().parents[1]
RUST_GATEWAY_SRC = REPO_ROOT / "rust/crates/deepseek-gateway/src"
RUST_GATEWAY_LIB = RUST_GATEWAY_SRC / "lib.rs"
INVENTORY_SNAPSHOT = REPO_ROOT / "release/production_runtime_inventory_v1.json"


def _auth_headers() -> dict[str, str]:
    if settings.auth.enabled and settings.auth.token:
        return {"Authorization": f"Bearer {settings.auth.token}"}
    return {}


def test_s5_read_routes_registered_and_removed_from_inventory() -> None:
    lib_src = RUST_GATEWAY_LIB.read_text(encoding="utf-8")
    route_src = (RUST_GATEWAY_SRC / "backup_restore_read_routes.rs").read_text(
        encoding="utf-8"
    )
    inventory = json.loads(INVENTORY_SNAPSHOT.read_text(encoding="utf-8"))

    assert ".merge(backup_restore_read_routes::router())" in lib_src
    assert '"/api/workspace/backups/:backup_id"' in route_src
    assert '"/api/workspace/backups/:backup_id/download"' in route_src
    assert '"/api/workspace/restores"' in route_src
    assert '"/api/workspace/restores/:restore_id"' in route_src

    python_only = {
        (item["method"], item["path"])
        for item in inventory.get("http_routes_only_on_python", [])
    }
    assert ("get", "/api/workspace/backups/{backup_id}") not in python_only
    assert ("get", "/api/workspace/backups/{backup_id}/download") not in python_only
    assert ("get", "/api/workspace/restores") not in python_only
    assert ("get", "/api/workspace/restores/{restore_id}") not in python_only
    assert ("delete", "/api/workspace/backups/{backup_id}") not in python_only
    assert ("delete", "/api/workspace/restores/{restore_id}") not in python_only
