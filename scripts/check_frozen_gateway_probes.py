#!/usr/bin/env python3
"""Compare the current Rust probe examples to the frozen gateway expectations."""

from __future__ import annotations

import argparse
import hashlib
import json
import subprocess
import sys
from pathlib import Path
from typing import Any


ROOT = Path(__file__).resolve().parents[1]
FIXTURE = ROOT / "compat/native-runtime/gateway-probes-v5.json"
FIXTURE_SHA256 = "cc3282efc2a5e6917aaf1b7afb2796c050318f86167ba9ffdf80e02ec8c5d559"
PROBES = ("title", "file_routes", "chat_stream_events")


def compare(result: Any, expected: dict[str, Any]) -> list[str]:
    if not isinstance(result, dict):
        raise ValueError("native gateway probe must output an object")
    return [field for field, value in expected.items() if field not in result or result[field] != value]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--examples", type=Path, required=True, help="directory with the current compiled Rust examples")
    args = parser.parse_args(argv)
    results: dict[str, list[str]] = {}
    try:
        raw = FIXTURE.read_bytes()
        if hashlib.sha256(raw).hexdigest() != FIXTURE_SHA256:
            raise ValueError("frozen gateway probe fixture checksum mismatch")
        fixture = json.loads(raw)
        if set(fixture["probes"]) != set(PROBES) or any(not fixture["probes"][name] for name in PROBES):
            raise ValueError("frozen gateway probe inventory mismatch")
        for name in PROBES:
            binary = args.examples.resolve() / f"{name}_parity_probe"
            if sys.platform == "win32":
                binary = binary.with_suffix(".exe")
            output = subprocess.check_output([str(binary)], timeout=60)
            results[name] = compare(json.loads(output), fixture["probes"][name])
    except (KeyError, OSError, subprocess.SubprocessError, ValueError) as exc:
        print(exc, file=sys.stderr)
        return 1
    print(json.dumps({"referenceRevision": fixture["sourceRevision"], "mismatchedFields": results,
                      "status": "FAIL" if any(results.values()) else "PASS"}))
    return int(any(results.values()))


if __name__ == "__main__":
    raise SystemExit(main())
