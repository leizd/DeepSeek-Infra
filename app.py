"""Compatibility launcher for the packaged DeepSeek Infra app."""

from __future__ import annotations

from deepseek_infra.app import main as _app_main
from deepseek_infra.infra.native_runtime.authority import assert_production_python_allowed


def main() -> None:
    assert_production_python_allowed()
    _app_main()


if __name__ == "__main__":
    main()


