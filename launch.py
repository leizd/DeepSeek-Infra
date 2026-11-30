"""Double-clickable entry point.

Without arguments this opens the local desktop app window. ``--gui`` keeps the
legacy launcher available, and ``--server`` lets the bundled PyInstaller exe
run the HTTP server internally without opening another window.
"""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path


def _without_launcher_flags(args: list[str], *flags: str) -> list[str]:
    return [arg for arg in args if arg not in set(flags)]


def main() -> None:
    args = sys.argv[1:]
    native_bin = os.environ.get("DEEPSEEK_NATIVE_LAUNCH_BIN", "").strip()
    if native_bin and os.environ.get("DEEPSEEK_LEGACY_PYTHON") != "1" and not os.environ.get("PYTEST_CURRENT_TEST"):
        candidate = Path(native_bin)
        if candidate.is_file():
            raise SystemExit(subprocess.call([str(candidate), *args]))
    from deepseek_infra.infra.native_runtime.authority import assert_production_python_allowed

    assert_production_python_allowed()
    if "--server" in args:
        from deepseek_infra.app import main as run_server

        run_server()
        return

    if "--mobile" in args:
        from deepseek_infra.launcher.mobile import main as run_mobile

        raise SystemExit(run_mobile(_without_launcher_flags(args, "--mobile", "--gui")))

    if "--gui" in args:
        from deepseek_infra.launcher.gui import main as run_gui

        sys.argv = [sys.argv[0], *_without_launcher_flags(args, "--gui", "--app")]
        run_gui()
        return

    if "--app" not in args:
        from deepseek_infra.launcher.mobile import is_mobile_environment

        if is_mobile_environment():
            from deepseek_infra.launcher.mobile import main as run_mobile

            raise SystemExit(run_mobile(_without_launcher_flags(args, "--app")))

    for idx, arg in enumerate(args):
        if arg == "--edge" and idx + 1 < len(args):
            os.environ["DEEPSEEK_EDGE_URL"] = args[idx + 1]
            break
        if arg.startswith("--edge="):
            os.environ["DEEPSEEK_EDGE_URL"] = arg.split("=", 1)[1]
            break

    from deepseek_infra.desktop_app import main as run_desktop_app

    raise SystemExit(run_desktop_app())


if __name__ == "__main__":
    main()
