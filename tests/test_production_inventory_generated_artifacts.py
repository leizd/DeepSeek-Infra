from __future__ import annotations

import importlib.util
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def test_inventory_forbids_reintroducing_retired_python_entrypoints_and_specs(
    tmp_path: Path,
    monkeypatch,
) -> None:
    name = "production_inventory_retired_guard_test"
    spec = importlib.util.spec_from_file_location(name, ROOT / "scripts/production_runtime_inventory.py")
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    monkeypatch.setitem(sys.modules, name, module)
    spec.loader.exec_module(module)
    monkeypatch.setattr(module, "ROOT", tmp_path)

    for rel in ("app.py", "launch.py", "scripts/build_exe.py", "DeepSeekInfra.spec", "DeepSeekMobile.spec"):
        reintroduced = tmp_path / rel
        reintroduced.parent.mkdir(parents=True, exist_ok=True)
        reintroduced.write_text("# reintroduced legacy python entry\n", encoding="utf-8")

    records = {item["path"]: module._retired_entry_record(item) for item in module.RETIRED_PYTHON_ENTRIES}
    for rel in ("app.py", "launch.py", "scripts/build_exe.py", "DeepSeekInfra.spec", "DeepSeekMobile.spec"):
        assert records[rel]["absent"] is False

    # And when absent, every retired entry reports absent=True.
    for rel in ("app.py", "launch.py", "scripts/build_exe.py", "DeepSeekInfra.spec", "DeepSeekMobile.spec"):
        (tmp_path / rel).unlink()
    clean_records = [module._retired_entry_record(item) for item in module.RETIRED_PYTHON_ENTRIES]
    assert all(item["absent"] is True for item in clean_records)
