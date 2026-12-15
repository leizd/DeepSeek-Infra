"""Check that relative Markdown links in tracked Markdown files resolve to existing paths."""

import re
import subprocess
import sys
from pathlib import Path
from urllib.parse import unquote, urlsplit
ROOT = Path(__file__).resolve().parents[1]
CODE = re.compile(r"`[^`\n]*`")
LINK = re.compile(r"\]\(([^)]+)\)")

def _strip_code(text: str) -> str:
    kept: list[str] = []
    fence: str | None = None
    for line in text.splitlines():
        stripped = line.lstrip()
        if fence is not None:
            if stripped.startswith(fence):
                fence = None
            continue
        if stripped.startswith(("```", "~~~")):
            fence = stripped[:3]
            continue
        kept.append(line)
    return CODE.sub("", "\n".join(kept))

def link_target(start_dir: Path, raw: str) -> Path | None:
    raw = raw.strip()
    parsed = urlsplit(raw)
    if not raw or raw.startswith(("#", "//")) or parsed.scheme or parsed.netloc:
        return None
    path = unquote(parsed.path)
    if not path or path.startswith("/"):
        return None
    return (start_dir / path).resolve()

def check_files(root: Path = ROOT, markdown_files: list[Path] | None = None) -> list[str]:
    errors: list[str] = []
    files = markdown_files
    if files is None:
        result = subprocess.run(["git", "-C", str(root), "ls-files", "-z", "--", "*.md"], capture_output=True)
        if result.returncode == 0:
            files = [root / item for item in result.stdout.decode("utf-8").split("\0") if item and (root / item).is_file()]
        else:
            files = list(root.rglob("*.md"))
    for doc in files:
        for match in LINK.finditer(_strip_code(doc.read_text(encoding="utf-8"))):
            raw = match.group(1).strip()
            target = link_target(doc.parent, raw)
            if target is not None and not target.exists():
                errors.append(f"{doc.relative_to(root).as_posix()}: broken link → {raw}  (resolved: {target})")
    return errors

def main() -> None:
    errors = check_files()
    if errors:
        print(f"Broken doc links ({len(errors)}):")
        for error in errors:
            print(f"  {error}")
        sys.exit(1)
    print("All doc links OK")
    sys.exit(0)

if __name__ == "__main__":
    main()
