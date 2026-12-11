"""Frozen token prices for reproducible offline Agent reports."""

from __future__ import annotations

from typing import Any


BASELINE_PRICES = {
    "deepseek-v4-pro": (0.55, 2.19),
    "deepseek-v4-flash": (0.27, 1.10),
}


def _usage_int(usage: dict[str, Any], *names: str) -> int:
    for name in names:
        raw = usage.get(name)
        if raw is None or raw == "":
            continue
        try:
            return max(0, int(raw))
        except (TypeError, ValueError):
            continue
    return 0


# --- Pricing / cost estimation --------------------------------------------------

def model_pricing(model: str | None) -> tuple[float, float]:
    """USD per 1M tokens ``(input, output)`` for a model; local/unknown → free."""
    value = BASELINE_PRICES.get(str(model or "").strip())
    if isinstance(value, (tuple, list)) and len(value) == 2:
        return float(value[0]), float(value[1])
    return 0.0, 0.0


def estimate_cost(prompt_tokens: int, completion_tokens: int, model: str | None) -> float:
    input_price, output_price = model_pricing(model)
    cost = (max(0, int(prompt_tokens)) / 1_000_000) * input_price + (max(0, int(completion_tokens)) / 1_000_000) * output_price
    return round(cost, 6)


def cost_from_usage(usage: Any, model: str | None) -> float:
    data = usage if isinstance(usage, dict) else {}
    return estimate_cost(
        _usage_int(data, "prompt_tokens", "promptTokens"),
        _usage_int(data, "completion_tokens", "completionTokens"),
        model,
    )
