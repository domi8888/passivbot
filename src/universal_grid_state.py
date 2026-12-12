"""Host-side ledger IO for the universal_grid strategy.

The Rust engine owns the ledger. This module loads it, feeds fills and the
open-order snapshot, and writes the returned ledger back with an atomic rename.
"""

from __future__ import annotations

import copy
import json
import logging
import os
from pathlib import Path
from typing import Any, Iterable, Optional


def _deep_merge(base: dict, patch: dict) -> None:
    for key, value in patch.items():
        if isinstance(value, dict) and isinstance(base.get(key), dict):
            _deep_merge(base[key], value)
        else:
            base[key] = copy.deepcopy(value)


def _effective_side_config(config: dict, coin: str, side: str) -> dict:
    """bot.<side> with this coin's overrides folded in, mirroring the runtime."""
    base = copy.deepcopy(((config.get("bot") or {}).get(side)) or {})
    overrides = config.get("coin_overrides") or {}
    if not isinstance(overrides, dict):
        return base
    patch = None
    candidates = [coin, coin.split("/")[0].split(":")[0]]
    # A runtime override key can be an equivalent spelling of the same market
    # (`BTC/USDT` for a `BTC/USDC:USDC` listing, resolved by `coin_to_symbol`).
    # Match on the base asset, but only when it is unambiguous: two overrides on
    # the same base mean we cannot tell which one the runtime picked.
    base_asset = coin.split("/")[0].split(":")[0]
    same_base = [
        str(key)
        for key in overrides
        if str(key).split("/")[0].split(":")[0] == base_asset
    ]
    if len(same_base) == 1 and same_base[0] not in candidates:
        candidates.append(same_base[0])
    for key in candidates:
        candidate = overrides.get(key)
        if isinstance(candidate, dict):
            patch = (candidate.get("bot") or {}).get(side)
            break
    if isinstance(patch, dict):
        _deep_merge(base, patch)
    return base


def effective_direction_mode(config: dict, coin: str, side: str = "long") -> str:
    """`direction_mode` from the coin's effective config, overrides folded in.

    The live host used to read `bot.<side>.strategy` directly, while the startup
    check folded `coin_overrides`. A neutral mode declared only in an override
    then made the two disagree, and the host wrote per-side ledger keys instead
    of the shared neutral key.
    """
    grid = (
        (_effective_side_config(config, coin, side).get("strategy") or {}).get(
            "universal_grid"
        )
        or {}
    )
    return str(grid.get("direction_mode") or "") if isinstance(grid, dict) else ""


def _approved_symbols(config: dict) -> list[str]:
    approved = (config.get("live") or {}).get("approved_coins") or {}
    symbols: list[str] = []
    if isinstance(approved, dict):
        for side_symbols in approved.values():
            if isinstance(side_symbols, list):
                symbols.extend(str(symbol) for symbol in side_symbols)
    return symbols


def _approved_for_side(config: dict, side: str) -> list[str]:
    approved = (config.get("live") or {}).get("approved_coins") or {}
    if not isinstance(approved, dict):
        return []
    values = approved.get(side) or []
    return [str(symbol) for symbol in values] if isinstance(values, list) else []


def _effective_cooldown_problems(side_cfg: dict, side: str) -> list[str]:
    """Reject any entry-cooldown knob the reconciler would treat as positive.

    The reconciler judges the cooldown by its effective duration, which is
    max(base, floor) plus adaptive modifiers. Checking only the base duration
    lets a cloned config with a floor or weights start and then trip the
    validator on every entry batch.
    """
    cooldown = side_cfg.get("entry_cooldown") or {}
    if not isinstance(cooldown, dict):
        return [f"bot.{side}.entry_cooldown must be an object"]
    problems: list[str] = []
    for key in (
        "base_duration_minutes",
        "min_duration_minutes",
        "max_duration_minutes",
    ):
        try:
            value = float(cooldown.get(key) or 0.0)
        except (TypeError, ValueError):
            problems.append(f"bot.{side}.entry_cooldown.{key} must be 0")
            continue
        if value != 0.0:
            problems.append(f"bot.{side}.entry_cooldown.{key} must be 0")
    weights = cooldown.get("weights_minutes") or {}
    if isinstance(weights, dict):
        for name, raw in weights.items():
            try:
                value = float(raw or 0.0)
            except (TypeError, ValueError):
                problems.append(f"bot.{side}.entry_cooldown.weights_minutes.{name} must be 0")
                continue
            if value != 0.0:
                problems.append(f"bot.{side}.entry_cooldown.weights_minutes.{name} must be 0")
    return problems


