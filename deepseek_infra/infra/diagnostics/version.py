"""Version shared by the checkout-based offline tools."""

from pathlib import Path


APP_VERSION = (Path(__file__).resolve().parents[3] / "VERSION").read_text(encoding="utf-8").strip()
