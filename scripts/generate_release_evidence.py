#!/usr/bin/env python3
"""Assemble evidence emitted by the native Docker acceptance job."""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from deepseek_infra.infra.diagnostics.native_docker_evidence import REPORTS, validate_native_docker  # noqa: E402
from scripts.release_evidence import stamp_release_report  # noqa: E402


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reports", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args(argv)
    try:
        report = stamp_release_report({
            "schema": "native-docker-release-evidence-v1",
            "ok": True,
            "reports": {name: json.loads((args.reports / file).read_text(encoding="utf-8")) for name, file in REPORTS.items()},
        }, root=ROOT)
        errors = validate_native_docker(report, report["testedRevision"])
        if errors:
            raise ValueError("\n".join(errors))
    except (OSError, ValueError, KeyError) as exc:
        print(exc, file=sys.stderr)
        return 1
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