def _ledger_direction_mode(ledger: dict) -> str:
    """Direction mode recorded in the ledger's parameter fingerprint."""
    fingerprint = str(ledger.get("params_fingerprint") or "")
    for item in fingerprint.split(";"):
        key, _, value = item.partition("=")
        if key == "direction_mode":
            return value
    return ""


_MODE_CHECKED: set[tuple[str, str]] = set()


def _stale_mode_problems(state_path: str, coin: str, mode: str) -> list[str]:
    """Reject a state file whose ledgers belong to another direction mode.

    Switching direction_mode is a structural change, not a tuning tweak: the old
    ledger describes a different grid, and because the key is never read again it
    would revive unchanged when the operator switches back. A new position must
    start from a new state path.
    """
    if not coin or mode not in {"long", "short", "neutral"}:
        return []
    # The config is fixed for the life of a process, so one pass is enough; this
    # keeps the per-cycle startup check from reading the state file twice.
    cache_key = (state_path, mode)
    if cache_key in _MODE_CHECKED:
        return []
    try:
        state = load_state(state_path)
    except (OSError, ValueError):
        # A missing or unreadable file is not a verdict: leave the cache empty so
        # the next call re-checks once the file appears.
        return []
    # Only a successful read *and* a clean verdict are final. Caching a
    # rejection would let the next cycle in the same process hit the cache and
    # return no problems, and the stale ledger would then be re-initialised as
    # a fresh position.
    expected = f"{coin}:{mode}"
    problems: list[str] = []
    for key, ledger in (state.get("sides") or {}).items():
        if not str(key).startswith(f"{coin}:"):
            continue
        if key != expected:
            problems.append(
                f"state file {state_path} holds ledger {key} but direction_mode is {mode}; "
                "switching direction_mode needs a new state path (start a new position)"
            )
            continue
        if not isinstance(ledger, dict):
            continue
        recorded = _ledger_direction_mode(ledger)
        if recorded and recorded != mode:
            problems.append(
                f"ledger {key} was created with direction_mode={recorded} but the config says {mode}; "
                "use a new state path (start a new position)"
            )
    if not problems:
        _MODE_CHECKED.add(cache_key)
    return problems


def validate_orchestrator_isolation(config: dict, *, coin: str | None = None) -> None:
    """Reject a config whose outer layers would rewrite universal_grid orders.

    Shared by the live startup path and the backtest entry: both run the same
    orchestrator and the same HSL/TWEL helpers, so a config that lets them act
    on a grid produces untrustworthy orders in either place. Only the
    order-rewriting knobs live here.

    `coin` lets the backtest pass the symbol it actually trades (`backtest.coins`
    rather than `live.approved_coins`), so per-coin overrides still fold in. The
    single-symbol rule and the neutral "both sides approved" rule stay in
    `validate_startup`: they describe a live instance, not a backtest.
    """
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
    try:
        loss = float(live.get("max_realized_loss_pct"))
    except (TypeError, ValueError):
        loss = -1.0
    if loss < 1.0:
        problems.append("live.max_realized_loss_pct must be >= 1")
    if coin is None:
        symbols = _approved_symbols(config)
        coin = symbols[0] if symbols else ""
    grids: dict[str, dict] = {}
    for side in ("long", "short"):
        side_cfg = _effective_side_config(config, coin, side)
        if (side_cfg.get("hsl") or {}).get("enabled") is True:
            problems.append(f"bot.{side}.hsl.enabled must be false")
        if (side_cfg.get("unstuck") or {}).get("enabled") is True:
            problems.append(f"bot.{side}.unstuck.enabled must be false")
        risk = side_cfg.get("risk") or {}
        if risk.get("total_exposure_enforcer_enabled") is True:
            problems.append(f"bot.{side}.risk.total_exposure_enforcer_enabled must be false")
        for key in ("entry_price_min", "entry_price_max"):
            try:
                band = float(risk.get(key) or 0.0)
            except (TypeError, ValueError):
                band = 0.0
            if band > 0.0:
                # The orchestrator skips the price band for this kind, so a
                # cloned config would otherwise be silently ignored.
                problems.append(
                    f"bot.{side}.risk.{key} must be 0 (universal_grid ignores the price band)"
                )
        problems.extend(_effective_cooldown_problems(side_cfg, side))
        grid = (side_cfg.get("strategy") or {}).get("universal_grid") or {}
        grids[side] = grid if isinstance(grid, dict) else {}
    long_mode = grids["long"].get("direction_mode")
    short_mode = grids["short"].get("direction_mode")
    if long_mode != short_mode:
        problems.append("long and short universal_grid direction_mode must match")
    if long_mode == "neutral" and grids["long"] != grids["short"]:
        problems.append(
            "long and short universal_grid parameters must be identical in neutral mode"
        )
    if problems:
        raise ValueError("universal_grid config rejected: " + "; ".join(problems))


