"""GPU (single-coin) optimizer support for universal_grid.

Pure scope/bound-map checks run without a GPU; the kernel parity check
needs MPS or CUDA and compares the proxy runner against the exact Rust
backtest on a synthetic gap-and-rebound path.
"""

from copy import deepcopy

import numpy as np
import pytest

torch = pytest.importorskip("torch")

from optimization.backends.gpu_backend import (
    UNIVERSAL_GRID_BOUND_MAP,
    _universal_grid_bound_map,
    _validate_scope_config,
    _validate_universal_grid_gpu_scope,
)
from optimization.gpu.model import (
    UNIVERSAL_GRID_SINGLE_COIN_PARAM_KEYS,
    ProxyMarket,
    ProxyRun,
    build_mps_data,
    flatten_universal_grid_params,
)
from optimization.gpu.mps_kernel import MpsUniversalGridRunner
from optimization.gpu.runtime import synchronize

GPU_AVAILABLE = torch.backends.mps.is_available() or torch.cuda.is_available()


def _ug_block(**overrides):
    block = {
        "direction_mode": "long",
        "levels_down": 5,
        "levels_up": 0,
        "anchor_mode": "manual",
        "manual_anchor_price": 100,
        "spacing_type": "fixed_price",
        "spacing_value": 1,
        "qty_rule": "fixed_quantity",
        "qty_value": 0.1,
        "qty_multiplier": 1,
        "tp_grids": 1,
        "max_active_tp": 3,
        "tp_cooldown_seconds": 60,
        "max_active_entries": 3,
        "cooldown_seconds": 300,
        "reject_backoff_seconds": 1,
        "move_mode": "fixed",
        "move_trigger_grids": 0,
        "max_position_qty": 0,
        "max_notional": 0,
        "stop_type": "none",
        "stop_loss_down_value": 0,
        "stop_loss_up_value": 0,
        "take_profit_pct": 0,
        "stop_loss_pct": 0,
        "timeout_seconds": 0,
        "carried_mode": "none",
        "carried_tp_price": 0,
        "fee_rate": 0,
    }
    block.update(overrides)
    return block


def _ug_config(**ug_overrides):
    from config.schema import get_template_config

    config = get_template_config()
    config["live"].update(
        {
            "strategy_kind": "universal_grid",
            "approved_coins": {"long": ["BTC"], "short": ["BTC"]},
            "hedge_mode": True,
            "market_orders_allowed": False,
            "time_in_force": "good_till_cancelled",
            "filter_by_min_effective_cost": False,
            "max_realized_loss_pct": 1.0,
        }
    )
    config["backtest"]["filter_by_min_effective_cost"] = False
    params = _ug_block(**ug_overrides)
    for side in ("long", "short"):
        bot = config["bot"][side]
        bot["hsl"]["enabled"] = False
        bot["unstuck"]["enabled"] = False
        cooldown = bot["entry_cooldown"]
        cooldown["base_duration_minutes"] = 0.0
        cooldown["min_duration_minutes"] = 0.0
        cooldown["max_duration_minutes"] = 0.0
        cooldown["weights_minutes"] = {
            key: 0.0 for key in cooldown.get("weights_minutes", {})
        }
        bot["risk"]["total_exposure_enforcer_enabled"] = False
        bot["risk"]["entry_price_min"] = 0
        bot["risk"]["entry_price_max"] = 0
        bot["strategy"] = {"universal_grid": deepcopy(params)}
    return config


def test_bound_map_filters_to_owning_side_and_open_gates():
    config = _ug_config()
    bound_map = _universal_grid_bound_map(config, dict(UNIVERSAL_GRID_BOUND_MAP))
    assert "long_spacing_value" in bound_map
    assert "long_levels_down" in bound_map
    assert "short_spacing_value" not in bound_map
    assert "long_levels_up" not in bound_map
    # anchor_mode=manual opens the manual anchor leaf; the other gated
    # leaves stay out under fixed move/stop/carried modes.
    assert "long_manual_anchor_price" in bound_map
    assert "long_move_trigger_grids" not in bound_map
    assert "long_stop_loss_down_value" not in bound_map
    assert "long_carried_tp_price" not in bound_map
    # Shared exposure leaves stay searchable on both sides.
    assert "short_total_wallet_exposure_limit" in bound_map


def test_bound_map_short_mode_flips_ownership():
    config = _ug_config(direction_mode="short", levels_down=0, levels_up=5)
    bound_map = _universal_grid_bound_map(config, dict(UNIVERSAL_GRID_BOUND_MAP))
    assert "short_levels_up" in bound_map
    assert "short_levels_down" not in bound_map
    assert "long_levels_up" not in bound_map


def test_scope_rejects_neutral_and_single_tp():
    config = _ug_config(direction_mode="neutral", levels_up=5)
    with pytest.raises(ValueError, match="direction_mode=neutral"):
        _validate_universal_grid_gpu_scope(config)
    config = _ug_config(carried_mode="single_tp", carried_tp_price=110)
    with pytest.raises(ValueError, match="single_tp"):
        _validate_universal_grid_gpu_scope(config)


def test_scope_rejects_multicoin():
    config = _ug_config()
    with pytest.raises(ValueError, match="exactly one coin"):
        _validate_scope_config(
            config, exchanges=["binance"], coin_count=2, allow_suite=True
        )


