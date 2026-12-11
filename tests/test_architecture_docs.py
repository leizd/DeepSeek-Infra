"""Guard the current bilingual architecture and its historical references."""

from __future__ import annotations

import xml.etree.ElementTree as ET
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
VERSION = (ROOT / "VERSION").read_text(encoding="utf-8").strip()


def _read(path: Path) -> str:
    return path.read_text(encoding="utf-8")


SVG = {"svg": "http://www.w3.org/2000/svg"}
VERSIONED_PROTOCOL = "gRPC / Protobuf v1"


@pytest.mark.parametrize(
    ("filename", "language", "offline_label"),
    [
        ("architecture.svg", "en", "Offline Python tooling"),
        ("architecture.zh-CN.svg", "zh-CN", "Python 离线工具"),
    ],
)
def test_architecture_svg_models_the_native_boundaries(filename: str, language: str, offline_label: str) -> None:
    path = ROOT / "docs" / "assets" / filename
    svg = ET.parse(path).getroot()
    assert svg.get("role") == "img"
    assert svg.get("{http://www.w3.org/XML/1998/namespace}lang") == language
    assert svg.find("svg:title", SVG) is not None
    assert svg.find("svg:desc", SVG) is not None

    runtime = svg.find("svg:g[@id='native-runtime']", SVG)
    assert runtime is not None
    runtime_ids = {item.get("id") for item in runtime.iter()}
    assert {"gateway", "control", "worker", "workspace-state", "control-state", "worker-state"} <= runtime_ids
    assert {"gateway-control", "control-worker"} <= runtime_ids
    offline = svg.find("svg:g[@id='offline-python']", SVG)
    assert offline is not None and offline_label in "".join(offline.itertext())
    assert "offline-python" not in runtime_ids

    labels = " ".join(svg.itertext())
    for label in (
        f"v{VERSION}", "deepseek-launch", "deepseek-gateway", "deepseekd", "deepseek-worker",
        "CGO_ENABLED=0", "go-control/", "actionId + executionEpoch", VERSIONED_PROTOCOL,
        "/v1", "/mcp", "/a2a", ":8000", ":8090", ":8092", ":50052",
        "deepseek-stateless-mcp", "Redis",
    ):
        assert label in labels, f"{filename}: missing {label}"
    assert not any(term in labels for term in (
        "Python Default Runtime", "Optional Rust Sidecar", "Python fallback",
        "Python 默认运行时", "可选 Rust 旁车", "Python 回退", "Chaquopy", "pywebview",
    ))


def test_editable_architecture_models_the_native_call_path() -> None:
    diagram = _read(ROOT / "docs" / "assets" / "architecture.mmd")
    for label in (
        "deepseek-launch", "deepseek-gateway", "deepseekd", "deepseek-worker",
        "gateway -->", "control -->", "go-control/", VERSIONED_PROTOCOL, "actionId + executionEpoch",
        "offline_python", "deepseek-stateless-mcp",
    ):
        assert label in diagram
    assert "Python 默认权威运行时" not in diagram


def test_readme_offers_bilingual_architecture_svgs() -> None:
    readme = _read(ROOT / "README.md")
    assert "docs/assets/architecture.svg" in readme
    assert "docs/assets/architecture.zh-CN.svg" in readme
    assert "<details open>" in readme
    assert "中文架构图" in readme
    assert "English architecture" in readme


def test_readme_links_to_architecture_md() -> None:
    readme = _read(ROOT / "README.md")
    assert "docs/ARCHITECTURE.md" in readme


def test_architecture_md_contains_mermaid_diagram() -> None:
    doc = _read(ROOT / "docs" / "ARCHITECTURE.md")
    assert "```mermaid" in doc
    assert "flowchart TB" in doc
    assert "(assets/architecture.zh-CN.svg)" in doc
    assert "(assets/architecture.mmd)" in doc


def test_architecture_md_states_native_5_0_authority() -> None:
    doc = _read(ROOT / "docs" / "ARCHITECTURE.md")
    assert f"适用版本：v{VERSION}" in doc
    assert '"rust_go"' in doc
    assert "CGO_ENABLED=0" in doc
    assert "零 Python 解释器" in doc


def test_architecture_md_preserves_historical_sidecar_reference() -> None:
    doc = _read(ROOT / "docs" / "ARCHITECTURE.md").lower()
    assert "可选 rust sidecar" in doc
    assert "deepseek_rust_" in doc