def validate_startup(config: dict) -> None:
    """Reject a universal_grid config that cannot start a live instance safely."""
    live = config.get("live") or {}
    if str(live.get("strategy_kind") or "") != "universal_grid":
        return
    validate_orchestrator_isolation(config)
    problems: list[str] = []
    # The filter key differs per entry point (live.* here, backtest.* there), so
    # each side checks its own. Both must be off: the strategy sizes every level
    # itself, and the filter's initial-qty-pct projection does not exist.
    if live.get("filter_by_min_effective_cost") is not False:
        problems.append("live.filter_by_min_effective_cost must be false")
    state_path = live.get("universal_grid_state_path")
    if not isinstance(state_path, str) or not state_path.strip():
        problems.append("live.universal_grid_state_path is required")
    elif not os.path.isabs(state_path):
        problems.append("live.universal_grid_state_path must be absolute")
    symbols = _approved_symbols(config)
    if len(set(symbols)) != 1:
        problems.append("universal_grid v1 requires exactly one approved symbol")
    coin = symbols[0] if symbols else ""
    grids: dict[str, dict] = {}
    for side in ("long", "short"):
        side_cfg = _effective_side_config(config, coin, side)
        grid = (side_cfg.get("strategy") or {}).get("universal_grid") or {}
        if not isinstance(grid, dict):
            grid = {}
        grids[side] = grid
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
    long_mode = grids["long"].get("direction_mode")
    if long_mode == "neutral":
        # Both per-side calls must be enabled for this coin, or one of them never
        # runs and the shared ledger stops advancing.
        for side in ("long", "short"):
            if coin and coin not in _approved_for_side(config, side):
                problems.append(f"live.approved_coins.{side} must include {coin} in neutral mode")
    if isinstance(state_path, str) and os.path.isabs(state_path) and isinstance(long_mode, str):
        problems.extend(_stale_mode_problems(state_path, coin, long_mode))
    if problems:
        raise ValueError("universal_grid startup rejected: " + "; ".join(problems))


_LOCK_HANDLES: dict[str, Any] = {}


def acquire_instance_lock(path: str | Path) -> None:
    """Take a process-lifetime exclusive lock beside the state file.

    Two bots pointed at the same state path silently overwrite each other's
    ledger, which looks like random halts and lost lots. The second instance has
    to fail loudly instead. The lock is released by the OS when the process
    exits, so a crash never leaves it stuck.
    """
    resolved = str(Path(path).resolve())
    if resolved in _LOCK_HANDLES:
        return
    lock_path = Path(resolved).with_name(Path(resolved).name + ".lock")
    lock_path.parent.mkdir(parents=True, exist_ok=True)
    handle = lock_path.open("a+")
    try:
        import fcntl
    except ImportError:
        # No advisory locking on this platform; keep the handle and carry on.
        _LOCK_HANDLES[resolved] = handle
        return
    try:
        fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError as exc:
        handle.close()
        raise ValueError(
            f"universal_grid state {resolved} is already in use by another instance "
            f"(lock: {lock_path}); give each instance its own state path"
        ) from exc
    handle.seek(0)
    handle.truncate()
    handle.write(f"pid={os.getpid()}\n")
    handle.flush()
    _LOCK_HANDLES[resolved] = handle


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
    # Per-process temp name: a fixed `.tmp` makes two writers fight over the
    # same file even when the final rename is atomic.
    temporary = file_path.with_name(f"{file_path.name}.{os.getpid()}.tmp")
    data = json.dumps(payload, ensure_ascii=False, separators=(",", ":")).encode()
    with temporary.open("wb") as handle:
        handle.write(data)
        handle.flush()
        os.fsync(handle.fileno())
    os.replace(temporary, file_path)


