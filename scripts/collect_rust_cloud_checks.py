"""Reassemble the Rust Cloud checks report from the same run's parallel lanes."""

from __future__ import annotations

import argparse
import os
import shutil
import sys
from pathlib import Path

from deepseek_infra.infra.diagnostics.evidence_revision import load_source_context

CHECK_LANES = ("workspace", "media-reads", "media-writes", "agent")
SHARED_REPORTS = {"source-context.json", "storage.json", "loopback-preflight.xml", "agent-worker-build.log"}


def collect_checks(downloads: Path, out: Path, *, revision: str, run_id: str) -> None:
    parts = {lane: downloads / f"rust-cloud-check-{lane}-{revision}" for lane in CHECK_LANES}
    for lane, part in parts.items():
        context = load_source_context(part / "source-context.json")
        if (
            context is None
            or context["schemaVersion"] != 2
            or context["testedRevision"] != revision
            or str(context["workflowRunId"]) != run_id
        ):
            raise ValueError(f"{lane} report does not belong to run {run_id} at {revision}")

    for lane, part in parts.items():
        for source in sorted(part.rglob("*")):
            if not source.is_file():
                continue
            relative = source.relative_to(part)
            destination = out / relative
            if relative.as_posix() in SHARED_REPORTS:
                per_lane = out / "lanes" / lane / relative
                per_lane.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(source, per_lane)
            elif destination.exists():
                raise ValueError(f"duplicate Rust Cloud report: {relative}")
            if not destination.exists():
                destination.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(source, destination)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--downloads", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    try:
        collect_checks(args.downloads, args.out, revision=os.environ["GITHUB_SHA"], run_id=os.environ["GITHUB_RUN_ID"])
    except (KeyError, OSError, ValueError) as exc:
        print(f"Rust Cloud report collection failed: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
