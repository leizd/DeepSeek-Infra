#!/usr/bin/env python3
"""Check the version and exact-revision manifest for a native candidate."""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from pathlib import Path
from typing import Any, TypedDict

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from deepseek_infra.infra.diagnostics.evidence_manifest import validate_evidence_manifest, validate_manifest_checksum  # noqa: E402
from deepseek_infra.infra.diagnostics.runtime_doctor import CheckResult, STATUS_FAIL, STATUS_PASS  # noqa: E402
from deepseek_infra.infra.diagnostics.version import APP_VERSION  # noqa: E402





GARBLED_PATTERNS = (
    re.compile(r"\?{3,}"),  # three or more question marks (encoding fallback)
    re.compile("\u951f\u65a4\u62f7"),  # classic GBK/UTF-8 mojibake
    re.compile(r"\ufffd"),  # Unicode replacement character
)


GARBLED_EXACT_PATHS = (
    "CHANGELOG.md",
    "Dockerfile",
    "README.md",
)


GARBLED_GLOBS = (
    ".github/workflows/*.yml",
    "scripts/*.py",
    "docs/**/*.md",
    "deepseek_infra/**/*.py",
)


def _read(path: Path) -> str:
    try:
        return path.read_text(encoding="utf-8")
    except OSError as exc:
        return f"__PREFLIGHT_READ_ERROR__: {exc}"


_INLINE_CODE_RE = re.compile(r"`[^`\n]+`")
_FENCE_RE = re.compile(r"(```|~~~)[^\n]*\n.*?\n\1", re.DOTALL)


def _strip_code_spans(text: str) -> str:
    """Remove inline code and fenced code blocks so literal examples of
    garbled patterns inside documentation do not trigger the sanity check.
    """
    text = _FENCE_RE.sub("", text)
    return _INLINE_CODE_RE.sub("", text)


def _encoding_scan_paths(root: Path) -> list[tuple[str, Path]]:
    """Return release-facing files covered by the encoding sanity gate."""
    seen: set[str] = set()
    paths: list[tuple[str, Path]] = []

    def add(rel: str, path: Path) -> None:
        if rel in seen or not path.is_file():
            return
        seen.add(rel)
        paths.append((rel, path))

    for rel in GARBLED_EXACT_PATHS:
        add(rel, root / rel)

    for pattern in GARBLED_GLOBS:
        for path in sorted(root.glob(pattern)):
            if path.is_file():
                add(path.relative_to(root).as_posix(), path)

    return paths


def check_docs_encoding_sanity(root: Path) -> CheckResult:
    """Detect encoding corruption in release-facing files.

    Catches the kind of mojibake that appeared in CHANGELOG.md for v2.3.3
    before it was polished in v2.3.4. Inline code spans and fenced blocks are
    ignored for Markdown because they may intentionally document the checked
    patterns.
    """
    findings: list[dict[str, Any]] = []
    checked_paths: list[str] = []
    for rel, path in _encoding_scan_paths(root):
        checked_paths.append(rel)
        text = _read(path)
        if path.suffix.lower() == ".md":
            text = _strip_code_spans(text)
        for pattern in GARBLED_PATTERNS:
            for match in pattern.finditer(text):
                findings.append({"path": rel, "pattern": pattern.pattern, "snippet": text[max(0, match.start() - 20):match.end() + 20]})
    if findings:
        paths = sorted({f["path"] for f in findings})
        return CheckResult(
            "docs_encoding_sanity",
            STATUS_FAIL,
            f"encoding corruption detected in {', '.join(paths)}; fix mojibake before release",
            {"findings": findings[:10]},
        )
    return CheckResult("docs_encoding_sanity", STATUS_PASS, "no encoding corruption in release-facing files", {"checked": checked_paths})


class PreflightReport(TypedDict, total=False):
    version: str
    testedRevision: str
    status: str
    errors: list[str]


def run_preflight(root: Path, version: str, *, expected_revision: str, require_evidence: bool) -> PreflightReport:
    errors: list[str] = []
    if version != (root / "VERSION").read_text(encoding="utf-8").strip():
        errors.append("requested release version differs from VERSION")
    encoding = check_docs_encoding_sanity(root)
    if encoding.status == STATUS_FAIL:
        errors.append(encoding.detail)
    path = root / "docs" / "evidence" / f"evidence-manifest-v{version}.json"
    if path.is_file() or require_evidence:
        errors.extend(validate_manifest_checksum(path))
        if not errors:
            errors.extend(validate_evidence_manifest(root, version=version, expected_revision=expected_revision, github_sha=expected_revision))
    return {
        "version": version,
        "testedRevision": expected_revision,
        "status": "FAIL" if errors else "PASS" if path.is_file() else "PENDING",
        "errors": errors,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=ROOT)
    parser.add_argument("--version", default=APP_VERSION)
    parser.add_argument("--expected-revision", default=os.environ.get("GITHUB_SHA"))
    parser.add_argument("--ga", action="store_true", help="require a complete assembled evidence manifest")
    parser.add_argument("--provenance-strict", action="store_true", help="require evidence for the exact requested revision")
    parser.add_argument("--json", action="store_true", help="emit the verification result as JSON")
    args = parser.parse_args(argv)
    try:
        revision = args.expected_revision or subprocess.check_output(
            ["git", "rev-parse", "HEAD"], cwd=args.root, text=True, timeout=15
        ).strip()
        report = run_preflight(args.root, args.version, expected_revision=revision, require_evidence=args.ga or args.provenance_strict)
    except (ValueError, OSError, subprocess.SubprocessError) as exc:
        report = {"version": args.version, "status": "FAIL", "errors": [str(exc)]}
    if args.json:
        print(json.dumps(report, indent=2))
    else:
        print(f"Native release v{args.version} {report['status']}")
        for error in report["errors"]:
            print(error)
    return int(report["status"] == "FAIL")


if __name__ == "__main__":
    raise SystemExit(main())
