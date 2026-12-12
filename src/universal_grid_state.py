"""Host-side ledger IO for the universal_grid strategy.

The Rust engine owns the ledger. This module loads it, feeds fills and the
open-order snapshot, and writes the returned ledger back with an atomic rename.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
from typing import Any, Iterable, Optional


def validate_startup(config: dict) -> None:
    """Reject a universal_grid config that would let the outer bot rewrite orders."""
    live = config.get("live") or {}
    if str(live.get("strategy_kind") or "") != "universal_grid":
        return
    problems: list[str] = []
    if live.get("hedge_mode") is not True:
        problems.append("live.hedge_mode must be true")
    if live.get("market_orders_allowed") is not False:
        problems.append("live.market_orders_allowed must be false")
    if str(live.get("time_in_force") or "") != "good_till_cancelled":
        problems.append("live.time_in_force must be good_till_cancelled")
    if live.get("filter_by_min_effective_cost") is not False:
        problems.append("live.filter_by_min_effective_cost must be false")
    try:
        loss = float(live.get("max_realized_loss_pct"))
    except (TypeError, ValueError):
        loss = -1.0
    if loss < 1.0:
        problems.append("live.max_realized_loss_pct must be >= 1")
    state_path = live.get("universal_grid_state_path")
    if not isinstance(state_path, str) or not state_path.strip():
        problems.append("live.universal_grid_state_path is required")
    approved = live.get("approved_coins") or {}
    symbols = []
    if isinstance(approved, dict):
        for side_symbols in approved.values():
            if isinstance(side_symbols, list):
                symbols.extend(side_symbols)
    if len(set(symbols)) != 1:
        problems.append("universal_grid v1 requires exactly one approved symbol")
    bot = config.get("bot") or {}
    for side in ("long", "short"):
        side_cfg = bot.get(side) or {}
        if (side_cfg.get("hsl") or {}).get("enabled") is True:
            problems.append(f"bot.{side}.hsl.enabled must be false")
        if (side_cfg.get("unstuck") or {}).get("enabled") is True:
            problems.append(f"bot.{side}.unstuck.enabled must be false")
        risk = side_cfg.get("risk") or {}
        if risk.get("total_exposure_enforcer_enabled") is True:
            problems.append(f"bot.{side}.risk.total_exposure_enforcer_enabled must be false")
        cooldown = (side_cfg.get("entry_cooldown") or {}).get("base_duration_minutes", 0.0)
        try:
            if float(cooldown or 0.0) != 0.0:
                problems.append(f"bot.{side}.entry_cooldown.base_duration_minutes must be 0")
        except (TypeError, ValueError):
            problems.append(f"bot.{side}.entry_cooldown.base_duration_minutes must be 0")
        grid = ((side_cfg.get("strategy") or {}).get("universal_grid") or {})
        mode = grid.get("direction_mode")
        if mode not in {"long", "short", "neutral"}:
            problems.append(f"bot.{side}.strategy.universal_grid.direction_mode must be long, short, or neutral")
        carried = grid.get("carried_mode", "none")
        if carried not in {"none", "ignore", "single_tp"}:
            problems.append(f"bot.{side}.strategy.universal_grid.carried_mode is invalid")
        if carried == "single_tp":
            try:
                price = float(grid.get("carried_tp_price") or 0.0)
            except (TypeError, ValueError):
                price = 0.0
            if price <= 0.0:
                problems.append(f"bot.{side}.strategy.universal_grid.carried_tp_price must be > 0")
    long_mode = (((bot.get("long") or {}).get("strategy") or {}).get("universal_grid") or {}).get(
        "direction_mode"
    )
    short_mode = (((bot.get("short") or {}).get("strategy") or {}).get("universal_grid") or {}).get(
        "direction_mode"
    )
    if long_mode != short_mode:
        problems.append("long and short universal_grid direction_mode must match")
    if problems:
        raise ValueError("universal_grid startup rejected: " + "; ".join(problems))


def load_state(path: str | Path) -> dict[str, Any]:
    file_path = Path(path)
    if not file_path.exists():
        return {"sides": {}}
    payload = json.loads(file_path.read_text())
    if not isinstance(payload, dict) or not isinstance(payload.get("sides"), dict):
        raise ValueError(f"universal grid state {file_path} is not a side map")
    return payload


def save_state(path: str | Path, payload: dict[str, Any]) -> None:
    file_path = Path(path)
    file_path.parent.mkdir(parents=True, exist_ok=True)
    temporary = file_path.with_suffix(file_path.suffix + ".tmp")
    data = json.dumps(payload, ensure_ascii=False, separators=(",", ":")).encode()
    with temporary.open("wb") as handle:
        handle.write(data)
        handle.flush()
        os.fsync(handle.fileno())
    os.replace(temporary, file_path)


def side_key(symbol: str, pside: str) -> str:
    return f"{symbol}:{pside}"


def ledger_for(state: dict[str, Any], symbol: str, pside: str) -> Optional[dict]:
    sides = state.get("sides") or {}
    value = sides.get(side_key(symbol, pside))
    return value if isinstance(value, dict) else None


def seen_trade_ids(state: dict[str, Any], symbol: str) -> set[str]:
    found: set[str] = set()
    for pside in ("long", "short"):
        ledger = ledger_for(state, symbol, pside) or {}
        for trade_id in ledger.get("seen_trade_ids") or []:
            found.add(str(trade_id))
    return found


def fills_for_side(
    events: Iterable[Any],
    *,
    symbol: str,
    pside: str,
    seen: set[str],
) -> list[dict]:
    fills = []
    for event in events:
        event_symbol = str(getattr(event, "symbol", "") or "")
        event_side = str(getattr(event, "position_side", "") or "").lower()
        trade_id = str(getattr(event, "id", "") or "")
        if event_symbol != symbol or event_side != pside or not trade_id or trade_id in seen:
            continue
        order_type = str(getattr(event, "pb_order_type", "") or "")
        side = str(getattr(event, "side", "") or "").lower()
        if order_type.startswith("entry_"):
            is_entry = True
        elif order_type.startswith("close_"):
            is_entry = False
        else:
            is_entry = (pside == "long" and side == "buy") or (pside == "short" and side == "sell")
        try:
            qty = abs(float(getattr(event, "qty")))
            price = float(getattr(event, "price"))
            timestamp = int(getattr(event, "timestamp") or 0)
        except (TypeError, ValueError):
            continue
        if qty <= 0.0 or price <= 0.0:
            continue
        fills.append(
            {
                "trade_id": trade_id,
                "timestamp_ms": timestamp,
                "price": price,
                "qty": qty,
                "is_entry": is_entry,
                "book_side": pside,
            }
        )
    return fills


def open_orders_for_side(orders: Iterable[dict], pside: str) -> list[dict]:
    snapshot = []
    for order in orders:
        if str(order.get("position_side") or "").lower() != pside:
            continue
        try:
            price = float(order.get("price"))
            qty = float(order.get("remaining") if order.get("remaining") is not None else order.get("amount"))
        except (TypeError, ValueError):
            continue
        if price <= 0.0 or qty <= 0.0:
            continue
        side = str(order.get("side") or "").lower()
        is_entry = (pside == "long" and side == "buy") or (pside == "short" and side == "sell")
        snapshot.append({"price": price, "qty": abs(qty), "is_entry": is_entry, "book_side": pside})
    return snapshot


def store_ledgers(state: dict[str, Any], symbol: str, grid_sides: Iterable[dict]) -> Optional[int]:
    """Write returned ledgers. Returns the soonest future wakeup, if any."""
    wakeup: Optional[int] = None
    sides = state.setdefault("sides", {})
    for item in grid_sides:
        if not isinstance(item, dict):
            continue
        pside = str(item.get("pside") or "").lower()
        ledger = item.get("ledger")
        if pside not in {"long", "short"} or not isinstance(ledger, dict):
            continue
        sides[side_key(symbol, pside)] = ledger
        candidate = item.get("next_wakeup_ms")
        if isinstance(candidate, int) and candidate > 0:
            wakeup = candidate if wakeup is None else min(wakeup, candidate)
    return wakeup