def test_scope_rejects_isolation_violations():
    config = _ug_config()
    config["bot"]["long"]["unstuck"]["enabled"] = True
    with pytest.raises(ValueError, match="GPU universal_grid config rejected"):
        _validate_universal_grid_gpu_scope(config)


def _synthetic():
    count = 240
    hlcvs = np.full((count, 1, 4), 100.0, dtype=np.float64)
    hlcvs[:, 0, 3] = 1.0
    hlcvs[60:70, 0] = [100.0, 89.0, 90.0, 1.0]
    hlcvs[70:80, 0] = [101.0, 90.0, 100.0, 1.0]
    hlcvs[80:90, 0] = [102.0, 99.0, 101.0, 1.0]
    timestamps = 1_700_000_000_000 + np.arange(count, dtype=np.int64) * 60_000
    return hlcvs, timestamps, count


def _row(block, **shared):
    flat = flatten_universal_grid_params(block)
    flat.update(shared)
    return np.array(
        [float(flat[key]) for key in UNIVERSAL_GRID_SINGLE_COIN_PARAM_KEYS],
        dtype=np.float64,
    )


@pytest.mark.skipif(not GPU_AVAILABLE, reason="Apple MPS and NVIDIA CUDA unavailable")
def test_universal_grid_kernel_matches_exact_on_gap_rebound():
    from backtest import run_backtest
    from config.schema import get_template_config

    hlcvs, timestamps, count = _synthetic()
    market = ProxyMarket(0.001, 0.01, 0.001, 5.0, 1.0, 0.0)
    run = ProxyRun(
        6000.0,
        1,
        1,
        int(timestamps[0]),
        int(timestamps[0]),
        int(timestamps[0]),
        60_000,
        0.05,
        0,
        count - 1,
    )
    data = build_mps_data(
        hlcvs[:, 0, 0], hlcvs[:, 0, 1], hlcvs[:, 0, 2], timestamps, run, market
    )
    row = _row(
        _ug_block(),
        total_wallet_exposure_limit=1.0,
        we_excess_allowance_pct=0.0,
        twel_enforcer_threshold=1.0,
        twel_entry_gate_enabled=1.0,
        n_positions=1.0,
    )
    runner = MpsUniversalGridRunner(
        market, run, data, long_enabled=True, short_enabled=False
    )
    output = runner.run(
        np.asarray([np.concatenate([row, row])] * 2, dtype=np.float64)
    )
    synchronize()
    # Three entries fill on the drop, their take-profits on the rebound.
    assert float(output["fill_count"].max().item()) >= 6.0

    config = get_template_config()
    config["live"].update(
        {
            "strategy_kind": "universal_grid",
            "max_warmup_minutes": 1,
            "approved_coins": {"long": ["BTC"], "short": []},
            "hedge_mode": True,
            "market_orders_allowed": False,
            "time_in_force": "good_till_cancelled",
            "filter_by_min_effective_cost": False,
            "max_realized_loss_pct": 1.0,
        }
    )
    config["backtest"].update(
        {
            "coins": {"bybit": ["BTC"]},
            "exchanges": ["bybit"],
            "filter_by_min_effective_cost": False,
            "starting_balance": 6000,
            "maker_fee_override": 0.0,
            "taker_fee_override": 0.0,
            "dynamic_wel_by_tradability": False,
        }
    )
    for side, enabled in (("long", True), ("short", False)):
        bot = config["bot"][side]
        risk = bot["risk"]
        risk["total_wallet_exposure_limit"] = 1.0 if enabled else 0.0
        risk["n_positions"] = 1 if enabled else 0
        risk["we_excess_allowance_pct"] = 0.0
        risk["position_exposure_enforcer_enabled"] = False
        risk["total_exposure_enforcer_enabled"] = False
        risk["entry_price_min"] = 0
        risk["entry_price_max"] = 0
        bot["hsl"]["enabled"] = False
        bot["unstuck"]["enabled"] = False
        cooldown = bot["entry_cooldown"]
        cooldown["base_duration_minutes"] = 0.0
        cooldown["min_duration_minutes"] = 0.0
        cooldown["max_duration_minutes"] = 0.0
        cooldown["weights_minutes"] = {k: 0.0 for k in cooldown["weights_minutes"]}
        bot["strategy"] = {"universal_grid": _ug_block()}
    mss = {
        "BTC": {
            "qty_step": 0.001,
            "price_step": 0.01,
            "min_qty": 0.001,
            "min_cost": 5.0,
            "c_mult": 1.0,
            "maker": 0.0,
            "taker": 0.001,
            "exchange": "bybit",
            "first_valid_index": 0,
            "last_valid_index": count - 1,
            "warmup_minutes": 1,
        },
        "__meta__": {
            "requested_start_ts": int(timestamps[0]),
            "requested_start_date": "2023-11-14",
            "warmup_minutes_requested": 1,
        },
    }
    fills, _, analysis = run_backtest(
        hlcvs, mss, config, "bybit", np.full(count, 40_000.0), timestamps
    )
    assert len(fills) == int(analysis["fills_count"]) > 0
    proxy_dd = float(output["max_dd"].max().item())
    assert proxy_dd == pytest.approx(
        float(analysis["drawdown_worst_strategy_eq"]), rel=5e-2, abs=1e-9
    )
