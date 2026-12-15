from __future__ import annotations

from pathlib import Path

from scripts import check_doc_links


def _write(root: Path, relative: str, text: str) -> Path:
    path = root / relative
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")
    return path


def test_missing_relative_link_fails(tmp_path: Path) -> None:
    doc = _write(tmp_path, "README.md", "[missing](docs/missing.md)\n")

    errors = check_doc_links.check_files(tmp_path, [doc])

    assert len(errors) == 1
    assert "README.md" in errors[0]
    assert "docs/missing.md" in errors[0]


def test_existing_external_and_anchor_links_pass(tmp_path: Path) -> None:
    _write(tmp_path, "docs/existing.md", "# Existing\n")
    doc = _write(
        tmp_path,
        "README.md",
        "[ok](docs/existing.md) [web](https://example.com/page) [anchor](#section)\n",
    )

    assert check_doc_links.check_files(tmp_path, [doc]) == []


def test_links_inside_code_are_ignored(tmp_path: Path) -> None:
    doc = _write(
        tmp_path,
        "README.md",
        "`[inline](missing.md)`\n\n```markdown\n[fenced](missing.md)\n```\n",
    )

    assert check_doc_links.check_files(tmp_path, [doc]) == []


def test_link_is_resolved_relative_to_document(tmp_path: Path) -> None:
    _write(tmp_path, "README.md", "# Root\n")
    doc = _write(tmp_path, "docs/guide.md", "[root](../README.md) [dir](../docs)\n")

    assert check_doc_links.check_files(tmp_path, [doc]) == []