def side_key(symbol: str, pside: str, *, neutral: bool = False) -> str:
    """Ledger key. Neutral keeps one shared ledger; two copies would drift
    whenever one side is skipped (panic, manual mode, disabled side)."""
    if neutral:
        return f"{symbol}:neutral"
    return f"{symbol}:{pside}"


def ledger_for(
    state: dict[str, Any], symbol: str, pside: str, *, neutral: bool = False
) -> Optional[dict]:
    sides = state.get("sides") or {}
    value = sides.get(side_key(symbol, pside, neutral=neutral))
    return value if isinstance(value, dict) else None


def seen_trade_ids(
    state: dict[str, Any], symbol: str, pside: str, *, neutral: bool = False
) -> set[str]:
    ledger = ledger_for(state, symbol, pside, neutral=neutral) or {}
    return {str(trade_id) for trade_id in ledger.get("seen_trade_ids") or []}


def fills_for_side(
    events: Iterable[Any],
    *,
    symbol: str,
    pside: str,
    seen: set[str],
    started_ms: int = 0,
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
        if started_ms > 0 and timestamp < started_ms:
            # Fills before this instance started belong to the carried position,
            # not to the grid; replaying them would double-count.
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


_CLOSING_STALL_WARNED: set[tuple[str, str]] = set()


def _warn_if_closing_waits_forever(symbol: str, key: str, ledger: dict) -> None:
    """Flag a closing ledger that has no lots left but still holds intents.

    `Stopped` needs every intent terminal. An intent the snapshot keeps marking
    `seen` (two orders resting at the same price, so the match lands on the other
    one) never ages out, and the ledger can sit in `closing` with nothing left to
    flatten and no order to send. Warn once instead of every cycle.
    """
    if str(ledger.get("phase") or "") != "closing":
        return
    if ledger.get("lots"):
        return
    intents = ledger.get("intents") or []
    if not intents:
        return
    if (symbol, key) in _CLOSING_STALL_WARNED:
        return
    _CLOSING_STALL_WARNED.add((symbol, key))
    logging.warning(
        "[universal_grid] %s (%s) is closing with no lots but %d unresolved intents; "
        "check for a same-price order the snapshot keeps reporting as resting",
        symbol,
        key,
        len(intents),
    )


def store_ledgers(
    state: dict[str, Any],
    symbol: str,
    grid_sides: Iterable[dict],
    *,
    neutral: bool = False,
) -> Optional[int]:
    """Write returned ledgers. Returns the soonest future wakeup, if any."""
    wakeup: Optional[int] = None
    sides = state.setdefault("sides", {})
    written: dict[str, dict] = {}
    for item in grid_sides:
        if not isinstance(item, dict):
            continue
        pside = str(item.get("pside") or "").lower()
        ledger = item.get("ledger")
        if pside not in {"long", "short"} or not isinstance(ledger, dict):
            continue
        key = side_key(symbol, pside, neutral=neutral)
        candidate = item.get("next_wakeup_ms")
        if isinstance(candidate, int) and candidate > 0:
            wakeup = candidate if wakeup is None else min(wakeup, candidate)
        if neutral and key in written:
            # Both calls receive the same ledger and must return the same one;
            # divergence means the two sides saw different inputs.
            if written[key] != ledger:
                logging.warning(
                    "[universal_grid] %s side ledgers diverged in neutral mode; keeping the first",
                    symbol,
                )
            # The wakeup was already counted above on purpose: both copies carry
            # it, and dropping the second one can lose the earlier instant.
            continue
        written[key] = ledger
        sides[key] = ledger
        _warn_if_closing_waits_forever(symbol, key, ledger)
    return wakeup
