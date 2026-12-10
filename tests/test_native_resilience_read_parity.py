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


def test_resilience_read_routes_registered_and_removed_from_inventory() -> None:
    lib_src = RUST_GATEWAY_LIB.read_text(encoding="utf-8")
    src = (RUST_GATEWAY_SRC / "resilience_read_routes.rs").read_text(encoding="utf-8")
    inventory = json.loads(INVENTORY_SNAPSHOT.read_text(encoding="utf-8"))

    assert ".merge(resilience_read_routes::router())" in lib_src
    for route_path in (
        "/api/workspace/resilience/journal",
        "/api/workspace/resilience/capacity-forecast",
        "/api/workspace/resilience/waves",
    ):
        assert f'"{route_path}"' in src

    python_only = {
        (item["method"], item["path"])
        for item in inventory.get("http_routes_only_on_python", [])
    }
    assert ("get", "/api/workspace/resilience/journal") not in python_only
    assert ("get", "/api/workspace/resilience/capacity-forecast") not in python_only
    assert ("get", "/api/workspace/resilience/waves") not in python_only
