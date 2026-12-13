"""CPU optimizer support for the universal_grid strategy kind.

The optimizer searches only the owning side's `universal_grid` block;
candidates materialize that block identically on both sides. Genes the
isolation rules pin off (entry cooldown, HSL, unstuck, exposure
enforcers) and leaves gated by fixed enums never enter the vector, so
independent gene sampling cannot produce a config the backtest entry
rejects for structural reasons.
"""

from copy import deepcopy

import pytest

from config.load import prepare_config
from config.schema import get_template_config
from config.strategy_spec import get_strategy_spec
from optimization.config_adapter import (
    extract_bounds_tuple_list_from_config,
    get_optimization_key_paths,
)
from optimization.warmup import (
    build_optimizer_vector_config,
    validate_optimizer_effective_configs,
)
from optimize import (
    _is_recoverable_backtest_candidate_error,
    _validate_universal_grid_optimizer_config,
    config_to_individual,
)


def _ug_params(**overrides):
    params = {
        "direction_mode": "long",
        "levels_down": 10,
        "levels_up": 0,
        "anchor_mode": "auto_mid",
        "manual_anchor_price": 0,
        "spacing_type": "fixed_pct",
        "spacing_value": 0.008,
        "qty_rule": "equity_pct",
        "qty_value": 0.05,
        "qty_multiplier": 1.0,
        "tp_grids": 1,
        "max_active_tp": 5,
        "tp_cooldown_seconds": 60,
        "max_active_entries": 4,
        "cooldown_seconds": 300,
        "reject_backoff_seconds": 1,
        "move_mode": "fixed",
        "move_trigger_grids": 0,
        "max_position_qty": 0,
        "max_notional": 6000,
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
    params.update(overrides)
    return params


def _ug_config(**ug_overrides):
    config = get_template_config()
    config["live"].update(
        {
            "strategy_kind": "universal_grid",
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
            "filter_by_min_effective_cost": False,
            "starting_balance": 6000,
            "dynamic_wel_by_tradability": False,
        }
    )
    params = _ug_params(**ug_overrides)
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
        # Neutral mode requires both sides approved; keep it simple by
        # approving BTC on both sides in every fixture config.
        bot["strategy"] = {"universal_grid": deepcopy(params)}
    config["live"]["approved_coins"] = {"long": ["BTC"], "short": ["BTC"]}
    return prepare_config(config, verbose=False)


def _keys(config):
    return {key for key, _ in get_optimization_key_paths(config)}


def test_long_mode_searches_only_the_long_grid_block():
    config = _ug_config()
    keys = _keys(config)

    assert "long_spacing_value" in keys
    assert "long_levels_down" in keys
    # The short copy is a mirror, never an independent dimension.
    assert not any(key.startswith("short_") and key.split("_", 1)[1] in {
        "spacing_value", "levels_down", "qty_value", "tp_grids",
    } for key in keys)
    # Direction-inactive and enum-gated leaves stay out of the vector.
    assert "long_levels_up" not in keys
    assert "long_manual_anchor_price" not in keys
    assert "long_move_trigger_grids" not in keys
    assert "long_stop_loss_down_value" not in keys
    assert "long_carried_tp_price" not in keys


def test_conflicting_outer_layer_genes_are_excluded():
    keys = _keys(_ug_config())
    for side in ("long", "short"):
        assert f"{side}_risk_entry_cooldown_minutes" not in keys
        assert not any(key.startswith(f"{side}_entry_cooldown") for key in keys)
        assert not any(key.startswith(f"{side}_hsl_") for key in keys)
        assert not any(key.startswith(f"{side}_unstuck_") for key in keys)
        assert f"{side}_risk_twel_enforcer_threshold" not in keys
        assert f"{side}_risk_wel_enforcer_threshold" not in keys
    assert not any(key.startswith("hsl_") for key in keys)


def test_short_mode_owns_the_short_block():
    config = _ug_config(
        direction_mode="short", levels_down=0, levels_up=12
    )
    keys = _keys(config)
    assert "short_levels_up" in keys
    assert "short_spacing_value" in keys
    assert "short_levels_down" not in keys
    assert "long_levels_up" not in keys
    assert "long_spacing_value" not in keys


def test_neutral_mode_keeps_both_level_counts_on_the_long_copy():
    config = _ug_config(direction_mode="neutral", levels_up=8)
    keys = _keys(config)
    assert "long_levels_down" in keys
    assert "long_levels_up" in keys
    assert "short_levels_up" not in keys


def test_enum_gated_leaves_enter_the_vector_when_the_gate_opens():
    config = _ug_config(
        anchor_mode="manual",
        manual_anchor_price=50000,
        move_mode="follow",
        move_trigger_grids=2,
        stop_type="grids_from_anchor",
        stop_loss_down_value=3,
    )
    keys = _keys(config)
    assert "long_manual_anchor_price" in keys
    assert "long_move_trigger_grids" in keys
    assert "long_stop_loss_down_value" in keys


def test_spec_bounds_are_low_high_step_and_kernel_shaped():
    spec = get_strategy_spec("universal_grid")
    for param in spec["parameters"]:
        low, high, step = param["bounds"]
        assert low <= high, param["optimize_key"]
        assert step > 0, param["optimize_key"]
        assert low == high or step <= high - low, param["optimize_key"]
    bounds = {
        key: bound
        for (key, _), bound in zip(
            get_optimization_key_paths(_ug_config()),
            extract_bounds_tuple_list_from_config(_ug_config()),
        )
    }
    assert (bounds["long_levels_down"].low, bounds["long_levels_down"].step) == (1.0, 1.0)
    assert bounds["long_tp_grids"].step == 1.0
    # Sentinel-off leaves are pinned, not searched, by default.
    assert bounds["long_fee_rate"].low == bounds["long_fee_rate"].high == 0.0


def test_candidate_materializes_identical_blocks_and_clamps_entry_cap():
    config = _ug_config()
    key_paths = get_optimization_key_paths(config)
    bounds = extract_bounds_tuple_list_from_config(config)
    vector = config_to_individual(config, bounds, key_paths=key_paths)
    index = {key: i for i, (key, _) in enumerate(key_paths)}
    vector[index["long_spacing_value"]] = 0.012
    # Independent sampling can pair a level count with a larger entry cap;
    # the kernel rejects that combination, so finalization clamps it.
    vector[index["long_levels_down"]] = 6.0
    vector[index["long_max_active_entries"]] = 40.0

    candidate = build_optimizer_vector_config(
        vector, config, key_paths=key_paths, overrides_list=[]
    )
    long_block = candidate["bot"]["long"]["strategy"]["universal_grid"]
    short_block = candidate["bot"]["short"]["strategy"]["universal_grid"]
    assert long_block == short_block
    assert long_block["spacing_value"] == pytest.approx(0.012)
    assert long_block["max_active_entries"] == 6.0
    assert candidate["bot"]["long"]["entry_cooldown"]["base_duration_minutes"] == 0


def test_boundary_configs_pass_optimizer_validation():
    validate_optimizer_effective_configs(_ug_config())


def test_optimizer_entry_validation_accepts_gpu_backend():
    config = _ug_config()
    config["optimize"]["backend"] = "gpu"
    _validate_universal_grid_optimizer_config(config)


def test_optimizer_entry_validation_rejects_gpu_mirror_for_short_mode():
    config = _ug_config(direction_mode="short", levels_down=0, levels_up=12)
    config["optimize"]["backend"] = "gpu"
    config["optimize"]["enable_overrides"] = ["mirror_short_from_long"]
    with pytest.raises(ValueError, match="mirror_short_from_long"):
        _validate_universal_grid_optimizer_config(config)


def test_optimizer_entry_validation_rejects_coupled_unstuck_override():
    config = _ug_config()
    config["optimize"]["enable_overrides"] = ["couple_unstuck_ema_spans"]
    with pytest.raises(ValueError, match="couple_unstuck_ema_spans"):
        _validate_universal_grid_optimizer_config(config)


def test_optimizer_entry_validation_rejects_min_cost_filter():
    config = _ug_config()
    config["live"]["filter_by_min_effective_cost"] = True
    with pytest.raises(ValueError, match="filter_by_min_effective_cost"):
        _validate_universal_grid_optimizer_config(config)


def test_optimizer_entry_validation_rejects_isolation_violations():
    config = _ug_config()
    config["bot"]["long"]["entry_cooldown"]["base_duration_minutes"] = 5.0
    with pytest.raises(ValueError, match="universal_grid optimizer config rejected"):
        _validate_universal_grid_optimizer_config(config)


def test_invalid_strategy_params_are_recoverable_candidate_errors():
    exc = ValueError(
        'orchestrator error at k 865: InvalidStrategyParams { details: '
        '"Long level 4 qty is below min_qty" }'
    )
    assert _is_recoverable_backtest_candidate_error(exc)
    assert not _is_recoverable_backtest_candidate_error(ValueError("boom"))
